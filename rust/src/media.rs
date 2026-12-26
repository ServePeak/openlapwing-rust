//! Media Generation Relay, Local Media Store, Media Tasks & Playground API.
//!
//! Mirrors the Go implementations and JSON contracts:
//! - `internal/media/store.go` (`MediaStore`, strict hex-ID + allowlist MIME + 0700/0600)
//! - `internal/metrics/media_tasks.go` (exact `media_tasks` SQLite schema & upsert rules)
//! - `internal/model/media.go` (request/response/task structs)
//! - `internal/router/media.go` (modality routing, prefix split, failover, passive health)
//! - `internal/adapter/media*.go` (OpenAI, Gemini/Vertex, fal.ai, kie.ai, Replicate, SeeAPI)
//! - `internal/server/media_api.go` (HTTP handlers, Range serving, security headers)
//!
//! Security invariants:
//! - Provider base URLs reject link-local, metadata, and non-http(s) schemes (loopback allowed
//!   for local providers/tests via `adapter::validate_upstream_url`).
//! - Remote media URLs (`audio_url`, `image_url`, upstream `output_url`) strictly reject
//!   loopback, private RFC1918, link-local, ULA, unspecified, broadcast, IPv4-mapped IPv6,
//!   and cloud metadata hosts — verified both lexically and after DNS resolution on every
//!   redirect hop (max 5 hops, manual redirect loop, auth headers stripped cross-origin).
//! - Provider API keys and Vertex OAuth tokens are redacted from all error strings, attempt
//!   records, and metrics rows.
//! - `/v1/media/{*path}` and `/api/media/{*path}` enforce strict hex-ID validation and
//!   canonicalized directory containment inside `<data_dir>/media/`.
//! - Zero background polling timers: task status refreshes and health tracking happen strictly
//!   on demand from real requests.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    body::Body,
    extract::{ConnectInfo, Path as AxumPath, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use bytes::Bytes;
use rand::{rngs::OsRng, RngCore};
use reqwest::redirect::Policy as RedirectPolicy;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::adapter;
use crate::api::{is_provider_model_disabled, ApiState};
use crate::catalog::{CatalogSnapshot, ProviderEntry};
use crate::guard;
use crate::metrics::{now_epoch, AttemptRecord, NewRequestRecord};
use crate::modality::{detect_model_modality, is_media_only_provider_type, normalize_model_id};
use crate::storage::StoragePool;

// ---------------------------------------------------------------------------
// Constants & Limits
// ---------------------------------------------------------------------------

pub const MAX_STORED_MEDIA_BYTES: usize = 128 << 20; // 128 MiB per artifact
pub const MAX_MEDIA_DOWNLOAD_BYTES: usize = 128 << 20; // 128 MiB remote download cap
pub const MAX_IMAGE_RESPONSE_BYTES: usize = 64 << 20; // 64 MiB JSON response cap
pub const MAX_AUDIO_BYTES: usize = 64 << 20; // 64 MiB audio buffer cap
pub const MAX_UPLOAD_AUDIO_BYTES: usize = 32 << 20; // 32 MiB multipart audio upload cap
pub const MAX_MULTIPART_BODY_BYTES: usize = 40 << 20; // 40 MiB multipart envelope cap
pub const MAX_REQUEST_BODY_BYTES: usize = 16 << 20; // 16 MiB JSON request body cap
pub const MAX_VEO_POLL_JSON_BYTES: usize = 48 << 20; // 48 MiB Veo inline video poll JSON cap
pub const MAX_UPSTREAM_RESPONSE_BYTES: usize = 16 << 20;
const MAX_UPSTREAM_ERROR_BYTES: usize = 4096;
const MAX_REDIRECT_HOPS: usize = 5;
const KIE_RETENTION_SECS: i64 = 14 * 24 * 60 * 60;
const REPLICATE_URL_TTL_SECS: i64 = 60 * 60;
const DEFAULT_FAL_QUEUE_BASE: &str = "https://queue.fal.run";
const DEFAULT_KIE_BASE_URL: &str = "https://api.kie.ai";
const DEFAULT_REPLICATE_BASE_URL: &str = "https://api.replicate.com/v1";
const DEFAULT_SEEAPI_BASE_URL: &str = "https://api.seeapi.com/v1";
const SYNC_POLL_WAIT: Duration = Duration::from_secs(90);

pub const MEDIA_TASK_STATUS_QUEUED: &str = "queued";
pub const MEDIA_TASK_STATUS_IN_PROGRESS: &str = "in_progress";
pub const MEDIA_TASK_STATUS_COMPLETED: &str = "completed";
pub const MEDIA_TASK_STATUS_FAILED: &str = "failed";

// ---------------------------------------------------------------------------
// Helpers: time, random IDs, prompt truncation, URL/query decoding
// ---------------------------------------------------------------------------

fn random_hex(nbytes: usize) -> String {
    let mut buf = vec![0u8; nbytes];
    OsRng.fill_bytes(&mut buf);
    let mut out = String::with_capacity(nbytes * 2);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn new_media_id() -> String {
    random_hex(16)
}

fn new_local_task_id() -> String {
    format!("task_{}", random_hex(12))
}

fn new_idempotency_key() -> String {
    format!("lapwing-{}", random_hex(16))
}

fn truncate_prompt_summary(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(v) = u8::from_str_radix(hex, 16) {
                        out.push(v);
                        i += 3;
                        continue;
                    }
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

fn percent_encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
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

fn is_media_id_valid(id: &str) -> bool {
    let len = id.len();
    (16..=64).contains(&len)
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

// ---------------------------------------------------------------------------
// Data Models (mirror internal/model/media.go & web/src/api/index.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImageGenRequest {
    #[serde(default)]
    pub prompt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_provider: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_fallback: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub n: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub size: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub aspect_ratio: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub quality: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub style: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub response_format: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub background: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_format: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub negative_prompt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub extra: HashMap<String, Value>,
    #[serde(skip)]
    pub client: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImageGenData {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub b64_json: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub revised_prompt: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImageGenResponse {
    pub created: i64,
    pub data: Vec<ImageGenData>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_used: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub executed_model: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub failover_used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<MediaTask>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpeechRequest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default)]
    pub input: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub voice: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub response_format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub language: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_provider: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_fallback: bool,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub extra: HashMap<String, Value>,
    #[serde(skip)]
    pub client: String,
}

impl SpeechRequest {
    pub fn effective_text(&self) -> &str {
        if !self.input.is_empty() {
            &self.input
        } else {
            &self.text
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpeechResponse {
    #[serde(skip)]
    pub audio_bytes: Vec<u8>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub audio_url: String,
    pub content_type: String,
    pub format: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_used: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub executed_model: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub failover_used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<MediaTask>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioTranscribeRequest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(skip)]
    pub file_data: Vec<u8>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub audio_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub language: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prompt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub response_format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_provider: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_fallback: bool,
    #[serde(skip)]
    pub client: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioTranscribeResponse {
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(skip)]
    pub raw_json: Vec<u8>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_used: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub executed_model: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub failover_used: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MusicGenRequest {
    #[serde(default)]
    pub prompt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub negative_prompt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub style: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lyrics: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub instrumental: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub duration: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub duration_seconds: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub sample_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_provider: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_fallback: bool,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub extra: HashMap<String, Value>,
    #[serde(skip)]
    pub client: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MusicGenResponse {
    #[serde(skip)]
    pub audio_bytes: Vec<u8>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub b64_json: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub audio_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub format: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_used: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub executed_model: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub failover_used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<MediaTask>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaTaskRequest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub modality: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default)]
    pub prompt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub negative_prompt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_frame_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub aspect_ratio: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub size: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resolution: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub duration: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub style: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lyrics: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub instrumental: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub voice: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub response_format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target_provider: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub no_fallback: bool,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub extra: HashMap<String, Value>,
    #[serde(skip)]
    pub client: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaTask {
    pub id: String,
    #[serde(default)]
    pub object: String,
    pub modality: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub upstream_task_id: String,
    #[serde(skip)]
    pub status_url: String,
    #[serde(skip)]
    pub response_url: String,
    pub status: String,
    pub progress: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prompt_summary: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub video_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub audio_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub local_media_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime_type: String,
    #[serde(rename = "error", default, skip_serializing_if = "String::is_empty")]
    pub error_msg: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub completed_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub expires_at: i64,
    /// Transient inline bytes returned by an upstream query (e.g. Vertex Veo),
    /// cached into `<data_dir>/media/` instead of stored in SQLite.
    #[serde(skip)]
    pub inline_bytes: Vec<u8>,
}

impl MediaTask {
    pub fn is_terminal(&self) -> bool {
        self.status == MEDIA_TASK_STATUS_COMPLETED || self.status == MEDIA_TASK_STATUS_FAILED
    }

    pub fn fill_url_aliases(&mut self) {
        if self.object.is_empty() {
            self.object = match self.modality.as_str() {
                "video" => "video.task".to_string(),
                "music" => "music.task".to_string(),
                "image" => "image.task".to_string(),
                _ => "media.task".to_string(),
            };
        }
        if !self.output_url.is_empty() {
            match self.modality.as_str() {
                "video" => {
                    if self.video_url.is_empty() {
                        self.video_url = self.output_url.clone();
                    }
                }
                "music" | "audio_tts" => {
                    if self.audio_url.is_empty() {
                        self.audio_url = self.output_url.clone();
                    }
                }
                "image" => {
                    if self.image_url.is_empty() {
                        self.image_url = self.output_url.clone();
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaPoolCandidate {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaPoolStatus {
    pub modality: String,
    pub endpoint: String,
    pub available_models: usize,
    pub pool_providers: usize,
    pub targets: Vec<MediaPoolCandidate>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileMeta {
    pub id: String,
    pub filename: String,
    pub path: String,
    pub mime_type: String,
    pub size: u64,
    pub created_at: i64,
}

// ---------------------------------------------------------------------------
// MIME / Extension Allowlist (exact mirror of internal/media/store.go)
// ---------------------------------------------------------------------------

pub fn ext_for_mime_type(mime_type: &str, fallback_ext: &str) -> &'static str {
    let mt = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    match mt.as_str() {
        "image/png" => return ".png",
        "image/jpeg" | "image/jpg" => return ".jpg",
        "image/webp" => return ".webp",
        "image/gif" => return ".gif",
        "audio/mpeg" | "audio/mp3" => return ".mp3",
        "audio/wav" | "audio/x-wav" | "audio/wave" => return ".wav",
        "audio/ogg" | "audio/opus" => return ".ogg",
        "audio/aac" => return ".aac",
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => return ".m4a",
        "audio/flac" => return ".flac",
        "audio/pcm" | "audio/l16" => return ".pcm",
        "video/mp4" => return ".mp4",
        "video/webm" => return ".webm",
        "video/quicktime" => return ".mov",
        _ => {}
    }
    let fb = fallback_ext.trim().to_lowercase();
    let fb = fb.strip_prefix('.').unwrap_or(fb.as_str());
    match fb {
        "png" => ".png",
        "jpg" | "jpeg" => ".jpg",
        "webp" => ".webp",
        "gif" => ".gif",
        "mp3" => ".mp3",
        "wav" => ".wav",
        "ogg" | "opus" => ".ogg",
        "aac" => ".aac",
        "m4a" => ".m4a",
        "flac" => ".flac",
        "pcm" => ".pcm",
        "mp4" => ".mp4",
        "webm" => ".webm",
        "mov" => ".mov",
        _ => ".bin",
    }
}

pub fn mime_type_for_ext(ext: &str) -> &'static str {
    let clean = ext.trim().trim_start_matches('.').to_lowercase();
    match clean.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "opus" => "audio/ogg",
        "aac" => "audio/aac",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "pcm" => "audio/pcm",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        _ => "application/octet-stream",
    }
}

fn sanitize_served_media_mime(raw: &str, fallback: &str) -> &'static str {
    let ext = ext_for_mime_type(raw, "");
    if ext != ".bin" {
        return mime_type_for_ext(ext);
    }
    if !fallback.is_empty() {
        let fb_ext = ext_for_mime_type(fallback, "");
        if fb_ext != ".bin" {
            return mime_type_for_ext(fb_ext);
        }
    }
    "application/octet-stream"
}

fn audio_format_to_content_type(format: &str) -> &'static str {
    match format.trim().to_lowercase().as_str() {
        "mp3" | "mpeg" => "audio/mpeg",
        "wav" | "wave" => "audio/wav",
        "opus" | "ogg" => "audio/ogg",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "pcm" => "audio/pcm",
        _ => "audio/mpeg",
    }
}

fn infer_mime_type_from_uri(raw: &str, fallback: &str) -> String {
    let clean = raw
        .split('?')
        .next()
        .unwrap_or(raw)
        .split('#')
        .next()
        .unwrap_or(raw);
    if let Some(dot) = clean.rfind('.') {
        let ext = &clean[dot + 1..];
        let mt = mime_type_for_ext(ext);
        if mt != "application/octet-stream" {
            return mt.to_string();
        }
    }
    fallback.to_string()
}

fn wrap_pcm_as_wav(pcm: &[u8], sample_rate: u32, num_channels: u16, bits_per_sample: u16) -> Vec<u8> {
    let sr = if sample_rate == 0 { 24_000 } else { sample_rate };
    let ch = if num_channels == 0 { 1 } else { num_channels };
    let bps = if bits_per_sample == 0 { 16 } else { bits_per_sample };
    let block_align = ch * (bps / 8);
    let byte_rate = sr * block_align as u32;
    let data_len = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32.saturating_add(data_len)).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&ch.to_le_bytes());
    out.extend_from_slice(&sr.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bps.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

fn parse_pcm_rate(mime_type: &str) -> u32 {
    for part in mime_type.to_lowercase().split(';') {
        if let Some(val) = part.trim().strip_prefix("rate=") {
            if let Ok(n) = val.trim().parse::<u32>() {
                if (8000..=192_000).contains(&n) {
                    return n;
                }
            }
        }
    }
    24_000
}

// ---------------------------------------------------------------------------
// Local MediaStore (strictly inside <data_dir>/media/)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MediaStore {
    dir: PathBuf,
}

impl MediaStore {
    pub fn new(base_data_dir: &Path) -> Result<Self, String> {
        if base_data_dir.as_os_str().is_empty() {
            return Err("media store base directory is required".to_string());
        }
        let dir = base_data_dir.join("media");
        fs::create_dir_all(&dir).map_err(|e| format!("create media directory: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn safe_join_filename(&self, filename: &str) -> Result<PathBuf, String> {
        if filename.is_empty()
            || filename == "."
            || filename == ".."
            || filename.contains('/')
            || filename.contains('\\')
            || filename.contains('\0')
        {
            return Err("invalid media filename".to_string());
        }
        let full = self.dir.join(filename);
        if full.parent() != Some(self.dir.as_path()) {
            return Err("media path escapes store directory".to_string());
        }
        Ok(full)
    }

    fn verify_contained_file(&self, candidate: &Path) -> Result<PathBuf, String> {
        let canon_dir = fs::canonicalize(&self.dir)
            .map_err(|e| format!("canonicalize media dir: {e}"))?;
        let canon_file = fs::canonicalize(candidate)
            .map_err(|_| "media file not found".to_string())?;
        if !canon_file.starts_with(&canon_dir) || canon_file == canon_dir {
            return Err("media path escapes store directory".to_string());
        }
        let meta = fs::symlink_metadata(candidate)
            .map_err(|_| "media file not found".to_string())?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("invalid media entry".to_string());
        }
        Ok(canon_file)
    }

    pub fn save_bytes(
        &self,
        data: &[u8],
        mime_type: &str,
        fallback_ext: &str,
    ) -> Result<FileMeta, String> {
        if data.len() > MAX_STORED_MEDIA_BYTES {
            return Err(format!(
                "media exceeds max size ({MAX_STORED_MEDIA_BYTES} bytes)"
            ));
        }
        let id = new_media_id();
        let ext = ext_for_mime_type(mime_type, fallback_ext);
        let filename = format!("{id}{ext}");
        let full_path = self.safe_join_filename(&filename)?;
        let tmp_path = self.safe_join_filename(&format!("{filename}.tmp"))?;

        let mut opts = OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path).map_err(|e| e.to_string())?;
        if let Err(e) = f.write_all(data).and_then(|_| f.flush()) {
            drop(f);
            let _ = fs::remove_file(&tmp_path);
            return Err(e.to_string());
        }
        drop(f);
        if let Err(e) = fs::rename(&tmp_path, &full_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e.to_string());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&full_path, fs::Permissions::from_mode(0o600));
        }
        Ok(FileMeta {
            id,
            filename,
            path: full_path.to_string_lossy().into_owned(),
            mime_type: mime_type_for_ext(ext).to_string(),
            size: data.len() as u64,
            created_at: now_epoch(),
        })
    }

    /// Strict media ID resolution: accepts `<hex_id>` or `<hex_id>.<ext>`,
    /// rejects any traversal (`..`, `/`, `\`, `\0`, percent-encoded variants,
    /// symlinks escaping `<data_dir>/media/`).
    pub fn resolve(&self, raw_id: &str) -> Result<FileMeta, String> {
        let decoded = percent_decode(raw_id);
        let trimmed = decoded.trim();
        if trimmed.is_empty()
            || raw_id.contains("..")
            || raw_id.contains('/')
            || raw_id.contains('\\')
            || raw_id.contains('\0')
            || trimmed.contains("..")
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains('\0')
        {
            return Err("not found".to_string());
        }
        let lower = trimmed.to_lowercase();
        let (id, requested_ext) = match lower.split_once('.') {
            Some((head, tail)) => {
                if tail.is_empty() || tail.contains('.') || !tail.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return Err("not found".to_string());
                }
                (head, Some(tail))
            }
            None => (lower.as_str(), None),
        };
        if !is_media_id_valid(id) {
            return Err("not found".to_string());
        }
        let entries = fs::read_dir(&self.dir).map_err(|e| e.to_string())?;
        let prefix = format!("{id}.");
        for entry in entries.flatten() {
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if !file_type.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) || name.ends_with(".tmp") {
                continue;
            }
            if let Some(req_ext) = requested_ext {
                if !name.eq_ignore_ascii_case(&format!("{id}.{req_ext}")) {
                    continue;
                }
            }
            let candidate = match self.safe_join_filename(&name) {
                Ok(p) => p,
                Err(_) => continue,
            };
            let canon = match self.verify_contained_file(&candidate) {
                Ok(p) => p,
                Err(_) => continue,
            };
            let meta = match fs::metadata(&canon) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let ext = canon
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            let created_at = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            return Ok(FileMeta {
                id: id.to_string(),
                filename: name,
                path: canon.to_string_lossy().into_owned(),
                mime_type: mime_type_for_ext(ext).to_string(),
                size: meta.len(),
                created_at,
            });
        }
        Err("not found".to_string())
    }

    pub fn open(&self, raw_id: &str) -> Result<(File, FileMeta), String> {
        let meta = self.resolve(raw_id)?;
        let canon = self.verify_contained_file(Path::new(&meta.path))?;
        let f = File::open(&canon).map_err(|_| "not found".to_string())?;
        Ok((f, meta))
    }

    pub fn prune_older_than(&self, max_age: Duration) -> usize {
        if max_age.is_zero() {
            return 0;
        }
        let cutoff = match SystemTime::now().checked_sub(max_age) {
            Some(c) => c,
            None => return 0,
        };
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return 0;
        };
        let mut removed = 0usize;
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_file() {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let Ok(modified) = meta.modified() else { continue };
            if modified < cutoff {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Ok(full) = self.safe_join_filename(&name) {
                    if fs::remove_file(full).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        removed
    }
}

fn ensure_media_store(state: &ApiState) -> Option<MediaStore> {
    if state.data_dir.as_os_str().is_empty() {
        return None;
    }
    let db_str = state.pool.db_path().to_string_lossy();
    if db_str == ":memory:" || db_str.starts_with("file::memory:") {
        return None;
    }
    MediaStore::new(&state.data_dir).ok()
}

// ---------------------------------------------------------------------------
// SQLite `media_tasks` persistence (exact Go schema)
// ---------------------------------------------------------------------------

pub fn ensure_media_tasks_schema(pool: &StoragePool) -> Result<(), String> {
    pool.with_writer(|conn| {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS media_tasks (
                id TEXT PRIMARY KEY,
                modality TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                upstream_task_id TEXT DEFAULT '',
                status_url TEXT DEFAULT '',
                response_url TEXT DEFAULT '',
                status TEXT NOT NULL,
                progress INTEGER DEFAULT 0,
                prompt_summary TEXT DEFAULT '',
                output_url TEXT DEFAULT '',
                local_media_id TEXT DEFAULT '',
                mime_type TEXT DEFAULT '',
                error_msg TEXT DEFAULT '',
                client TEXT DEFAULT '',
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                completed_at INTEGER DEFAULT 0,
                expires_at INTEGER DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_media_tasks_created_at ON media_tasks(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_media_tasks_modality ON media_tasks(modality);
            CREATE INDEX IF NOT EXISTS idx_media_tasks_status ON media_tasks(status);",
        )?;
        Ok(())
    })
    .map_err(|e| e.to_string())
}

fn row_to_media_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<MediaTask> {
    let mut task = MediaTask {
        id: row.get(0)?,
        object: String::new(),
        modality: row.get(1)?,
        provider: row.get(2)?,
        model: row.get(3)?,
        upstream_task_id: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        status_url: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
        response_url: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
        status: row.get(7)?,
        progress: row.get::<_, Option<i64>>(8)?.unwrap_or(0),
        prompt_summary: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
        output_url: row.get::<_, Option<String>>(10)?.unwrap_or_default(),
        video_url: String::new(),
        audio_url: String::new(),
        image_url: String::new(),
        content_url: String::new(),
        local_media_id: row.get::<_, Option<String>>(11)?.unwrap_or_default(),
        mime_type: row.get::<_, Option<String>>(12)?.unwrap_or_default(),
        error_msg: row.get::<_, Option<String>>(13)?.unwrap_or_default(),
        client: row.get::<_, Option<String>>(14)?.unwrap_or_default(),
        created_at: row.get(15)?,
        updated_at: row.get(16)?,
        completed_at: row.get::<_, Option<i64>>(17)?.unwrap_or(0),
        expires_at: row.get::<_, Option<i64>>(18)?.unwrap_or(0),
        inline_bytes: Vec::new(),
    };
    task.fill_url_aliases();
    Ok(task)
}

pub fn save_media_task(pool: &StoragePool, task: &mut MediaTask) -> Result<(), String> {
    ensure_media_tasks_schema(pool)?;
    let now = now_epoch();
    if task.created_at == 0 {
        task.created_at = now;
    }
    task.updated_at = now;
    if task.is_terminal() && task.completed_at == 0 {
        task.completed_at = now;
    }
    let summary = truncate_prompt_summary(&task.prompt_summary, 240);
    pool.with_writer(|conn| {
        conn.execute(
            "INSERT INTO media_tasks (
                id, modality, provider, model, upstream_task_id, status_url, response_url,
                status, progress, prompt_summary, output_url, local_media_id, mime_type,
                error_msg, client, created_at, updated_at, completed_at, expires_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
            ON CONFLICT(id) DO UPDATE SET
                status = CASE
                    WHEN media_tasks.status IN ('completed', 'failed') THEN media_tasks.status
                    ELSE excluded.status
                END,
                progress = CASE
                    WHEN media_tasks.status IN ('completed', 'failed') THEN media_tasks.progress
                    ELSE excluded.progress
                END,
                upstream_task_id = CASE WHEN excluded.upstream_task_id != '' THEN excluded.upstream_task_id ELSE media_tasks.upstream_task_id END,
                status_url = CASE WHEN excluded.status_url != '' THEN excluded.status_url ELSE media_tasks.status_url END,
                response_url = CASE WHEN excluded.response_url != '' THEN excluded.response_url ELSE media_tasks.response_url END,
                output_url = CASE WHEN excluded.output_url != '' THEN excluded.output_url ELSE media_tasks.output_url END,
                local_media_id = CASE WHEN excluded.local_media_id != '' THEN excluded.local_media_id ELSE media_tasks.local_media_id END,
                mime_type = CASE WHEN excluded.mime_type != '' THEN excluded.mime_type ELSE media_tasks.mime_type END,
                error_msg = CASE
                    WHEN media_tasks.status IN ('completed', 'failed') THEN media_tasks.error_msg
                    ELSE excluded.error_msg
                END,
                updated_at = excluded.updated_at,
                completed_at = CASE WHEN excluded.completed_at > 0 THEN excluded.completed_at ELSE media_tasks.completed_at END,
                expires_at = CASE WHEN excluded.expires_at > 0 THEN excluded.expires_at ELSE media_tasks.expires_at END",
            params![
                task.id,
                task.modality,
                task.provider,
                task.model,
                task.upstream_task_id,
                task.status_url,
                task.response_url,
                task.status,
                task.progress,
                summary,
                task.output_url,
                task.local_media_id,
                task.mime_type,
                task.error_msg,
                task.client,
                task.created_at,
                task.updated_at,
                task.completed_at,
                task.expires_at,
            ],
        )?;
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    task.prompt_summary = summary;
    task.fill_url_aliases();
    Ok(())
}

pub fn get_media_task(pool: &StoragePool, id: &str) -> Result<Option<MediaTask>, String> {
    ensure_media_tasks_schema(pool)?;
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    pool.with_reader(|conn| {
        match conn.query_row(
            "SELECT id, modality, provider, model, upstream_task_id, status_url, response_url,
                    status, progress, prompt_summary, output_url, local_media_id, mime_type,
                    error_msg, client, created_at, updated_at, completed_at, expires_at
             FROM media_tasks
             WHERE id = ?1",
            params![trimmed],
            row_to_media_task,
        ) {
            Ok(task) => Ok(Some(task)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    })
    .map_err(|e| e.to_string())
}

pub fn list_media_tasks(
    pool: &StoragePool,
    modality: &str,
    limit: usize,
) -> Result<Vec<MediaTask>, String> {
    ensure_media_tasks_schema(pool)?;
    let effective_limit = if limit == 0 || limit > 100 { 30 } else { limit } as i64;
    let mod_norm = modality.trim().to_lowercase();
    pool.with_reader(|conn| {
        let mut out = Vec::new();
        if !mod_norm.is_empty() && mod_norm != "all" {
            let mut stmt = conn.prepare(
                "SELECT id, modality, provider, model, upstream_task_id, status_url, response_url,
                        status, progress, prompt_summary, output_url, local_media_id, mime_type,
                        error_msg, client, created_at, updated_at, completed_at, expires_at
                 FROM media_tasks
                 WHERE modality = ?1
                 ORDER BY created_at DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![mod_norm, effective_limit], row_to_media_task)?;
            for row in rows.flatten() {
                out.push(row);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, modality, provider, model, upstream_task_id, status_url, response_url,
                        status, progress, prompt_summary, output_url, local_media_id, mime_type,
                        error_msg, client, created_at, updated_at, completed_at, expires_at
                 FROM media_tasks
                 ORDER BY created_at DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![effective_limit], row_to_media_task)?;
            for row in rows.flatten() {
                out.push(row);
            }
        }
        Ok(out)
    })
    .map_err(|e| e.to_string())
}

pub fn delete_media_task(pool: &StoragePool, id: &str) -> Result<bool, String> {
    ensure_media_tasks_schema(pool)?;
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    pool.with_writer(|conn| {
        let n = conn.execute("DELETE FROM media_tasks WHERE id = ?1", params![trimmed])?;
        Ok(n > 0)
    })
    .map_err(|e| e.to_string())
}

pub fn prune_old_media_tasks(pool: &StoragePool, retention_days: i64) -> Result<i64, String> {
    if retention_days <= 0 {
        return Ok(0);
    }
    ensure_media_tasks_schema(pool)?;
    let cutoff = now_epoch() - retention_days * 86_400;
    pool.with_writer(|conn| {
        let n = conn.execute("DELETE FROM media_tasks WHERE created_at < ?1", params![cutoff])?;
        Ok(n as i64)
    })
    .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// SSRF Guards & Safe HTTP Fetching
// ---------------------------------------------------------------------------

fn is_cloud_metadata_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_lowercase();
    if h == "metadata.google.internal" || h == "metadata" || h == "instance-data" {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_link_local() || v4.is_multicast(),
            IpAddr::V6(v6) => {
                let seg = v6.segments()[0];
                (seg & 0xffc0) == 0xfe80
                    || v6.is_multicast()
                    || v6.to_string().eq_ignore_ascii_case("fd00:ec2::254")
            }
        };
    }
    false
}

fn is_loopback_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .to_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().map(|v4| v4.is_loopback()).unwrap_or(false)
            }
        };
    }
    false
}

fn is_blocked_media_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1])) // CGNAT 100.64.0.0/10
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_media_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (seg & 0xffc0) == 0xfe80 // link-local fe80::/10
        }
    }
}

/// Strictly validate a remote media URL (`audio_url`, `image_url`, upstream `output_url`).
pub fn validate_safe_media_url(raw_url: &str) -> Result<reqwest::Url, String> {
    let trimmed = raw_url.trim();
    let parsed = reqwest::Url::parse(trimmed).map_err(|e| format!("invalid media URL: {e}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!("blocked unsupported media URL scheme {:?}", parsed.scheme()));
    }
    let host = parsed.host_str().unwrap_or("");
    if host.is_empty() {
        return Err("invalid media URL: missing host".to_string());
    }
    if is_cloud_metadata_host(host) {
        return Err(format!("blocked cloud metadata host {host}"));
    }
    if adapter::is_private_media_url(trimmed) || is_loopback_host(host) {
        return Err(format!("blocked private or loopback media URL host {host}"));
    }
    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        if is_blocked_media_ip(ip) {
            return Err(format!("blocked private or reserved media IP {ip}"));
        }
    }
    Ok(parsed)
}

async fn check_dns_not_internal(host: &str, port: u16) -> Result<(), String> {
    let clean = host.trim().trim_matches(|c| c == '[' || c == ']');
    if clean.is_empty() {
        return Err("blocked empty host".to_string());
    }
    if is_cloud_metadata_host(clean) || is_loopback_host(clean) {
        return Err(format!("blocked internal host {clean}"));
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        if is_blocked_media_ip(ip) {
            return Err(format!("blocked internal IP {ip}"));
        }
        return Ok(());
    }
    if let Ok(addrs) = tokio::net::lookup_host((clean, port)).await {
        for addr in addrs {
            if is_blocked_media_ip(addr.ip()) {
                return Err(format!(
                    "blocked media host {clean} resolving to internal IP {}",
                    addr.ip()
                ));
            }
        }
    }
    Ok(())
}

fn no_redirect_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(RedirectPolicy::none())
        .timeout(timeout)
        .build()
        .map_err(|e| format!("failed to build http client: {e}"))
}

fn is_redirect_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

fn strip_auth_headers(headers: &mut Vec<(String, String)>) {
    headers.retain(|(k, _)| {
        let kl = k.to_lowercase();
        kl != "authorization"
            && kl != "x-goog-api-key"
            && kl != "x-api-key"
            && kl != "x-goog-user-project"
    });
}

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .unwrap_or("")
            .eq_ignore_ascii_case(b.host_str().unwrap_or(""))
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Safe HTTP(S) GET for remote media URLs (`output_url`, `audio_url`, `image_url`):
/// blocks private/loopback/link-local/metadata hosts on initial URL and every redirect hop,
/// strips auth headers cross-origin, enforces `max_bytes`.
async fn fetch_safe_media_bytes(
    raw_url: &str,
    max_bytes: usize,
    mut extra_headers: Vec<(String, String)>,
) -> Result<(Vec<u8>, String), MediaError> {
    let client = no_redirect_client(Duration::from_secs(120))
        .map_err(|m| MediaError::new(502, m))?;
    let mut cur_url = validate_safe_media_url(raw_url).map_err(|m| MediaError::new(400, m))?;
    let orig_url = cur_url.clone();

    for hop in 0..=MAX_REDIRECT_HOPS {
        let port = cur_url.port_or_known_default().unwrap_or(443);
        check_dns_not_internal(cur_url.host_str().unwrap_or(""), port)
            .await
            .map_err(|m| MediaError::new(400, m))?;

        let mut rb = client.get(cur_url.as_str());
        for (k, v) in &extra_headers {
            if !k.trim().is_empty() && !v.trim().is_empty() {
                rb = rb.header(k.as_str(), v.as_str());
            }
        }
        let resp = rb.send().await.map_err(|e| MediaError::new(502, e.to_string()))?;
        if is_redirect_status(resp.status()) {
            if hop == MAX_REDIRECT_HOPS {
                return Err(MediaError::new(502, "too many redirects".to_string()));
            }
            let Some(loc) = resp.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()) else {
                return Err(MediaError::new(502, "redirect missing Location header".to_string()));
            };
            let next_url = cur_url
                .join(loc.trim())
                .map_err(|e| MediaError::new(502, format!("invalid redirect URL: {e}")))?;
            validate_safe_media_url(next_url.as_str()).map_err(|m| MediaError::new(400, m))?;
            if !same_origin(&orig_url, &next_url) {
                strip_auth_headers(&mut extra_headers);
                extra_headers.clear();
            }
            cur_url = next_url;
            continue;
        }
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let err_body = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
            return Err(MediaError::new(
                status,
                format!("media download returned HTTP {status}: {err_body}"),
            ));
        }
        let mut ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if ct.is_empty() || ct.eq_ignore_ascii_case("application/octet-stream") {
            ct = infer_mime_type_from_uri(raw_url, "application/octet-stream");
        }
        let bytes = read_bounded_response_bytes(resp, max_bytes).await?;
        return Ok((bytes, ct));
    }
    Err(MediaError::new(502, "too many redirects".to_string()))
}

/// Safe upstream request sender for configured provider API endpoints:
/// - Validates initial URL via `adapter::validate_upstream_url` (allows loopback for
///   local providers/tests, blocks link-local/metadata/non-http).
/// - Follows up to 5 redirects manually, blocking metadata always and blocking
///   private/loopback redirects if the initial URL was non-loopback.
/// - Strips auth headers on cross-origin or scheme-downgrade redirects.
async fn send_safe_upstream(
    method: Method,
    raw_url: &str,
    mut headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<reqwest::Response, MediaError> {
    adapter::validate_upstream_url(raw_url).map_err(|m| MediaError::new(400, m))?;
    let client = no_redirect_client(timeout).map_err(|m| MediaError::new(502, m))?;
    let mut cur_url = reqwest::Url::parse(raw_url)
        .map_err(|e| MediaError::new(400, format!("invalid upstream URL: {e}")))?;
    let orig_url = cur_url.clone();
    let orig_loopback = is_loopback_host(orig_url.host_str().unwrap_or(""));
    let mut cur_method = method;
    let mut cur_body = body;

    for hop in 0..=MAX_REDIRECT_HOPS {
        let mut rb = client.request(cur_method.clone(), cur_url.as_str());
        for (k, v) in &headers {
            if !k.trim().is_empty() {
                rb = rb.header(k.as_str(), v.as_str());
            }
        }
        if let Some(ref b) = cur_body {
            rb = rb.body(b.clone());
        }
        let resp = rb.send().await.map_err(|e| MediaError::new(502, e.to_string()))?;
        if !is_redirect_status(resp.status()) {
            return Ok(resp);
        }
        if hop == MAX_REDIRECT_HOPS {
            return Err(MediaError::new(502, "too many redirects".to_string()));
        }
        let code = resp.status().as_u16();
        let Some(loc) = resp.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()) else {
            return Ok(resp);
        };
        let next_url = cur_url
            .join(loc.trim())
            .map_err(|e| MediaError::new(502, format!("invalid redirect URL: {e}")))?;
        if next_url.scheme() != "http" && next_url.scheme() != "https" {
            return Err(MediaError::new(400, "blocked non-http redirect".to_string()));
        }
        if is_cloud_metadata_host(next_url.host_str().unwrap_or("")) {
            return Err(MediaError::new(
                400,
                "blocked redirect to cloud metadata endpoint".to_string(),
            ));
        }
        if !orig_loopback {
            validate_safe_media_url(next_url.as_str()).map_err(|m| MediaError::new(400, m))?;
            let port = next_url.port_or_known_default().unwrap_or(443);
            check_dns_not_internal(next_url.host_str().unwrap_or(""), port)
                .await
                .map_err(|m| MediaError::new(400, m))?;
        }
        if !same_origin(&orig_url, &next_url) {
            strip_auth_headers(&mut headers);
        }
        if code == 303 || ((code == 301 || code == 302) && cur_method == Method::POST) {
            cur_method = Method::GET;
            cur_body = None;
            headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-type"));
        }
        cur_url = next_url;
    }
    Err(MediaError::new(502, "too many redirects".to_string()))
}

async fn read_bounded_response_bytes(
    mut resp: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, MediaError> {
    if let Some(len) = resp.content_length() {
        if len as usize > limit {
            return Err(MediaError::new(
                502,
                format!("media response exceeds max size ({limit} bytes)"),
            ));
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MediaError::new(502, e.to_string()))?
    {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(MediaError::new(
                502,
                format!("media response exceeds max size ({limit} bytes)"),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn read_bounded_text(resp: reqwest::Response, limit: usize) -> String {
    match read_bounded_response_bytes(resp, limit).await {
        Ok(b) => String::from_utf8_lossy(&b).trim().to_string(),
        Err(_) => String::new(),
    }
}

fn redact_secrets(mut msg: String, secrets: &[&str]) -> String {
    for s in secrets {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            msg = adapter::redact_query_secret(&msg, trimmed);
        }
    }
    msg
}

// ---------------------------------------------------------------------------
// Media Error & Status Mapping (exact parity with internal/server/media_api.go)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct MediaError {
    status: u16,
    message: String,
    frozen: bool,
    retry_after_secs: Option<u64>,
}

impl MediaError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            frozen: false,
            retry_after_secs: None,
        }
    }

    fn frozen(providers: Vec<String>, retry_after_secs: u64) -> Self {
        Self {
            status: 429,
            message: format!(
                "rate limit frozen for provider(s): {}",
                providers.join(", ")
            ),
            frozen: true,
            retry_after_secs: Some(retry_after_secs.max(1)),
        }
    }

    fn redacted(mut self, secrets: &[&str]) -> Self {
        self.message = redact_secrets(self.message, secrets);
        self
    }

    fn http_status(&self) -> u16 {
        if self.frozen {
            return 429;
        }
        match self.status {
            400 | 401 | 402 | 403 | 404 | 408 | 413 | 422 | 429 | 503 | 504 => self.status,
            s if s >= 500 => 502,
            _ => {
                let lower = self.message.to_lowercase();
                if lower.contains("http 401") {
                    401
                } else if lower.contains("http 402") {
                    402
                } else if lower.contains("http 403") {
                    403
                } else if lower.contains("http 404") {
                    404
                } else if lower.contains("http 413") {
                    413
                } else if lower.contains("http 422") {
                    422
                } else if lower.contains("http 429") {
                    429
                } else if lower.contains("http 5") {
                    502
                } else if lower.contains("invalid ")
                    && (lower.contains("response") || lower.contains("json"))
                {
                    502
                } else if lower.contains("http 400")
                    || lower.contains("missing ")
                    || lower.contains("invalid ")
                    || lower.contains("no active provider")
                    || lower.contains("blocked ")
                {
                    400
                } else {
                    502
                }
            }
        }
    }
}

fn openai_error(status: u16, typ: &str, code: &str, message: &str) -> Response {
    let sc = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        sc,
        Json(json!({
            "error": {
                "message": message,
                "type": typ,
                "code": code,
            }
        })),
    )
        .into_response()
}

fn media_error_response(err: &MediaError, code: &str) -> Response {
    let status = err.http_status();
    let typ = if status == 429 {
        "rate_limit_error"
    } else if (400..500).contains(&status) {
        "invalid_request_error"
    } else {
        "upstream_error"
    };
    let mut resp = openai_error(status, typ, code, &err.message);
    if let Some(secs) = err.retry_after_secs {
        if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
    }
    resp
}

fn apply_media_security_headers(headers: &mut HeaderMap, content_type: &str) {
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    if content_type == "application/octet-stream" {
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
    }
}

fn apply_provider_headers(resp: &mut Response, provider: &str, model: &str) {
    if let Ok(v) = HeaderValue::from_str(provider) {
        resp.headers_mut().insert("x-provider", v.clone());
        resp.headers_mut().insert("x-gateway-upstream", v);
    }
    if let Ok(v) = HeaderValue::from_str(model) {
        resp.headers_mut().insert("x-gateway-model", v);
    }
}

// ---------------------------------------------------------------------------
// Auth & Request Utilities
// ---------------------------------------------------------------------------

fn is_media_admin_alias(path: &str) -> bool {
    path.starts_with("/api/playground/") || path.starts_with("/api/media")
}

fn check_public_auth(state: &ApiState, req: &Request) -> bool {
    let headers = req.headers();
    let token = header_str(headers, "x-lapwing-token");
    if guard::lapwing_token_valid(token, &state.admin_token) {
        return true;
    }
    let peer_is_loopback = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().is_loopback())
        .unwrap_or(false);
    let master = state.master_key();
    let q_key = query_param(req.uri().query(), "key");
    guard::master_key_allows(
        &master,
        peer_is_loopback,
        header_str(headers, "authorization"),
        header_str(headers, "x-api-key"),
        header_str(headers, "x-goog-api-key"),
        q_key.as_deref(),
    )
}

fn unauthorized_response() -> Response {
    openai_error(
        401,
        "invalid_request_error",
        "invalid_api_key",
        "Incorrect API key provided.",
    )
}

fn target_provider_from_headers(headers: &HeaderMap) -> (String, bool) {
    let mut prov = String::new();
    for h in ["x-target-provider", "x-provider", "x-gateway-provider"] {
        if let Some(v) = header_str(headers, h) {
            let t = v.trim();
            if !t.is_empty() {
                prov = t.to_string();
                break;
            }
        }
    }
    let no_fb = header_str(headers, "x-no-fallback")
        .map(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    (prov, no_fb)
}

fn detect_media_client(path: &str, headers: &HeaderMap) -> String {
    if path.starts_with("/api/playground/") {
        return "playground".to_string();
    }
    for h in ["x-client", "x-lapwing-client", "user-agent"] {
        if let Some(v) = header_str(headers, h) {
            let t = v.trim();
            if !t.is_empty() {
                return t.chars().take(64).collect();
            }
        }
    }
    "Unknown".to_string()
}

fn effective_target(a: &str, b: &str) -> String {
    if !a.trim().is_empty() {
        a.trim().to_string()
    } else {
        b.trim().to_string()
    }
}

fn attach_task_content_url(task: &mut MediaTask, is_playground: bool) {
    task.fill_url_aliases();
    task.content_url = if is_playground {
        format!("/api/playground/tasks/{}/content", task.id)
    } else {
        format!("/v1/tasks/{}/content", task.id)
    };
    if !task.local_media_id.is_empty() && task.output_url.is_empty() {
        task.output_url = if is_playground {
            format!("/api/media/{}", task.local_media_id)
        } else {
            format!("/v1/media/{}", task.local_media_id)
        };
        task.fill_url_aliases();
    }
}

fn cache_inline_bytes_if_present(state: &ApiState, task: &mut MediaTask) {
    if task.inline_bytes.is_empty() {
        return;
    }
    let Some(store) = ensure_media_store(state) else {
        task.inline_bytes.clear();
        return;
    };
    let mt = if !task.mime_type.is_empty() {
        task.mime_type.as_str()
    } else {
        match task.modality.as_str() {
            "music" | "audio_tts" => "audio/mpeg",
            "image" => "image/png",
            _ => "video/mp4",
        }
    };
    if let Ok(meta) = store.save_bytes(&task.inline_bytes, mt, "") {
        task.local_media_id = meta.id;
        task.mime_type = meta.mime_type;
        let _ = save_media_task(&state.pool, task);
    }
    task.inline_bytes.clear();
}

async fn read_request_bytes(req: Request, max_bytes: usize) -> Result<Bytes, MediaError> {
    axum::body::to_bytes(req.into_body(), max_bytes)
        .await
        .map_err(|e| MediaError::new(400, format!("Failed to read request body: {e}")))
}

// ---------------------------------------------------------------------------
// Manual multipart/form-data parser & builder (zero extra crates)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct MultipartPart {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
    data: Vec<u8>,
}

fn extract_multipart_boundary(content_type: &str) -> Result<String, String> {
    let mut is_multipart = false;
    let mut boundary = None;
    for (idx, seg) in content_type.split(';').enumerate() {
        let s = seg.trim();
        if idx == 0 {
            if s.eq_ignore_ascii_case("multipart/form-data") {
                is_multipart = true;
            }
            continue;
        }
        if let Some((k, v)) = s.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let mut val = v.trim();
                if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
                    val = &val[1..val.len() - 1];
                }
                boundary = Some(val.to_string());
            }
        }
    }
    if !is_multipart {
        return Err("content-type is not multipart/form-data".to_string());
    }
    match boundary {
        Some(b) if !b.is_empty() && b.len() <= 200 => Ok(b),
        _ => Err("missing or invalid multipart boundary".to_string()),
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_disposition_param(header_val: &str, key: &str) -> Option<String> {
    for seg in header_val.split(';').skip(1) {
        let s = seg.trim();
        let Some((k, v)) = s.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case(key) {
            let val = v.trim();
            if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
                let inner = &val[1..val.len() - 1];
                let mut out = String::with_capacity(inner.len());
                let mut chars = inner.chars();
                while let Some(c) = chars.next() {
                    if c == '\\' {
                        if let Some(next) = chars.next() {
                            out.push(next);
                        }
                    } else {
                        out.push(c);
                    }
                }
                return Some(out);
            }
            return Some(val.to_string());
        }
    }
    None
}

fn parse_multipart_form(content_type: &str, body: &[u8]) -> Result<Vec<MultipartPart>, String> {
    let boundary = extract_multipart_boundary(content_type)?;
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut parts = Vec::new();

    let Some(first_pos) = find_bytes(body, delim_bytes) else {
        return Err("multipart boundary not found in body".to_string());
    };
    let mut cursor = first_pos + delim_bytes.len();

    while cursor < body.len() {
        // Closing delimiter `--<boundary>--`
        if body[cursor..].starts_with(b"--") {
            break;
        }
        // Skip CRLF / LF after delimiter
        if body[cursor..].starts_with(b"\r\n") {
            cursor += 2;
        } else if body[cursor..].starts_with(b"\n") {
            cursor += 1;
        } else {
            return Err("malformed multipart boundary line".to_string());
        }

        let Some(next_pos) = find_bytes(&body[cursor..], delim_bytes) else {
            return Err("unterminated multipart body".to_string());
        };
        let mut raw_part = &body[cursor..cursor + next_pos];
        cursor += next_pos + delim_bytes.len();

        // Strip trailing CRLF/LF belonging to the next boundary delimiter
        if raw_part.ends_with(b"\r\n") {
            raw_part = &raw_part[..raw_part.len() - 2];
        } else if raw_part.ends_with(b"\n") {
            raw_part = &raw_part[..raw_part.len() - 1];
        }

        // Split headers and body
        let (hdr_bytes, data_bytes) = if let Some(pos) = find_bytes(raw_part, b"\r\n\r\n") {
            (&raw_part[..pos], &raw_part[pos + 4..])
        } else if let Some(pos) = find_bytes(raw_part, b"\n\n") {
            (&raw_part[..pos], &raw_part[pos + 2..])
        } else {
            return Err("multipart part missing header terminator".to_string());
        };

        let hdr_text = String::from_utf8_lossy(hdr_bytes);
        let mut name = None;
        let mut filename = None;
        let mut part_ct = None;
        for line in hdr_text.lines() {
            if let Some((hk, hv)) = line.split_once(':') {
                let hk_l = hk.trim().to_lowercase();
                let hv_t = hv.trim();
                if hk_l == "content-disposition" {
                    name = parse_disposition_param(hv_t, "name");
                    filename = parse_disposition_param(hv_t, "filename");
                } else if hk_l == "content-type" {
                    part_ct = Some(hv_t.to_string());
                }
            }
        }
        let Some(field_name) = name else {
            continue;
        };
        parts.push(MultipartPart {
            name: field_name,
            filename,
            content_type: part_ct,
            data: data_bytes.to_vec(),
        });
    }
    Ok(parts)
}

fn sanitize_mime_header_value(s: &str) -> String {
    s.replace(['\r', '\n'], "").trim().to_string()
}

fn build_multipart_body(
    fields: &[(&str, &str)],
    file_field: &str,
    filename: &str,
    file_mime: &str,
    file_data: &[u8],
) -> (String, Vec<u8>) {
    let boundary = format!("lapwing-{}", random_hex(16));
    let mut body = Vec::with_capacity(file_data.len() + 512);
    for (k, v) in fields {
        let clean_k = sanitize_mime_header_value(k).replace('"', "_");
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{clean_k}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(v.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    let clean_field = sanitize_mime_header_value(file_field).replace('"', "_");
    let clean_file = sanitize_mime_header_value(filename).replace('"', "_");
    let clean_mime = sanitize_mime_header_value(file_mime);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{clean_field}\"; filename=\"{clean_file}\"\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {clean_mime}\r\n\r\n").as_bytes());
    body.extend_from_slice(file_data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

// ---------------------------------------------------------------------------
// Media Provider Kind & Routing (mirror internal/router/media.go)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaProviderKind {
    OpenAI,
    GeminiStudio,
    GeminiVertex,
    Fal,
    Kie,
    Replicate,
    SeeAPI,
}

fn media_provider_kind(provider_type: &str) -> Option<MediaProviderKind> {
    match provider_type.trim().to_lowercase().as_str() {
        "openai_compatible" | "openai_chat" | "openai_responses" | "openrouter" | "nvidia" => {
            Some(MediaProviderKind::OpenAI)
        }
        "google_ai_studio" | "ai_studio" => Some(MediaProviderKind::GeminiStudio),
        "gcp_vertex_ai" | "vertex_ai" | "gcp" => Some(MediaProviderKind::GeminiVertex),
        "fal" | "fal_ai" => Some(MediaProviderKind::Fal),
        "kie" | "kie_ai" => Some(MediaProviderKind::Kie),
        "replicate" => Some(MediaProviderKind::Replicate),
        "seeapi" | "see_api" => Some(MediaProviderKind::SeeAPI),
        _ => None,
    }
}

fn is_gemini_provider(kind: MediaProviderKind) -> bool {
    matches!(
        kind,
        MediaProviderKind::GeminiStudio | MediaProviderKind::GeminiVertex
    )
}

#[derive(Debug, Clone)]
struct MediaCandidate {
    provider_name: String,
    model: String,
    kind: MediaProviderKind,
}

fn provider_owns_literal_model(snap: &CatalogSnapshot, p: &ProviderEntry, raw_model: &str) -> bool {
    let target = raw_model.trim();
    snap.models()[p.model_range.clone()]
        .iter()
        .any(|m| snap.model_id(m).trim().eq_ignore_ascii_case(target))
}

fn split_media_provider_prefix(
    snap: &CatalogSnapshot,
    raw_model: &str,
    target_provider: &str,
) -> (String, String) {
    let m = raw_model.trim();
    let tp = target_provider.trim();
    if !tp.is_empty() && !tp.eq_ignore_ascii_case("auto") {
        if let Some((prefix, rest)) = m.split_once('/') {
            if prefix.trim().eq_ignore_ascii_case(tp) && !rest.trim().is_empty() {
                if let Some(p) = snap
                    .providers()
                    .iter()
                    .find(|p| snap.provider_name(p).eq_ignore_ascii_case(tp))
                {
                    if provider_owns_literal_model(snap, p, m) {
                        return (snap.provider_name(p).to_string(), m.to_string());
                    }
                }
                return (tp.to_string(), rest.trim().to_string());
            }
        }
        return (tp.to_string(), m.to_string());
    }
    if let Some((prefix, rest)) = m.split_once('/') {
        let pref = prefix.trim();
        let rest_t = rest.trim();
        if !pref.is_empty() && !rest_t.is_empty() {
            if let Some(p) = snap
                .providers()
                .iter()
                .find(|p| snap.provider_name(p).eq_ignore_ascii_case(pref))
            {
                if provider_owns_literal_model(snap, p, m) {
                    return (snap.provider_name(p).to_string(), m.to_string());
                }
                if !provider_owns_literal_model(snap, p, rest_t) {
                    let another_owns = snap.providers().iter().any(|other| {
                        !snap
                            .provider_name(other)
                            .eq_ignore_ascii_case(snap.provider_name(p))
                            && provider_owns_literal_model(snap, other, m)
                    });
                    if another_owns {
                        return (String::new(), m.to_string());
                    }
                }
                return (snap.provider_name(p).to_string(), rest_t.to_string());
            }
        }
    }
    (String::new(), m.to_string())
}

fn match_model_on_provider(snap: &CatalogSnapshot, p: &ProviderEntry, target: &str) -> String {
    let clean = normalize_model_id(target);
    for m in &snap.models()[p.model_range.clone()] {
        let id = snap.model_id(m);
        if id.eq_ignore_ascii_case(target) || normalize_model_id(id) == clean {
            return id.to_string();
        }
    }
    target.to_string()
}

fn expand_route_leaf_targets(
    snap: &CatalogSnapshot,
    route_id: &str,
    visited: &mut HashSet<String>,
    depth: usize,
) -> Vec<(String, String)> {
    if depth > 10 || route_id.eq_ignore_ascii_case("auto") {
        return Vec::new();
    }
    let key = route_id.trim().to_lowercase();
    if !visited.insert(key.clone()) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(rc) = snap
        .routes()
        .iter()
        .find(|r| r.id.eq_ignore_ascii_case(route_id.trim()) && r.enabled)
    {
        for t in &rc.targets {
            if !t.enabled {
                continue;
            }
            if !t.route.trim().is_empty() {
                out.extend(expand_route_leaf_targets(snap, &t.route, visited, depth + 1));
                continue;
            }
            out.push((t.provider.clone(), t.model.clone()));
        }
    }
    visited.remove(&key);
    out
}

fn order_healthy_media_candidates(
    state: &ApiState,
    in_cands: Vec<MediaCandidate>,
) -> Vec<MediaCandidate> {
    if in_cands.is_empty() {
        return in_cands;
    }
    let mut healthy = Vec::with_capacity(in_cands.len());
    let mut cooled = Vec::new();
    for c in in_cands {
        if state.router.is_frozen(&c.provider_name)
            || !state
                .router
                .cooldown_remaining(&c.provider_name, &c.model)
                .is_zero()
        {
            cooled.push(c);
        } else {
            healthy.push(c);
        }
    }
    if !healthy.is_empty() {
        healthy
    } else {
        cooled
    }
}

fn filter_frozen_media_candidates(
    state: &ApiState,
    in_cands: Vec<MediaCandidate>,
) -> Result<Vec<MediaCandidate>, MediaError> {
    if in_cands.is_empty() {
        return Ok(in_cands);
    }
    let snap = state.snapshot();
    let mut unfrozen = Vec::with_capacity(in_cands.len());
    let mut frozen_names = Vec::new();
    let mut seen_frozen = HashSet::new();
    for c in in_cands {
        let dedicated = snap
            .provider_by_name(&c.provider_name)
            .map(|p| is_media_only_provider_type(snap.arena_str(p.provider_type)))
            .unwrap_or(false);
        if dedicated && state.router.is_frozen(&c.provider_name) {
            let key = c.provider_name.to_lowercase();
            if seen_frozen.insert(key) {
                frozen_names.push(c.provider_name);
            }
            continue;
        }
        unfrozen.push(c);
    }
    if !unfrozen.is_empty() {
        return Ok(unfrozen);
    }
    if !frozen_names.is_empty() {
        frozen_names.sort();
        return Err(MediaError::frozen(frozen_names, 60));
    }
    Ok(unfrozen)
}

fn resolve_media_candidates(
    snap: &CatalogSnapshot,
    state: &ApiState,
    modality: &str,
    requested_model: &str,
    target_provider: &str,
    no_fallback: bool,
) -> Result<Vec<MediaCandidate>, MediaError> {
    let (prov_override, clean_req) =
        split_media_provider_prefix(snap, requested_model, target_provider);
    let is_auto = clean_req.is_empty() || clean_req.eq_ignore_ascii_case("auto");

    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    fn add_cand(
        candidates: &mut Vec<MediaCandidate>,
        seen: &mut HashSet<String>,
        snap: &CatalogSnapshot,
        p: &ProviderEntry,
        model_name: &str,
    ) {
        if !snap.provider_has_required_credentials(p) {
            return;
        }
        let Some(kind) = media_provider_kind(snap.arena_str(p.provider_type)) else {
            return;
        };
        let pname = snap.provider_name(p);
        let key = format!("{}\0{}", pname.to_lowercase(), model_name.to_lowercase());
        if seen.insert(key) {
            candidates.push(MediaCandidate {
                provider_name: pname.to_string(),
                model: model_name.to_string(),
                kind,
            });
        }
    }

    // Custom virtual route chain takes priority when no explicit provider pin is set.
    if prov_override.is_empty() && !is_auto {
        if let Some(rc) = snap
            .routes()
            .iter()
            .find(|r| r.id.eq_ignore_ascii_case(&clean_req) && !r.id.eq_ignore_ascii_case("auto") && r.enabled)
        {
            let mut visited = HashSet::new();
            let leaves = expand_route_leaf_targets(snap, &rc.id, &mut visited, 0);
            for (lp, lm) in leaves {
                let matching_provs: Vec<&ProviderEntry> = if lp.trim().is_empty() {
                    snap.providers()
                        .iter()
                        .filter(|p| snap.is_provider_active(snap.provider_name(p)))
                        .collect()
                } else {
                    snap.providers()
                        .iter()
                        .filter(|p| snap.provider_name(p).eq_ignore_ascii_case(lp.trim()))
                        .collect()
                };
                for p in matching_provs {
                    if !snap.is_provider_active(snap.provider_name(p)) {
                        continue;
                    }
                    let Some(kind) = media_provider_kind(snap.arena_str(p.provider_type)) else {
                        continue;
                    };
                    let matched = match_model_on_provider(snap, p, &lm);
                    if is_provider_model_disabled(snap, p, &matched) {
                        continue;
                    }
                    let c_mod = detect_model_modality(&matched);
                    let gemini_stt = modality == "audio_stt" && c_mod == "chat" && is_gemini_provider(kind);
                    if c_mod != modality && !gemini_stt {
                        continue;
                    }
                    add_cand(&mut candidates, &mut seen, snap, p, &matched);
                }
            }
            if candidates.is_empty() {
                return Err(MediaError::new(
                    400,
                    format!("route {:?} has no active {modality} targets", rc.id),
                ));
            }
            let mut ordered = order_healthy_media_candidates(state, candidates);
            if no_fallback && ordered.len() > 1 {
                ordered.truncate(1);
            }
            return Ok(ordered);
        }
    }

    // Explicit provider pin
    if !prov_override.is_empty() {
        let Some(p) = snap
            .providers()
            .iter()
            .find(|p| snap.provider_name(p).eq_ignore_ascii_case(&prov_override))
        else {
            return Err(MediaError::new(
                400,
                format!("provider {:?} not found", prov_override),
            ));
        };
        let pname = snap.provider_name(p);
        if !p.enabled || !snap.is_provider_active(pname) {
            return Err(MediaError::new(
                400,
                format!("provider {:?} is disabled", pname),
            ));
        }
        if !snap.provider_has_required_credentials(p) {
            return Err(MediaError::new(
                400,
                format!("provider {:?} is missing required credentials", pname),
            ));
        }
        if is_auto {
            for m in &snap.models()[p.model_range.clone()] {
                let id = snap.model_id(m);
                if detect_model_modality(id) == modality && !is_provider_model_disabled(snap, p, id) {
                    add_cand(&mut candidates, &mut seen, snap, p, id);
                }
            }
            if candidates.is_empty() && modality == "audio_stt" {
                if let Some(kind) = media_provider_kind(snap.arena_str(p.provider_type)) {
                    if is_gemini_provider(kind) {
                        for m in &snap.models()[p.model_range.clone()] {
                            let id = snap.model_id(m);
                            if detect_model_modality(id) == "chat"
                                && !is_provider_model_disabled(snap, p, id)
                            {
                                add_cand(&mut candidates, &mut seen, snap, p, id);
                            }
                        }
                    }
                }
            }
        } else {
            let matched = match_model_on_provider(snap, p, &clean_req);
            if !is_provider_model_disabled(snap, p, &matched) {
                add_cand(&mut candidates, &mut seen, snap, p, &matched);
            }
        }
        if candidates.is_empty() {
            return Err(MediaError::new(
                400,
                format!("no matching {modality} model found on provider {:?}", pname),
            ));
        }
        return Ok(order_healthy_media_candidates(state, candidates));
    }

    // Search across all active credentialed providers
    for p in snap.providers() {
        let pname = snap.provider_name(p);
        if !p.enabled || !snap.is_provider_active(pname) || !snap.provider_has_required_credentials(p) {
            continue;
        }
        if is_auto {
            for m in &snap.models()[p.model_range.clone()] {
                let id = snap.model_id(m);
                if detect_model_modality(id) == modality && !is_provider_model_disabled(snap, p, id) {
                    add_cand(&mut candidates, &mut seen, snap, p, id);
                }
            }
        } else {
            let clean_norm = normalize_model_id(&clean_req);
            for m in &snap.models()[p.model_range.clone()] {
                let id = snap.model_id(m);
                if (id.eq_ignore_ascii_case(&clean_req) || normalize_model_id(id) == clean_norm)
                    && !is_provider_model_disabled(snap, p, id)
                {
                    add_cand(&mut candidates, &mut seen, snap, p, id);
                    break;
                }
            }
        }
    }

    // Fallback for audio_stt: allow Gemini general multimodal models when no dedicated Whisper model exists.
    if candidates.is_empty() && is_auto && modality == "audio_stt" {
        for p in snap.providers() {
            let pname = snap.provider_name(p);
            if !p.enabled || !snap.is_provider_active(pname) || !snap.provider_has_required_credentials(p) {
                continue;
            }
            let Some(kind) = media_provider_kind(snap.arena_str(p.provider_type)) else {
                continue;
            };
            if !is_gemini_provider(kind) {
                continue;
            }
            for m in &snap.models()[p.model_range.clone()] {
                let id = snap.model_id(m);
                if detect_model_modality(id) == "chat" && !is_provider_model_disabled(snap, p, id) {
                    add_cand(&mut candidates, &mut seen, snap, p, id);
                    break;
                }
            }
        }
    }

    // Vendor-scoped fallback for concrete unlisted model IDs
    if candidates.is_empty() && !is_auto && !no_fallback {
        let lm = clean_req.to_lowercase();
        for p in snap.providers() {
            let pname = snap.provider_name(p);
            if !p.enabled || !snap.is_provider_active(pname) || !snap.provider_has_required_credentials(p) {
                continue;
            }
            if is_provider_model_disabled(snap, p, &clean_req) {
                continue;
            }
            let Some(kind) = media_provider_kind(snap.arena_str(p.provider_type)) else {
                continue;
            };
            match kind {
                MediaProviderKind::Fal | MediaProviderKind::Replicate => {
                    if clean_req.contains('/') {
                        add_cand(&mut candidates, &mut seen, snap, p, &clean_req);
                    }
                }
                MediaProviderKind::Kie => {
                    if lm.contains("suno")
                        || lm.contains("veo")
                        || lm.contains("kling")
                        || lm.contains("seedream")
                        || lm.contains("nano-banana")
                    {
                        add_cand(&mut candidates, &mut seen, snap, p, &clean_req);
                    }
                }
                MediaProviderKind::GeminiStudio | MediaProviderKind::GeminiVertex => {
                    if lm.contains("imagen")
                        || lm.contains("veo")
                        || lm.contains("lyria")
                        || lm.contains("gemini")
                    {
                        add_cand(&mut candidates, &mut seen, snap, p, &clean_req);
                    }
                }
                _ => {}
            }
        }
    }

    if candidates.is_empty() {
        return Err(MediaError::new(
            400,
            format!("no active provider supports {modality} model {:?}", requested_model),
        ));
    }
    let mut ordered = order_healthy_media_candidates(state, candidates);
    if no_fallback && ordered.len() > 1 {
        ordered.truncate(1);
    }
    Ok(ordered)
}

pub fn list_media_auto_pool(
    snap: &CatalogSnapshot,
    state: &ApiState,
    modality: &str,
) -> Vec<MediaPoolCandidate> {
    resolve_media_candidates(snap, state, modality, "auto", "", false)
        .unwrap_or_default()
        .into_iter()
        .map(|c| MediaPoolCandidate {
            provider: c.provider_name,
            model: c.model,
        })
        .collect()
}

fn record_media_outcome(state: &ApiState, snap: &CatalogSnapshot, cand: &MediaCandidate, err: Option<&MediaError>) {
    let Some(p) = snap.provider_by_name(&cand.provider_name) else {
        return;
    };
    let ptype = snap.arena_str(p.provider_type);
    let base_url = snap.arena_str(p.base_url);
    let dedicated = is_media_only_provider_type(ptype);
    match err {
        None => {
            if dedicated {
                state.router.record_success(&cand.provider_name, &cand.model);
            }
        }
        Some(e) => {
            let retry_after = e.retry_after_secs.map(std::time::Duration::from_secs);
            if dedicated {
                let mut counted = std::collections::HashSet::new();
                state.router.record_exec_failure(
                    &cand.provider_name,
                    ptype,
                    base_url,
                    &cand.model,
                    e.status,
                    &e.message,
                    retry_after,
                    &mut counted,
                );
            } else {
                state.router.record_model_failure(
                    &cand.provider_name,
                    base_url,
                    &cand.model,
                    e.status,
                    &e.message,
                    retry_after,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn record_media_metric(
    state: &ApiState,
    client: &str,
    requested_model: &str,
    provider: &str,
    model: &str,
    modality: &str,
    media_count: i64,
    task_id: &str,
    duration_ms: i64,
    status_code: i64,
    error_msg: &str,
    attempts: Vec<AttemptRecord>,
) {
    state.metrics.record(NewRequestRecord {
        timestamp_epoch: now_epoch(),
        client: client.to_string(),
        requested_model: requested_model.to_string(),
        provider: provider.to_string(),
        model: model.to_string(),
        prompt_tokens: 0,
        completion_tokens: 0,
        cached_tokens: 0,
        reasoning_tokens: 0,
        duration_ms,
        ttft_ms: 0,
        status_code,
        success: error_msg.is_empty(),
        error_msg: error_msg.to_string(),
        attempts,
        modality: modality.to_string(),
        media_count,
        task_id: task_id.to_string(),
    });
}

// ---------------------------------------------------------------------------
// Provider URL & Auth Helpers
// ---------------------------------------------------------------------------

fn resolve_openai_base_url(snap: &CatalogSnapshot, p: &ProviderEntry) -> String {
    let mut u = snap.arena_str(p.base_url).trim().to_string();
    if u.is_empty() {
        u = match snap.arena_str(p.provider_type).trim().to_lowercase().as_str() {
            "openrouter" => "https://openrouter.ai/api/v1".to_string(),
            "nvidia" => "https://integrate.api.nvidia.com/v1".to_string(),
            _ => "https://api.openai.com/v1".to_string(),
        };
    }
    u = u.trim_end_matches('/').to_string();
    for suf in [
        "/chat/completions",
        "/responses",
        "/images/generations",
        "/audio/speech",
        "/audio/transcriptions",
        "/videos",
    ] {
        if let Some(stripped) = u.strip_suffix(suf) {
            u = stripped.to_string();
        }
    }
    u.trim_end_matches('/').to_string()
}

fn resolve_fal_base_url(snap: &CatalogSnapshot, p: &ProviderEntry) -> String {
    let u = snap.arena_str(p.base_url).trim().trim_end_matches('/');
    if u.is_empty() {
        DEFAULT_FAL_QUEUE_BASE.to_string()
    } else {
        u.to_string()
    }
}

fn resolve_kie_base_url(snap: &CatalogSnapshot, p: &ProviderEntry) -> String {
    let mut u = snap.arena_str(p.base_url).trim().trim_end_matches('/').to_string();
    if u.is_empty() {
        return DEFAULT_KIE_BASE_URL.to_string();
    }
    for suf in ["/models", "/api/v1", "/v1"] {
        if let Some(s) = u.strip_suffix(suf) {
            u = s.to_string();
        }
    }
    u.trim_end_matches('/').to_string()
}

fn resolve_replicate_base_url(snap: &CatalogSnapshot, p: &ProviderEntry) -> String {
    let mut u = snap.arena_str(p.base_url).trim().trim_end_matches('/').to_string();
    if u.is_empty() {
        return DEFAULT_REPLICATE_BASE_URL.to_string();
    }
    for suf in ["/predictions", "/models"] {
        if let Some(s) = u.strip_suffix(suf) {
            u = s.to_string();
        }
    }
    u = u.trim_end_matches('/').to_string();
    if !u.ends_with("/v1") {
        u.push_str("/v1");
    }
    u
}

fn resolve_seeapi_base_url(snap: &CatalogSnapshot, p: &ProviderEntry) -> String {
    let mut u = snap.arena_str(p.base_url).trim().trim_end_matches('/').to_string();
    if u.is_empty() {
        return DEFAULT_SEEAPI_BASE_URL.to_string();
    }
    for suf in ["/chat/completions", "/responses", "/messages", "/generations", "/models"] {
        if u.to_lowercase().ends_with(suf) {
            u.truncate(u.len() - suf.len());
            u = u.trim_end_matches('/').to_string();
        }
    }
    if !u.to_lowercase().ends_with("/v1") {
        u.push_str("/v1");
    }
    u
}

fn size_to_aspect_ratio(size: &str) -> &'static str {
    let s = size.trim();
    match s {
        "1792x1024" | "1536x1024" => "16:9",
        "1024x1792" | "1024x1536" => "9:16",
        "1024x1024" | "512x512" | "256x256" => "1:1",
        _ => "",
    }
}

fn effective_aspect_ratio(aspect_ratio: &str, size: &str) -> String {
    let ar = aspect_ratio.trim();
    if !ar.is_empty() {
        return ar.to_string();
    }
    if size.contains(':') {
        return size.trim().to_string();
    }
    size_to_aspect_ratio(size).to_string()
}

fn normalize_generic_task_status(raw: &str) -> &'static str {
    match raw.trim().to_lowercase().as_str() {
        "succeeded" | "completed" | "complete" | "done" | "success" | "first_success" => {
            MEDIA_TASK_STATUS_COMPLETED
        }
        "failed" | "fail" | "error" | "cancelled" | "canceled" => MEDIA_TASK_STATUS_FAILED,
        "in_progress" | "running" | "processing" | "generating" | "started" => {
            MEDIA_TASK_STATUS_IN_PROGRESS
        }
        _ => MEDIA_TASK_STATUS_QUEUED,
    }
}

fn is_agnes_video_target(snap: &CatalogSnapshot, p: &ProviderEntry, target_model: &str) -> bool {
    snap.arena_str(p.base_url).to_lowercase().contains("agnes-ai.com")
        || target_model.trim().to_lowercase().starts_with("agnes-video")
}

fn validate_gemini_model_segment(clean_model: &str) -> Result<(), MediaError> {
    let m = clean_model.trim();
    if m.is_empty() || m.len() > 160 || m.contains("..") {
        return Err(MediaError::new(
            400,
            format!("invalid Gemini model identifier {clean_model:?}"),
        ));
    }
    if !m
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    {
        return Err(MediaError::new(
            400,
            format!("invalid Gemini model identifier {clean_model:?}"),
        ));
    }
    Ok(())
}

fn validate_gemini_operation_path(op_path: &str) -> Result<(), MediaError> {
    let p = op_path.trim().trim_start_matches('/');
    if p.is_empty()
        || p.len() > 512
        || p.contains('?')
        || p.contains('#')
        || p.contains('\\')
        || p.contains(' ')
        || p.contains('\r')
        || p.contains('\n')
    {
        return Err(MediaError::new(400, "invalid Gemini operation path"));
    }
    for seg in p.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(MediaError::new(400, "invalid Gemini operation path segment"));
        }
        if !seg
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b':' | b'@'))
        {
            return Err(MediaError::new(400, "invalid Gemini operation path character"));
        }
    }
    Ok(())
}

fn validate_fal_model_path(model_id: &str) -> Result<String, MediaError> {
    let m = model_id.trim().trim_matches('/');
    if m.is_empty() || m.len() > 161 || m.contains("..") {
        return Err(MediaError::new(400, format!("invalid fal model id {model_id:?}")));
    }
    let bytes = m.as_bytes();
    if !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'/' | b'-'))
    {
        return Err(MediaError::new(400, format!("invalid fal model id {model_id:?}")));
    }
    Ok(m.to_string())
}

fn validate_fal_callback_url(raw_url: &str, base_url: &str) -> String {
    let s = raw_url.trim();
    if s.is_empty() {
        return String::new();
    }
    let Ok(u) = reqwest::Url::parse(s) else {
        return String::new();
    };
    if u.scheme() != "http" && u.scheme() != "https" {
        return String::new();
    }
    if is_cloud_metadata_host(u.host_str().unwrap_or("")) {
        return String::new();
    }
    if let Ok(bu) = reqwest::Url::parse(base_url) {
        if same_origin(&u, &bu) {
            return u.to_string();
        }
    }
    let host = u.host_str().unwrap_or("").to_lowercase();
    if u.scheme() == "https" && (host == "queue.fal.run" || host == "fal.run" || host.ends_with(".fal.run")) {
        if validate_safe_media_url(s).is_ok() {
            return u.to_string();
        }
    }
    String::new()
}

fn parse_replicate_target(raw_model: &str) -> Result<(String, String), MediaError> {
    let m = raw_model.trim();
    if m.is_empty() || m.contains("..") {
        return Err(MediaError::new(400, format!("invalid replicate model id {raw_model:?}")));
    }
    let valid_seg = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    };
    if let Some((base, ver)) = m.split_once(':') {
        let ver_t = ver.trim();
        let base_t = base.trim();
        if !valid_seg(ver_t) {
            return Err(MediaError::new(
                400,
                format!("invalid replicate model version in {raw_model:?}"),
            ));
        }
        if !base_t.is_empty() {
            let Some((owner, name)) = base_t.split_once('/') else {
                return Err(MediaError::new(400, format!("invalid replicate model id {raw_model:?}")));
            };
            if name.contains('/') || !valid_seg(owner) || !valid_seg(name) {
                return Err(MediaError::new(400, format!("invalid replicate model id {raw_model:?}")));
            }
        }
        return Ok((base_t.to_string(), ver_t.to_string()));
    }
    let Some((owner, name)) = m.split_once('/') else {
        return Err(MediaError::new(
            400,
            format!("invalid replicate model id {raw_model:?} (expected owner/name or owner/name:version)"),
        ));
    };
    if name.contains('/') || !valid_seg(owner) || !valid_seg(name) {
        return Err(MediaError::new(400, format!("invalid replicate model id {raw_model:?}")));
    }
    Ok((m.to_string(), String::new()))
}

fn map_gemini_tts_voice(raw: &str) -> String {
    let voice = raw.trim();
    if voice.is_empty() {
        return "Kore".to_string();
    }
    match voice.to_lowercase().as_str() {
        "alloy" => "Kore",
        "ash" => "Orus",
        "ballad" => "Aoede",
        "coral" => "Leda",
        "echo" => "Puck",
        "fable" => "Charon",
        "nova" => "Zephyr",
        "onyx" => "Fenrir",
        "sage" => "Despina",
        "shimmer" => "Sulafat",
        "verse" => "Enceladus",
        "marin" => "Callirrhoe",
        "cedar" => "Alnilam",
        _ => return voice.to_string(),
    }
    .to_string()
}

fn gcs_uri_to_download_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.to_lowercase().starts_with("gs://") {
        return trimmed.to_string();
    }
    let rest = &trimmed[5..];
    let Some((bucket, obj)) = rest.split_once('/') else {
        return trimmed.to_string();
    };
    if bucket.is_empty() || obj.is_empty() {
        return trimmed.to_string();
    }
    format!(
        "https://storage.googleapis.com/storage/v1/b/{}/o/{}?alt=media",
        percent_encode_path_segment(bucket),
        percent_encode_path_segment(obj)
    )
}

fn is_trusted_google_api_host(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_lowercase();
    h == "googleapis.com" || h.ends_with(".googleapis.com")
}

async fn prepare_gemini_action(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    is_vertex: bool,
    clean_model: &str,
    action: &str,
) -> Result<(String, Vec<(String, String)>, Vec<String>), MediaError> {
    validate_gemini_model_segment(clean_model)?;
    let api_key = snap.arena_str(p.api_key).trim().to_string();
    let creds = snap.arena_str(p.credentials_json).trim().to_string();
    let base_raw = snap.arena_str(p.base_url).trim().trim_end_matches('/');
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    let mut secrets = Vec::new();
    if !api_key.is_empty() {
        secrets.push(api_key.clone());
    }

    if is_vertex {
        let project = snap.arena_str(p.project_id).trim();
        let location_raw = snap.arena_str(p.location).trim();
        let location = if location_raw.is_empty() { "global" } else { location_raw };
        let default_host = if location.eq_ignore_ascii_case("global") {
            "https://aiplatform.googleapis.com".to_string()
        } else {
            format!("https://{location}-aiplatform.googleapis.com")
        };
        let base = if base_raw.is_empty() { default_host.as_str() } else { base_raw };
        let mut target = if base.contains("/models") {
            format!("{base}/{}:{action}", percent_encode_path_segment(clean_model))
        } else if project.is_empty() {
            format!(
                "{base}/v1/publishers/google/models/{}:{action}",
                percent_encode_path_segment(clean_model)
            )
        } else {
            format!(
                "{base}/v1/projects/{}/locations/{}/publishers/google/models/{}:{action}",
                percent_encode_path_segment(project),
                percent_encode_path_segment(location),
                percent_encode_path_segment(clean_model)
            )
        };
        let use_creds = snap.provider_effective_auth_type(p) == "credentials_json" && !creds.is_empty();
        if use_creds {
            let tok = adapter::vertex_service_account_token(&creds)
                .await
                .map_err(|e| MediaError::new(502, e))?;
            secrets.push(tok.clone());
            headers.push(("Authorization".to_string(), format!("Bearer {tok}")));
            if !project.is_empty() {
                headers.push(("x-goog-user-project".to_string(), project.to_string()));
            }
        } else if !api_key.is_empty() {
            let sep = if target.contains('?') { '&' } else { '?' };
            target.push(sep);
            target.push_str("key=");
            target.push_str(&percent_encode_path_segment(&api_key));
        }
        Ok((target, headers, secrets))
    } else {
        let base = if base_raw.is_empty() {
            "https://generativelanguage.googleapis.com"
        } else {
            base_raw
        };
        let target = if base.contains("/models") {
            format!(
                "{base}/{}:{action}?key={}",
                percent_encode_path_segment(clean_model),
                percent_encode_path_segment(&api_key)
            )
        } else if base.ends_with("/v1beta") || base.ends_with("/v1") {
            format!(
                "{base}/models/{}:{action}?key={}",
                percent_encode_path_segment(clean_model),
                percent_encode_path_segment(&api_key)
            )
        } else {
            format!(
                "{base}/v1beta/models/{}:{action}?key={}",
                percent_encode_path_segment(clean_model),
                percent_encode_path_segment(&api_key)
            )
        };
        Ok((target, headers, secrets))
    }
}

fn openai_auth_headers(snap: &CatalogSnapshot, p: &ProviderEntry, content_type: Option<&str>) -> (Vec<(String, String)>, Vec<String>) {
    let mut headers = Vec::new();
    let mut secrets = Vec::new();
    let key = snap.arena_str(p.api_key).trim();
    if !key.is_empty() {
        headers.push(("Authorization".to_string(), format!("Bearer {key}")));
        secrets.push(key.to_string());
    }
    if let Some(ct) = content_type {
        headers.push(("Content-Type".to_string(), ct.to_string()));
    }
    (headers, secrets)
}

fn extract_json_error_msg(val: &Value) -> String {
    if val.is_null() {
        return String::new();
    }
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    if let Some(obj) = val.as_object() {
        for k in ["message", "detail", "error"] {
            if let Some(s) = obj.get(k).and_then(|v| v.as_str()) {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    val.to_string()
}

fn extract_urls_from_value(val: &Value) -> Vec<String> {
    if let Some(s) = val.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return vec![t.to_string()];
        }
    }
    if let Some(arr) = val.as_array() {
        let mut out = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                if !s.trim().is_empty() {
                    out.push(s.trim().to_string());
                }
            } else if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
                if !u.trim().is_empty() {
                    out.push(u.trim().to_string());
                }
            }
        }
        return out;
    }
    if let Some(obj) = val.as_object() {
        for k in ["url", "audio", "video", "image", "audio_url", "video_url"] {
            if let Some(s) = obj.get(k).and_then(|v| v.as_str()) {
                if !s.trim().is_empty() {
                    return vec![s.trim().to_string()];
                }
            }
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// Upstream Execution Dispatch (Image, Speech, Transcribe, Music, Tasks)
// ---------------------------------------------------------------------------

async fn exec_image_gen(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    kind: MediaProviderKind,
    target_model: &str,
    req: &ImageGenRequest,
) -> Result<ImageGenResponse, MediaError> {
    let prov_name = snap.provider_name(p);
    match kind {
        MediaProviderKind::OpenAI => {
            let base = resolve_openai_base_url(snap, p);
            let mut payload = Map::new();
            payload.insert("model".into(), json!(target_model.trim()));
            payload.insert("prompt".into(), json!(req.prompt));
            if req.n > 0 {
                payload.insert("n".into(), json!(req.n));
            }
            if !req.size.is_empty() {
                payload.insert("size".into(), json!(req.size));
            }
            if !req.quality.is_empty() {
                payload.insert("quality".into(), json!(req.quality));
            }
            if !req.style.is_empty() {
                payload.insert("style".into(), json!(req.style));
            }
            if !req.response_format.is_empty() {
                payload.insert("response_format".into(), json!(req.response_format));
            }
            if !req.background.is_empty() {
                payload.insert("background".into(), json!(req.background));
            }
            if !req.output_format.is_empty() {
                payload.insert("output_format".into(), json!(req.output_format));
            }
            for (k, v) in &req.extra {
                payload.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
            let (headers, secrets) = openai_auth_headers(snap, p, Some("application/json"));
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let resp = send_safe_upstream(
                Method::POST,
                &format!("{base}/images/generations"),
                headers,
                Some(body),
                Duration::from_secs(120),
            )
            .await
            .map_err(|e| e.redacted(&sec_refs))?;
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] image generation returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let raw = read_bounded_response_bytes(resp, MAX_IMAGE_RESPONSE_BYTES).await?;
            let parsed: Value = serde_json::from_slice(&raw)
                .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid image JSON response: {e}")))?;
            let created = parsed.get("created").and_then(|v| v.as_i64()).unwrap_or_else(now_epoch);
            let mut data = Vec::new();
            if let Some(arr) = parsed.get("data").and_then(|v| v.as_array()) {
                for item in arr {
                    let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let b64 = item.get("b64_json").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let revised = item
                        .get("revised_prompt")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let mime_type = if !b64.is_empty() {
                        match req.output_format.to_lowercase().as_str() {
                            "jpeg" | "jpg" => "image/jpeg".to_string(),
                            "webp" => "image/webp".to_string(),
                            _ => "image/png".to_string(),
                        }
                    } else if !url.is_empty() {
                        infer_mime_type_from_uri(&url, "image/png")
                    } else {
                        String::new()
                    };
                    data.push(ImageGenData {
                        url,
                        b64_json: b64,
                        mime_type,
                        revised_prompt: revised,
                    });
                }
            }
            Ok(ImageGenResponse {
                created,
                data,
                model: target_model.to_string(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: None,
            })
        }
        MediaProviderKind::GeminiStudio | MediaProviderKind::GeminiVertex => {
            let is_vertex = kind == MediaProviderKind::GeminiVertex;
            let clean_model = normalize_model_id(target_model);
            if clean_model.to_lowercase().contains("imagen") {
                let (url, headers, secrets) =
                    prepare_gemini_action(snap, p, is_vertex, &clean_model, "predict").await?;
                let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
                let mut params_obj = Map::new();
                params_obj.insert("sampleCount".into(), json!(if req.n > 0 { req.n } else { 1 }));
                let ar = effective_aspect_ratio(&req.aspect_ratio, &req.size);
                if !ar.is_empty() {
                    params_obj.insert("aspectRatio".into(), json!(ar));
                }
                if !req.negative_prompt.is_empty() {
                    params_obj.insert("negativePrompt".into(), json!(req.negative_prompt));
                }
                if let Some(seed) = req.seed {
                    params_obj.insert("seed".into(), json!(seed));
                }
                let payload = json!({
                    "instances": [{"prompt": req.prompt}],
                    "parameters": params_obj,
                });
                let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
                let resp = send_safe_upstream(Method::POST, &url, headers, Some(body), Duration::from_secs(120))
                    .await
                    .map_err(|e| e.redacted(&sec_refs))?;
                if !resp.status().is_success() {
                    let sc = resp.status().as_u16();
                    let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                    return Err(MediaError::new(
                        sc,
                        format!("[{prov_name}] Imagen returned HTTP {sc}: {eb}"),
                    )
                    .redacted(&sec_refs));
                }
                let raw = read_bounded_response_bytes(resp, MAX_IMAGE_RESPONSE_BYTES).await?;
                let parsed: Value = serde_json::from_slice(&raw)
                    .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid Imagen response: {e}")))?;
                let mut data = Vec::new();
                if let Some(preds) = parsed.get("predictions").and_then(|v| v.as_array()) {
                    for pr in preds {
                        let b64 = pr
                            .get("bytesBase64Encoded")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if b64.is_empty() {
                            continue;
                        }
                        let mt = pr.get("mimeType").and_then(|v| v.as_str()).unwrap_or("image/png");
                        let rp = pr.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
                        data.push(ImageGenData {
                            url: String::new(),
                            b64_json: b64.to_string(),
                            mime_type: mt.to_string(),
                            revised_prompt: rp.to_string(),
                        });
                    }
                }
                if data.is_empty() {
                    return Err(MediaError::new(502, format!("[{prov_name}] Imagen returned no images")));
                }
                Ok(ImageGenResponse {
                    created: now_epoch(),
                    data,
                    model: clean_model.clone(),
                    provider_used: prov_name.to_string(),
                    executed_model: clean_model,
                    failover_used: false,
                    task: None,
                })
            } else {
                let (url, headers, secrets) =
                    prepare_gemini_action(snap, p, is_vertex, &clean_model, "generateContent").await?;
                let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
                let mut gen_cfg = Map::new();
                gen_cfg.insert("responseModalities".into(), json!(["IMAGE", "TEXT"]));
                let ar = effective_aspect_ratio(&req.aspect_ratio, &req.size);
                if !ar.is_empty() {
                    gen_cfg.insert("imageConfig".into(), json!({"aspectRatio": ar}));
                }
                let payload = json!({
                    "contents": [{"role": "user", "parts": [{"text": req.prompt}]}],
                    "generationConfig": gen_cfg,
                });
                let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
                let resp = send_safe_upstream(Method::POST, &url, headers, Some(body), Duration::from_secs(120))
                    .await
                    .map_err(|e| e.redacted(&sec_refs))?;
                if !resp.status().is_success() {
                    let sc = resp.status().as_u16();
                    let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                    return Err(MediaError::new(
                        sc,
                        format!("[{prov_name}] Gemini image returned HTTP {sc}: {eb}"),
                    )
                    .redacted(&sec_refs));
                }
                let raw = read_bounded_response_bytes(resp, MAX_IMAGE_RESPONSE_BYTES).await?;
                let parsed: Value = serde_json::from_slice(&raw)
                    .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid Gemini response: {e}")))?;
                let mut data = Vec::new();
                let mut note = String::new();
                if let Some(cands) = parsed.get("candidates").and_then(|v| v.as_array()) {
                    for cand in cands {
                        if let Some(parts) = cand.pointer("/content/parts").and_then(|v| v.as_array()) {
                            for part in parts {
                                if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                                    if !part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                                        note.push_str(t);
                                    }
                                }
                                if let Some(inline) = part.get("inlineData") {
                                    if let Some(b64) = inline.get("data").and_then(|v| v.as_str()) {
                                        if !b64.is_empty() {
                                            let mt = inline
                                                .get("mimeType")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("image/png");
                                            data.push(ImageGenData {
                                                url: String::new(),
                                                b64_json: b64.to_string(),
                                                mime_type: mt.to_string(),
                                                revised_prompt: String::new(),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if !note.trim().is_empty() && !data.is_empty() {
                    data[0].revised_prompt = note.trim().to_string();
                }
                if data.is_empty() {
                    return Err(MediaError::new(
                        502,
                        format!("[{prov_name}] Gemini returned no image data"),
                    ));
                }
                Ok(ImageGenResponse {
                    created: now_epoch(),
                    data,
                    model: clean_model.clone(),
                    provider_used: prov_name.to_string(),
                    executed_model: clean_model,
                    failover_used: false,
                    task: None,
                })
            }
        }
        MediaProviderKind::Fal => {
            let mut input = Map::new();
            input.insert("prompt".into(), json!(req.prompt));
            let ar = effective_aspect_ratio(&req.aspect_ratio, &req.size);
            if !ar.is_empty() {
                input.insert("aspect_ratio".into(), json!(ar));
            }
            if req.n > 0 {
                input.insert("num_images".into(), json!(req.n));
            }
            if !req.negative_prompt.is_empty() {
                input.insert("negative_prompt".into(), json!(req.negative_prompt));
            }
            if !req.image_url.is_empty() {
                input.insert("image_url".into(), json!(req.image_url));
            }
            if let Some(seed) = req.seed {
                input.insert("seed".into(), json!(seed));
            }
            for (k, v) in &req.extra {
                input.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let (task, sync_raw) = fal_submit(snap, p, target_model, Value::Object(input), "image", &req.prompt).await?;
            let result_raw = match sync_raw {
                Some(b) => Some(b),
                None => {
                    let t = task.clone().unwrap();
                    let (raw_opt, final_t) = fal_poll_sync(snap, p, t, SYNC_POLL_WAIT).await;
                    if raw_opt.is_none() && !final_t.is_terminal() {
                        return Ok(ImageGenResponse {
                            created: now_epoch(),
                            data: Vec::new(),
                            model: target_model.to_string(),
                            provider_used: prov_name.to_string(),
                            executed_model: target_model.to_string(),
                            failover_used: false,
                            task: Some(final_t),
                        });
                    }
                    if final_t.status == MEDIA_TASK_STATUS_FAILED {
                        return Err(MediaError::new(502, final_t.error_msg));
                    }
                    raw_opt
                }
            };
            let parsed: Value = serde_json::from_slice(&result_raw.unwrap_or_default())
                .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid fal image response: {e}")))?;
            let mut data = Vec::new();
            if let Some(arr) = parsed.get("images").and_then(|v| v.as_array()) {
                for item in arr {
                    if let Some(u) = item.get("url").and_then(|v| v.as_str()) {
                        let mt = item
                            .get("content_type")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| infer_mime_type_from_uri(u, "image/png"));
                        data.push(ImageGenData {
                            url: u.to_string(),
                            b64_json: String::new(),
                            mime_type: mt,
                            revised_prompt: String::new(),
                        });
                    }
                }
            } else if let Some(u) = parsed.pointer("/image/url").and_then(|v| v.as_str()) {
                data.push(ImageGenData {
                    url: u.to_string(),
                    b64_json: String::new(),
                    mime_type: infer_mime_type_from_uri(u, "image/png"),
                    revised_prompt: String::new(),
                });
            }
            if data.is_empty() {
                return Err(MediaError::new(502, format!("[{prov_name}] fal.ai returned no images")));
            }
            Ok(ImageGenResponse {
                created: now_epoch(),
                data,
                model: target_model.to_string(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: None,
            })
        }
        MediaProviderKind::Kie => {
            let mut input = Map::new();
            input.insert("prompt".into(), json!(req.prompt));
            let ar = effective_aspect_ratio(&req.aspect_ratio, &req.size);
            if !ar.is_empty() {
                input.insert("aspect_ratio".into(), json!(ar));
            }
            if !req.negative_prompt.is_empty() {
                input.insert("negative_prompt".into(), json!(req.negative_prompt));
            }
            if !req.image_url.is_empty() {
                input.insert("image_urls".into(), json!([req.image_url]));
            }
            for (k, v) in &req.extra {
                input.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let payload = json!({"model": target_model.trim(), "input": input});
            let task = kie_submit_job(snap, p, "/api/v1/jobs/createTask", payload, target_model, "image", &req.prompt).await?;
            let final_task = poll_task_briefly(snap, p, kind, task, SYNC_POLL_WAIT).await;
            if final_task.status == MEDIA_TASK_STATUS_FAILED {
                return Err(MediaError::new(502, final_task.error_msg));
            }
            if !final_task.output_url.is_empty() {
                return Ok(ImageGenResponse {
                    created: now_epoch(),
                    data: vec![ImageGenData {
                        url: final_task.output_url.clone(),
                        b64_json: String::new(),
                        mime_type: infer_mime_type_from_uri(&final_task.output_url, "image/png"),
                        revised_prompt: String::new(),
                    }],
                    model: target_model.to_string(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                    task: None,
                });
            }
            Ok(ImageGenResponse {
                created: now_epoch(),
                data: Vec::new(),
                model: target_model.to_string(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: Some(final_task),
            })
        }
        MediaProviderKind::Replicate => {
            let mut input = Map::new();
            input.insert("prompt".into(), json!(req.prompt));
            let ar = effective_aspect_ratio(&req.aspect_ratio, &req.size);
            if !ar.is_empty() {
                input.insert("aspect_ratio".into(), json!(ar));
            }
            if !req.negative_prompt.is_empty() {
                input.insert("negative_prompt".into(), json!(req.negative_prompt));
            }
            if !req.image_url.is_empty() {
                input.insert("image".into(), json!(req.image_url));
            }
            if let Some(seed) = req.seed {
                input.insert("seed".into(), json!(seed));
            }
            for (k, v) in &req.extra {
                input.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let (pred, urls) = replicate_create(snap, p, target_model, Value::Object(input), 60).await?;
            let status = normalize_generic_task_status(pred.get("status").and_then(|v| v.as_str()).unwrap_or(""));
            if status == MEDIA_TASK_STATUS_FAILED {
                let em = pred.get("error").map(extract_json_error_msg).unwrap_or_default();
                return Err(MediaError::new(502, format!("[{prov_name}] replicate image failed: {em}")));
            }
            if !urls.is_empty() {
                let data = urls
                    .into_iter()
                    .map(|u| ImageGenData {
                        mime_type: infer_mime_type_from_uri(&u, "image/png"),
                        url: u,
                        b64_json: String::new(),
                        revised_prompt: String::new(),
                    })
                    .collect();
                return Ok(ImageGenResponse {
                    created: now_epoch(),
                    data,
                    model: target_model.to_string(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                    task: None,
                });
            }
            let task = replicate_prediction_to_task(prov_name, target_model, "image", &req.prompt, &pred);
            Ok(ImageGenResponse {
                created: now_epoch(),
                data: Vec::new(),
                model: target_model.to_string(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: Some(task),
            })
        }
        MediaProviderKind::SeeAPI => {
            let mut input = Map::new();
            input.insert("prompt".into(), json!(req.prompt));
            let ar = effective_aspect_ratio(&req.aspect_ratio, &req.size);
            if !ar.is_empty() {
                input.insert("aspect_ratio".into(), json!(ar));
            }
            if !req.image_url.is_empty() {
                input.insert("image_url".into(), json!(req.image_url));
            }
            let endpoint = merge_seeapi_extra(&mut input, &req.extra, "image");
            let task = seeapi_submit(snap, p, target_model, &endpoint, Value::Object(input), "image", &req.prompt).await?;
            let final_task = if task.is_terminal() {
                task
            } else {
                poll_task_briefly(snap, p, kind, task, SYNC_POLL_WAIT).await
            };
            if final_task.status == MEDIA_TASK_STATUS_FAILED {
                return Err(MediaError::new(502, final_task.error_msg));
            }
            if !final_task.output_url.is_empty() {
                return Ok(ImageGenResponse {
                    created: now_epoch(),
                    data: vec![ImageGenData {
                        url: final_task.output_url.clone(),
                        b64_json: String::new(),
                        mime_type: infer_mime_type_from_uri(&final_task.output_url, "image/png"),
                        revised_prompt: String::new(),
                    }],
                    model: target_model.to_string(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                    task: None,
                });
            }
            Ok(ImageGenResponse {
                created: now_epoch(),
                data: Vec::new(),
                model: target_model.to_string(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: Some(final_task),
            })
        }
    }
}

async fn exec_speech_gen(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    kind: MediaProviderKind,
    target_model: &str,
    req: &SpeechRequest,
) -> Result<SpeechResponse, MediaError> {
    let prov_name = snap.provider_name(p);
    match kind {
        MediaProviderKind::OpenAI => {
            let base = resolve_openai_base_url(snap, p);
            let voice = if req.voice.trim().is_empty() {
                "alloy"
            } else {
                req.voice.trim()
            };
            let format = if req.response_format.trim().is_empty() {
                "mp3".to_string()
            } else {
                req.response_format.trim().to_lowercase()
            };
            let mut payload = Map::new();
            payload.insert("model".into(), json!(target_model.trim()));
            payload.insert("input".into(), json!(req.effective_text()));
            payload.insert("voice".into(), json!(voice));
            payload.insert("response_format".into(), json!(format));
            if let Some(speed) = req.speed {
                if speed > 0.0 {
                    payload.insert("speed".into(), json!(speed));
                }
            }
            if !req.instructions.is_empty() {
                payload.insert("instructions".into(), json!(req.instructions));
            }
            for (k, v) in &req.extra {
                payload.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
            let (headers, secrets) = openai_auth_headers(snap, p, Some("application/json"));
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let resp = send_safe_upstream(
                Method::POST,
                &format!("{base}/audio/speech"),
                headers,
                Some(body),
                Duration::from_secs(120),
            )
            .await
            .map_err(|e| e.redacted(&sec_refs))?;
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] speech synthesis returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let mut ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if ct.is_empty() || ct.eq_ignore_ascii_case("application/octet-stream") {
                ct = audio_format_to_content_type(&format).to_string();
            }
            let audio_bytes = read_bounded_response_bytes(resp, MAX_AUDIO_BYTES).await?;
            Ok(SpeechResponse {
                audio_bytes,
                audio_url: String::new(),
                content_type: ct,
                format,
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: None,
            })
        }
        MediaProviderKind::GeminiStudio | MediaProviderKind::GeminiVertex => {
            let is_vertex = kind == MediaProviderKind::GeminiVertex;
            let clean_model = normalize_model_id(target_model);
            let (url, headers, secrets) =
                prepare_gemini_action(snap, p, is_vertex, &clean_model, "generateContent").await?;
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let voice = map_gemini_tts_voice(&req.voice);
            let text = if req.instructions.is_empty() {
                req.effective_text().to_string()
            } else {
                format!("{}\n\n{}", req.instructions, req.effective_text())
            };
            let payload = json!({
                "contents": [{"role": "user", "parts": [{"text": text}]}],
                "generationConfig": {
                    "responseModalities": ["AUDIO"],
                    "speechConfig": {
                        "voiceConfig": {
                            "prebuiltVoiceConfig": {
                                "voiceName": voice
                            }
                        }
                    }
                }
            });
            let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
            let resp = send_safe_upstream(Method::POST, &url, headers, Some(body), Duration::from_secs(120))
                .await
                .map_err(|e| e.redacted(&sec_refs))?;
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] Gemini TTS returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let raw = read_bounded_response_bytes(resp, MAX_AUDIO_BYTES).await?;
            let parsed: Value = serde_json::from_slice(&raw)
                .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid Gemini TTS JSON: {e}")))?;
            if let Some(cands) = parsed.get("candidates").and_then(|v| v.as_array()) {
                for cand in cands {
                    if let Some(parts) = cand.pointer("/content/parts").and_then(|v| v.as_array()) {
                        for part in parts {
                            if let Some(inline) = part.get("inlineData") {
                                if let Some(b64) = inline.get("data").and_then(|v| v.as_str()) {
                                    if b64.is_empty() {
                                        continue;
                                    }
                                    let mut audio_bytes = BASE64
                                        .decode(b64)
                                        .map_err(|e| MediaError::new(502, format!("invalid base64 audio: {e}")))?;
                                    let mt = inline.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");
                                    let lower_mt = mt.to_lowercase();
                                    let mut format = "wav".to_string();
                                    let mut out_ct = "audio/wav".to_string();
                                    if lower_mt.contains("l16") || lower_mt.contains("pcm") {
                                        if req.response_format.eq_ignore_ascii_case("pcm") {
                                            format = "pcm".to_string();
                                            out_ct = "audio/pcm".to_string();
                                        } else {
                                            audio_bytes = wrap_pcm_as_wav(&audio_bytes, parse_pcm_rate(mt), 1, 16);
                                        }
                                    } else if !mt.is_empty() {
                                        out_ct = mt.split(';').next().unwrap_or("audio/wav").trim().to_string();
                                        if lower_mt.contains("mp3") || lower_mt.contains("mpeg") {
                                            format = "mp3".to_string();
                                        } else if lower_mt.contains("ogg") {
                                            format = "ogg".to_string();
                                        }
                                    }
                                    return Ok(SpeechResponse {
                                        audio_bytes,
                                        audio_url: String::new(),
                                        content_type: out_ct,
                                        format,
                                        provider_used: prov_name.to_string(),
                                        executed_model: clean_model,
                                        failover_used: false,
                                        task: None,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            Err(MediaError::new(502, format!("[{prov_name}] Gemini TTS returned no audio data")))
        }
        MediaProviderKind::Fal => {
            let mut input = Map::new();
            input.insert("text".into(), json!(req.effective_text()));
            input.insert("prompt".into(), json!(req.effective_text()));
            if !req.voice.is_empty() {
                input.insert("voice".into(), json!(req.voice));
            }
            for (k, v) in &req.extra {
                input.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let (task, sync_raw) = fal_submit(snap, p, target_model, Value::Object(input), "audio_tts", req.effective_text()).await?;
            let result_raw = match sync_raw {
                Some(b) => Some(b),
                None => {
                    let (raw_opt, final_t) = fal_poll_sync(snap, p, task.unwrap(), SYNC_POLL_WAIT).await;
                    if raw_opt.is_none() && !final_t.is_terminal() {
                        return Ok(SpeechResponse {
                            audio_bytes: Vec::new(),
                            audio_url: String::new(),
                            content_type: "application/json".to_string(),
                            format: "mp3".to_string(),
                            provider_used: prov_name.to_string(),
                            executed_model: target_model.to_string(),
                            failover_used: false,
                            task: Some(final_t),
                        });
                    }
                    if final_t.status == MEDIA_TASK_STATUS_FAILED {
                        return Err(MediaError::new(502, final_t.error_msg));
                    }
                    raw_opt
                }
            };
            let parsed: Value = serde_json::from_slice(&result_raw.unwrap_or_default())
                .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid fal TTS response: {e}")))?;
            let u = parsed
                .pointer("/audio/url")
                .or_else(|| parsed.get("audio_url"))
                .or_else(|| parsed.get("url"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| MediaError::new(502, format!("[{prov_name}] fal.ai TTS returned no audio URL")))?;
            let (bytes, ct) = fetch_safe_media_bytes(u, MAX_AUDIO_BYTES, Vec::new()).await?;
            Ok(SpeechResponse {
                audio_bytes: bytes,
                audio_url: u.to_string(),
                content_type: sanitize_served_media_mime(&ct, "audio/mpeg").to_string(),
                format: "mp3".to_string(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: None,
            })
        }
        MediaProviderKind::Replicate => {
            let mut input = Map::new();
            input.insert("text".into(), json!(req.effective_text()));
            if !req.voice.is_empty() {
                input.insert("voice".into(), json!(req.voice));
            }
            for (k, v) in &req.extra {
                input.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let (pred, urls) = replicate_create(snap, p, target_model, Value::Object(input), 60).await?;
            if let Some(u) = urls.first() {
                let (bytes, ct) = fetch_safe_media_bytes(u, MAX_AUDIO_BYTES, Vec::new()).await?;
                return Ok(SpeechResponse {
                    audio_bytes: bytes,
                    audio_url: u.clone(),
                    content_type: sanitize_served_media_mime(&ct, "audio/mpeg").to_string(),
                    format: "mp3".to_string(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                    task: None,
                });
            }
            let task = replicate_prediction_to_task(prov_name, target_model, "audio_tts", req.effective_text(), &pred);
            if task.status == MEDIA_TASK_STATUS_FAILED {
                return Err(MediaError::new(502, task.error_msg));
            }
            Ok(SpeechResponse {
                audio_bytes: Vec::new(),
                audio_url: String::new(),
                content_type: "application/json".to_string(),
                format: "mp3".to_string(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: Some(task),
            })
        }
        MediaProviderKind::Kie | MediaProviderKind::SeeAPI => Err(MediaError::new(
            400,
            format!("[{prov_name}] provider does not support synchronous speech synthesis"),
        )),
    }
}

async fn exec_transcribe(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    kind: MediaProviderKind,
    target_model: &str,
    req: &AudioTranscribeRequest,
) -> Result<AudioTranscribeResponse, MediaError> {
    let prov_name = snap.provider_name(p);
    let mut file_data = req.file_data.clone();
    let mut mime_type = req.mime_type.clone();
    if file_data.is_empty() && !req.audio_url.trim().is_empty() {
        let (bytes, ct) = fetch_safe_media_bytes(&req.audio_url, MAX_AUDIO_BYTES, Vec::new()).await?;
        file_data = bytes;
        if mime_type.is_empty() {
            mime_type = ct;
        }
    }
    if file_data.is_empty() {
        return Err(MediaError::new(400, format!("[{prov_name}] HTTP 400: audio file is empty")));
    }

    match kind {
        MediaProviderKind::OpenAI => {
            let base = resolve_openai_base_url(snap, p);
            let mut fields = vec![("model", target_model.trim())];
            if !req.language.is_empty() {
                fields.push(("language", req.language.as_str()));
            }
            if !req.prompt.is_empty() {
                fields.push(("prompt", req.prompt.as_str()));
            }
            if !req.response_format.is_empty() {
                fields.push(("response_format", req.response_format.as_str()));
            }
            let temp_str;
            if let Some(t) = req.temperature {
                temp_str = format!("{t}");
                fields.push(("temperature", temp_str.as_str()));
            }
            let filename = if !req.file_name.trim().is_empty() {
                sanitize_mime_header_value(&req.file_name)
            } else {
                format!("audio{}", ext_for_mime_type(&mime_type, ".mp3"))
            };
            let clean_mime = if !mime_type.trim().is_empty() {
                sanitize_mime_header_value(&mime_type)
            } else {
                infer_mime_type_from_uri(&filename, "audio/mpeg")
            };
            let (ct, body) = build_multipart_body(&fields, "file", &filename, &clean_mime, &file_data);
            let (headers, secrets) = openai_auth_headers(snap, p, Some(&ct));
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let resp = send_safe_upstream(
                Method::POST,
                &format!("{base}/audio/transcriptions"),
                headers,
                Some(body),
                Duration::from_secs(120),
            )
            .await
            .map_err(|e| e.redacted(&sec_refs))?;
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] audio transcription returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
            let rf = req.response_format.trim().to_lowercase();
            if rf == "text" || rf == "srt" || rf == "vtt" {
                return Ok(AudioTranscribeResponse {
                    text: String::from_utf8_lossy(&raw).into_owned(),
                    language: String::new(),
                    duration: None,
                    raw_json: Vec::new(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                });
            }
            match serde_json::from_slice::<Value>(&raw) {
                Ok(v) => Ok(AudioTranscribeResponse {
                    text: v.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    language: v.get("language").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    duration: v.get("duration").and_then(|x| x.as_f64()),
                    raw_json: raw,
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                }),
                Err(_) => Ok(AudioTranscribeResponse {
                    text: String::from_utf8_lossy(&raw).trim().to_string(),
                    language: String::new(),
                    duration: None,
                    raw_json: Vec::new(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                }),
            }
        }
        MediaProviderKind::GeminiStudio | MediaProviderKind::GeminiVertex => {
            let is_vertex = kind == MediaProviderKind::GeminiVertex;
            let clean_model = normalize_model_id(target_model);
            let (url, headers, secrets) =
                prepare_gemini_action(snap, p, is_vertex, &clean_model, "generateContent").await?;
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let mt = if !mime_type.trim().is_empty() {
                mime_type.split(';').next().unwrap_or("audio/mp3").trim().to_string()
            } else {
                infer_mime_type_from_uri(&req.file_name, "audio/mp3")
            };
            let mut prompt = if req.language.trim().is_empty() {
                "Transcribe this audio accurately. Output only the spoken transcript.".to_string()
            } else {
                format!(
                    "Transcribe this audio accurately in language {}. Output only the spoken transcript.",
                    req.language.trim()
                )
            };
            if !req.prompt.trim().is_empty() {
                prompt = format!("{}\n\n{prompt}", req.prompt.trim());
            }
            let payload = json!({
                "contents": [{
                    "role": "user",
                    "parts": [
                        {"text": prompt},
                        {"inlineData": {"mimeType": mt, "data": BASE64.encode(&file_data)}}
                    ]
                }]
            });
            let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
            let resp = send_safe_upstream(Method::POST, &url, headers, Some(body), Duration::from_secs(120))
                .await
                .map_err(|e| e.redacted(&sec_refs))?;
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] Gemini transcribe returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
            let parsed: Value = serde_json::from_slice(&raw)
                .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid Gemini response: {e}")))?;
            let mut text = String::new();
            if let Some(cands) = parsed.get("candidates").and_then(|v| v.as_array()) {
                for cand in cands {
                    if let Some(parts) = cand.pointer("/content/parts").and_then(|v| v.as_array()) {
                        for part in parts {
                            if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                                if !part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                                    text.push_str(t);
                                }
                            }
                        }
                    }
                }
            }
            Ok(AudioTranscribeResponse {
                text: text.trim().to_string(),
                language: req.language.clone(),
                duration: None,
                raw_json: Vec::new(),
                provider_used: prov_name.to_string(),
                executed_model: clean_model,
                failover_used: false,
            })
        }
        MediaProviderKind::Fal => {
            let mt = if !mime_type.trim().is_empty() {
                mime_type.trim()
            } else {
                "audio/mpeg"
            };
            let audio_ref = if !req.audio_url.trim().is_empty() {
                req.audio_url.trim().to_string()
            } else {
                format!("data:{mt};base64,{}", BASE64.encode(&file_data))
            };
            let mut input = Map::new();
            input.insert("audio_url".into(), json!(audio_ref));
            if !req.language.is_empty() {
                input.insert("language".into(), json!(req.language));
            }
            let (task, sync_raw) = fal_submit(snap, p, target_model, Value::Object(input), "audio_stt", &req.prompt).await?;
            let result_raw = match sync_raw {
                Some(b) => b,
                None => {
                    let (raw_opt, final_t) = fal_poll_sync(snap, p, task.unwrap(), SYNC_POLL_WAIT).await;
                    if final_t.status == MEDIA_TASK_STATUS_FAILED {
                        return Err(MediaError::new(502, final_t.error_msg));
                    }
                    raw_opt.ok_or_else(|| MediaError::new(504, format!("[{prov_name}] transcription timed out")))?
                }
            };
            let parsed: Value = serde_json::from_slice(&result_raw)
                .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid fal STT response: {e}")))?;
            let text = parsed.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
            Ok(AudioTranscribeResponse {
                text,
                language: req.language.clone(),
                duration: None,
                raw_json: result_raw,
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
            })
        }
        MediaProviderKind::Replicate => {
            let mt = if !mime_type.trim().is_empty() {
                mime_type.trim()
            } else {
                "audio/mpeg"
            };
            let audio_ref = if !req.audio_url.trim().is_empty() {
                req.audio_url.trim().to_string()
            } else {
                format!("data:{mt};base64,{}", BASE64.encode(&file_data))
            };
            let mut input = Map::new();
            input.insert("audio".into(), json!(audio_ref));
            if !req.language.is_empty() {
                input.insert("language".into(), json!(req.language));
            }
            let (pred, _) = replicate_create(snap, p, target_model, Value::Object(input), 60).await?;
            let status = normalize_generic_task_status(pred.get("status").and_then(|v| v.as_str()).unwrap_or(""));
            if status == MEDIA_TASK_STATUS_FAILED {
                let em = pred.get("error").map(extract_json_error_msg).unwrap_or_default();
                return Err(MediaError::new(502, format!("[{prov_name}] replicate STT failed: {em}")));
            }
            let output = pred.get("output").unwrap_or(&Value::Null);
            let text = if let Some(s) = output.as_str() {
                s.trim().to_string()
            } else if let Some(s) = output.get("text").or_else(|| output.get("transcription")).and_then(|v| v.as_str()) {
                s.trim().to_string()
            } else {
                String::new()
            };
            Ok(AudioTranscribeResponse {
                text,
                language: req.language.clone(),
                duration: None,
                raw_json: Vec::new(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
            })
        }
        MediaProviderKind::Kie | MediaProviderKind::SeeAPI => Err(MediaError::new(
            400,
            format!("[{prov_name}] provider does not support audio transcription"),
        )),
    }
}

async fn exec_music_gen(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    kind: MediaProviderKind,
    target_model: &str,
    req: &MusicGenRequest,
) -> Result<MusicGenResponse, MediaError> {
    let prov_name = snap.provider_name(p);
    match kind {
        MediaProviderKind::OpenAI => {
            let base = resolve_openai_base_url(snap, p);
            let mut payload = Map::new();
            payload.insert("model".into(), json!(target_model.trim()));
            payload.insert("prompt".into(), json!(req.prompt));
            if !req.negative_prompt.is_empty() {
                payload.insert("negative_prompt".into(), json!(req.negative_prompt));
            }
            if !req.title.is_empty() {
                payload.insert("title".into(), json!(req.title));
            }
            if !req.style.is_empty() {
                payload.insert("style".into(), json!(req.style));
            }
            if !req.lyrics.is_empty() {
                payload.insert("lyrics".into(), json!(req.lyrics));
            }
            if req.instrumental {
                payload.insert("instrumental".into(), json!(true));
            }
            if req.duration > 0 {
                payload.insert("duration".into(), json!(req.duration));
            }
            for (k, v) in &req.extra {
                payload.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
            let (headers, secrets) = openai_auth_headers(snap, p, Some("application/json"));
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let mut ep = "/audio/generations";
            let mut resp = send_safe_upstream(
                Method::POST,
                &format!("{base}{ep}"),
                headers.clone(),
                Some(body.clone()),
                Duration::from_secs(120),
            )
            .await
            .map_err(|e| e.redacted(&sec_refs))?;
            if matches!(resp.status().as_u16(), 404 | 405) {
                ep = "/audio/music";
                resp = send_safe_upstream(
                    Method::POST,
                    &format!("{base}{ep}"),
                    headers,
                    Some(body),
                    Duration::from_secs(120),
                )
                .await
                .map_err(|e| e.redacted(&sec_refs))?;
            }
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] music generation returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_lowercase();
            let raw = read_bounded_response_bytes(resp, MAX_AUDIO_BYTES).await?;
            if ct.starts_with("audio/") {
                return Ok(MusicGenResponse {
                    audio_bytes: raw,
                    b64_json: String::new(),
                    audio_url: String::new(),
                    content_type: ct,
                    format: String::new(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                    task: None,
                });
            }
            let parsed: Value = serde_json::from_slice(&raw)
                .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid music response: {e}")))?;
            let b64 = parsed
                .get("b64_json")
                .or_else(|| parsed.pointer("/data/0/b64_json"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !b64.is_empty() {
                let decoded = BASE64
                    .decode(b64)
                    .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid base64 music audio: {e}")))?;
                let mime = parsed
                    .get("mime_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("audio/wav");
                return Ok(MusicGenResponse {
                    audio_bytes: decoded,
                    b64_json: b64.to_string(),
                    audio_url: String::new(),
                    content_type: mime.to_string(),
                    format: String::new(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                    task: None,
                });
            }
            let audio_url = parsed
                .get("audio_url")
                .or_else(|| parsed.pointer("/data/0/url"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !audio_url.is_empty() {
                return Ok(MusicGenResponse {
                    audio_bytes: Vec::new(),
                    b64_json: String::new(),
                    audio_url: audio_url.to_string(),
                    content_type: infer_mime_type_from_uri(audio_url, "audio/mpeg"),
                    format: String::new(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                    task: None,
                });
            }
            let up_id = parsed
                .get("task_id")
                .or_else(|| parsed.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !up_id.is_empty() {
                let st = parsed.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let mut task = MediaTask {
                    modality: "music".to_string(),
                    provider: prov_name.to_string(),
                    model: target_model.to_string(),
                    upstream_task_id: up_id.to_string(),
                    status_url: ep.to_string(),
                    status: normalize_generic_task_status(st).to_string(),
                    prompt_summary: req.prompt.clone(),
                    ..Default::default()
                };
                task.fill_url_aliases();
                return Ok(MusicGenResponse {
                    audio_bytes: Vec::new(),
                    b64_json: String::new(),
                    audio_url: String::new(),
                    content_type: String::new(),
                    format: String::new(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                    task: Some(task),
                });
            }
            Err(MediaError::new(
                502,
                format!("[{prov_name}] upstream returned empty music result"),
            ))
        }
        MediaProviderKind::GeminiStudio | MediaProviderKind::GeminiVertex => {
            let is_vertex = kind == MediaProviderKind::GeminiVertex;
            let clean_model = normalize_model_id(target_model);
            let nl = clean_model.to_lowercase();
            if nl.contains("lyria-3") || nl.contains("gemini") {
                let (url, headers, secrets) =
                    prepare_gemini_action(snap, p, is_vertex, &clean_model, "generateContent").await?;
                let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
                let mut parts = Vec::new();
                if !req.prompt.trim().is_empty() {
                    parts.push(req.prompt.trim().to_string());
                }
                if !req.style.trim().is_empty() {
                    parts.push(format!("Style: {}", req.style.trim()));
                }
                if req.instrumental {
                    parts.push("Instrumental only, no vocals.".to_string());
                } else if !req.lyrics.trim().is_empty() {
                    parts.push(format!("Lyrics:\n{}", req.lyrics.trim()));
                }
                if !req.negative_prompt.trim().is_empty() {
                    parts.push(format!("Avoid: {}", req.negative_prompt.trim()));
                }
                let payload = json!({
                    "contents": [{"role": "user", "parts": [{"text": parts.join("\n")}]}],
                    "generationConfig": {"responseModalities": ["AUDIO", "TEXT"]},
                });
                let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
                let resp = send_safe_upstream(Method::POST, &url, headers, Some(body), Duration::from_secs(120))
                    .await
                    .map_err(|e| e.redacted(&sec_refs))?;
                if !resp.status().is_success() {
                    let sc = resp.status().as_u16();
                    let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                    return Err(MediaError::new(
                        sc,
                        format!("[{prov_name}] Lyria music returned HTTP {sc}: {eb}"),
                    )
                    .redacted(&sec_refs));
                }
                let raw = read_bounded_response_bytes(resp, MAX_AUDIO_BYTES).await?;
                let parsed: Value = serde_json::from_slice(&raw)
                    .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid Lyria JSON: {e}")))?;
                if let Some(cands) = parsed.get("candidates").and_then(|v| v.as_array()) {
                    for cand in cands {
                        if let Some(cparts) = cand.pointer("/content/parts").and_then(|v| v.as_array()) {
                            for part in cparts {
                                if let Some(inline) = part.get("inlineData") {
                                    if let Some(b64) = inline.get("data").and_then(|v| v.as_str()) {
                                        if b64.is_empty() {
                                            continue;
                                        }
                                        let mut audio_bytes = BASE64
                                            .decode(b64)
                                            .map_err(|e| MediaError::new(502, e.to_string()))?;
                                        let mt = inline.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");
                                        let lower_mt = mt.to_lowercase();
                                        let (out_ct, format) = if lower_mt.contains("l16") || lower_mt.contains("pcm") {
                                            audio_bytes = wrap_pcm_as_wav(&audio_bytes, parse_pcm_rate(mt), 1, 16);
                                            ("audio/wav".to_string(), "wav".to_string())
                                        } else if lower_mt.contains("wav") {
                                            ("audio/wav".to_string(), "wav".to_string())
                                        } else if lower_mt.contains("ogg") {
                                            ("audio/ogg".to_string(), "ogg".to_string())
                                        } else {
                                            ("audio/mpeg".to_string(), "mp3".to_string())
                                        };
                                        return Ok(MusicGenResponse {
                                            b64_json: BASE64.encode(&audio_bytes),
                                            audio_bytes,
                                            audio_url: String::new(),
                                            content_type: out_ct,
                                            format,
                                            provider_used: prov_name.to_string(),
                                            executed_model: clean_model,
                                            failover_used: false,
                                            task: None,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                Err(MediaError::new(502, format!("[{prov_name}] Lyria returned no audio data")))
            } else {
                let (url, headers, secrets) =
                    prepare_gemini_action(snap, p, is_vertex, &clean_model, "predict").await?;
                let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
                let mut inst = Map::new();
                inst.insert("prompt".into(), json!(req.prompt));
                if !req.negative_prompt.is_empty() {
                    inst.insert("negative_prompt".into(), json!(req.negative_prompt));
                }
                if let Some(seed) = req.seed {
                    inst.insert("seed".into(), json!(seed));
                }
                let sc_count = if req.sample_count > 0 { req.sample_count } else { 1 };
                let payload = json!({
                    "instances": [inst],
                    "parameters": {"sample_count": sc_count},
                });
                let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
                let resp = send_safe_upstream(Method::POST, &url, headers, Some(body), Duration::from_secs(120))
                    .await
                    .map_err(|e| e.redacted(&sec_refs))?;
                if !resp.status().is_success() {
                    let sc = resp.status().as_u16();
                    let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                    return Err(MediaError::new(
                        sc,
                        format!("[{prov_name}] Lyria music returned HTTP {sc}: {eb}"),
                    )
                    .redacted(&sec_refs));
                }
                let raw = read_bounded_response_bytes(resp, MAX_AUDIO_BYTES).await?;
                let parsed: Value = serde_json::from_slice(&raw)
                    .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid Lyria response: {e}")))?;
                let pred = parsed
                    .pointer("/predictions/0")
                    .ok_or_else(|| MediaError::new(502, format!("[{prov_name}] Lyria returned no audio predictions")))?;
                let b64 = pred
                    .get("audioContent")
                    .or_else(|| pred.get("bytesBase64Encoded"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if b64.is_empty() {
                    return Err(MediaError::new(502, format!("[{prov_name}] Lyria returned empty audio content")));
                }
                let decoded = BASE64
                    .decode(b64)
                    .map_err(|e| MediaError::new(502, e.to_string()))?;
                let mt = pred.get("mimeType").and_then(|v| v.as_str()).unwrap_or("audio/wav");
                Ok(MusicGenResponse {
                    audio_bytes: decoded,
                    b64_json: b64.to_string(),
                    audio_url: String::new(),
                    content_type: mt.to_string(),
                    format: "wav".to_string(),
                    provider_used: prov_name.to_string(),
                    executed_model: clean_model,
                    failover_used: false,
                    task: None,
                })
            }
        }
        MediaProviderKind::Kie => {
            let mut payload = Map::new();
            let nl = target_model.trim().to_lowercase();
            let is_suno = nl.contains("suno")
                || matches!(nl.as_str(), "v3_5" | "v4" | "v4_5" | "v4_5plus" | "v5");
            let ep = if is_suno {
                payload.insert("prompt".into(), json!(req.prompt));
                payload.insert("customMode".into(), json!(!req.style.is_empty() || !req.title.is_empty() || !req.lyrics.is_empty()));
                payload.insert("instrumental".into(), json!(req.instrumental));
                payload.insert("model".into(), json!(target_model.trim()));
                if !req.style.is_empty() {
                    payload.insert("style".into(), json!(req.style));
                }
                if !req.title.is_empty() {
                    payload.insert("title".into(), json!(req.title));
                }
                "/api/v1/generate"
            } else {
                let mut input = Map::new();
                input.insert("prompt".into(), json!(req.prompt));
                if req.duration > 0 {
                    input.insert("duration".into(), json!(req.duration));
                }
                payload.insert("model".into(), json!(target_model.trim()));
                payload.insert("input".into(), Value::Object(input));
                "/api/v1/jobs/createTask"
            };
            let task = kie_submit_job(snap, p, ep, Value::Object(payload), target_model, "music", &req.prompt).await?;
            Ok(MusicGenResponse {
                audio_bytes: Vec::new(),
                b64_json: String::new(),
                audio_url: String::new(),
                content_type: String::new(),
                format: String::new(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: Some(task),
            })
        }
        MediaProviderKind::Fal => {
            let mut input = Map::new();
            input.insert("prompt".into(), json!(req.prompt));
            if req.duration > 0 {
                input.insert("seconds_total".into(), json!(req.duration));
            }
            for (k, v) in &req.extra {
                input.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let (task, sync_raw) = fal_submit(snap, p, target_model, Value::Object(input), "music", &req.prompt).await?;
            if let Some(t) = task {
                return Ok(MusicGenResponse {
                    audio_bytes: Vec::new(),
                    b64_json: String::new(),
                    audio_url: String::new(),
                    content_type: String::new(),
                    format: String::new(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                    task: Some(t),
                });
            }
            let parsed: Value = serde_json::from_slice(&sync_raw.unwrap_or_default())
                .map_err(|e| MediaError::new(502, e.to_string()))?;
            let u = parsed
                .pointer("/audio/url")
                .or_else(|| parsed.pointer("/audio_file/url"))
                .or_else(|| parsed.get("url"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| MediaError::new(502, format!("[{prov_name}] fal.ai returned no audio URL")))?;
            Ok(MusicGenResponse {
                audio_bytes: Vec::new(),
                b64_json: String::new(),
                audio_url: u.to_string(),
                content_type: infer_mime_type_from_uri(u, "audio/mpeg"),
                format: String::new(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: None,
            })
        }
        MediaProviderKind::Replicate => {
            let mut input = Map::new();
            input.insert("prompt".into(), json!(req.prompt));
            if req.duration > 0 {
                input.insert("duration".into(), json!(req.duration));
            }
            for (k, v) in &req.extra {
                input.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let (pred, urls) = replicate_create(snap, p, target_model, Value::Object(input), 60).await?;
            if let Some(u) = urls.first() {
                return Ok(MusicGenResponse {
                    audio_bytes: Vec::new(),
                    b64_json: String::new(),
                    audio_url: u.clone(),
                    content_type: infer_mime_type_from_uri(u, "audio/mpeg"),
                    format: String::new(),
                    provider_used: prov_name.to_string(),
                    executed_model: target_model.to_string(),
                    failover_used: false,
                    task: None,
                });
            }
            let task = replicate_prediction_to_task(prov_name, target_model, "music", &req.prompt, &pred);
            Ok(MusicGenResponse {
                audio_bytes: Vec::new(),
                b64_json: String::new(),
                audio_url: String::new(),
                content_type: String::new(),
                format: String::new(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: Some(task),
            })
        }
        MediaProviderKind::SeeAPI => {
            let mut input = Map::new();
            input.insert("prompt".into(), json!(req.prompt));
            if req.duration > 0 {
                input.insert("duration".into(), json!(req.duration));
            }
            let endpoint = merge_seeapi_extra(&mut input, &req.extra, "music");
            let task = seeapi_submit(snap, p, target_model, &endpoint, Value::Object(input), "music", &req.prompt).await?;
            Ok(MusicGenResponse {
                audio_bytes: Vec::new(),
                b64_json: String::new(),
                audio_url: task.output_url.clone(),
                content_type: task.mime_type.clone(),
                format: String::new(),
                provider_used: prov_name.to_string(),
                executed_model: target_model.to_string(),
                failover_used: false,
                task: Some(task),
            })
        }
    }
}

async fn exec_create_task(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    kind: MediaProviderKind,
    target_model: &str,
    req: &MediaTaskRequest,
) -> Result<MediaTask, MediaError> {
    let prov_name = snap.provider_name(p);
    let modality = if req.modality.is_empty() {
        "video"
    } else {
        req.modality.as_str()
    };
    match kind {
        MediaProviderKind::OpenAI => {
            let base = resolve_openai_base_url(snap, p);
            let mut ep = if modality == "music" { "/audio/generations" } else { "/videos" };
            let clean_model = target_model.trim();
            let is_agnes = ep == "/videos" && is_agnes_video_target(snap, p, clean_model);
            let mut payload = Map::new();
            payload.insert("model".into(), json!(clean_model));
            payload.insert("prompt".into(), json!(req.prompt));
            if is_agnes {
                if !req.image_url.is_empty() || !req.last_frame_url.is_empty() {
                    payload.insert("mode".into(), json!("keyframe"));
                    if !req.image_url.is_empty() {
                        payload.insert("first_frame".into(), json!(req.image_url));
                    }
                    if !req.last_frame_url.is_empty() {
                        payload.insert("last_frame".into(), json!(req.last_frame_url));
                    }
                } else {
                    payload.insert("mode".into(), json!("text"));
                    payload.insert(
                        "aspect_ratio".into(),
                        json!(if req.aspect_ratio.is_empty() { "16:9" } else { req.aspect_ratio.as_str() }),
                    );
                }
                if !req.size.is_empty() {
                    payload.insert("size".into(), json!(req.size));
                } else if !req.resolution.is_empty() {
                    payload.insert("size".into(), json!(req.resolution.trim().to_uppercase()));
                }
                if req.duration > 0 {
                    payload.insert("seconds".into(), json!(req.duration.to_string()));
                }
                if !req.negative_prompt.is_empty() {
                    payload.insert("negative_prompt".into(), json!(req.negative_prompt));
                }
                for (k, v) in &req.extra {
                    payload.insert(k.clone(), v.clone());
                }
            } else if modality == "music" {
                if req.duration > 0 {
                    payload.insert("duration".into(), json!(req.duration));
                }
                if !req.negative_prompt.is_empty() {
                    payload.insert("negative_prompt".into(), json!(req.negative_prompt));
                }
                for (k, v) in &req.extra {
                    payload.entry(k.clone()).or_insert_with(|| v.clone());
                }
            } else {
                if !req.size.is_empty() {
                    payload.insert("size".into(), json!(req.size));
                }
                if !req.aspect_ratio.is_empty() {
                    payload.insert("aspect_ratio".into(), json!(req.aspect_ratio));
                }
                if req.duration > 0 {
                    payload.insert("seconds".into(), json!(req.duration));
                }
                if !req.image_url.is_empty() {
                    payload.insert("input_reference".into(), json!(req.image_url));
                }
                if !req.negative_prompt.is_empty() {
                    payload.insert("negative_prompt".into(), json!(req.negative_prompt));
                }
                for (k, v) in &req.extra {
                    payload.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            let (headers, secrets) = openai_auth_headers(snap, p, Some("application/json"));
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
            let mut resp = send_safe_upstream(
                Method::POST,
                &format!("{base}{ep}"),
                headers.clone(),
                Some(body.clone()),
                Duration::from_secs(120),
            )
            .await
            .map_err(|e| e.redacted(&sec_refs))?;
            if matches!(resp.status().as_u16(), 404 | 405) && modality == "music" && ep == "/audio/generations" {
                ep = "/audio/music";
                resp = send_safe_upstream(
                    Method::POST,
                    &format!("{base}{ep}"),
                    headers.clone(),
                    Some(body),
                    Duration::from_secs(120),
                )
                .await
                .map_err(|e| e.redacted(&sec_refs))?;
            }
            if resp.status().as_u16() == 400 && is_agnes {
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                if let Ok(val_err) = serde_json::from_str::<Value>(&eb) {
                    let is_size_param = val_err
                        .pointer("/data/param")
                        .and_then(|v| v.as_str())
                        .map(|s| s.eq_ignore_ascii_case("size"))
                        .unwrap_or(false);
                    let valid_size = val_err
                        .pointer("/data/valid_sizes/0")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    if is_size_param && !req.extra.contains_key("size") {
                        if let Some(vs) = valid_size {
                            payload.insert("size".into(), json!(vs));
                            let retry_body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
                            resp = send_safe_upstream(
                                Method::POST,
                                &format!("{base}{ep}"),
                                headers,
                                Some(retry_body),
                                Duration::from_secs(120),
                            )
                            .await
                            .map_err(|e| e.redacted(&sec_refs))?;
                        } else {
                            return Err(MediaError::new(400, format!("[{prov_name}] task creation returned HTTP 400: {eb}")).redacted(&sec_refs));
                        }
                    } else {
                        return Err(MediaError::new(400, format!("[{prov_name}] task creation returned HTTP 400: {eb}")).redacted(&sec_refs));
                    }
                } else {
                    return Err(MediaError::new(400, format!("[{prov_name}] task creation returned HTTP 400: {eb}")).redacted(&sec_refs));
                }
            }
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] task creation returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
            let parsed: Value = serde_json::from_slice(&raw)
                .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid task JSON: {e}")))?;
            let up_id = parsed
                .get("id")
                .or_else(|| parsed.get("task_id"))
                .or_else(|| parsed.get("video_id"))
                .or_else(|| parsed.pointer("/data/id"))
                .or_else(|| parsed.pointer("/data/task_id"))
                .or_else(|| parsed.pointer("/data/video_id"))
                .and_then(|v| v.as_str())
                .or_else(|| parsed.get("data").and_then(|v| v.as_str()))
                .unwrap_or("")
                .trim();
            if up_id.is_empty() {
                return Err(MediaError::new(
                    502,
                    format!("[{prov_name}] upstream did not return a task id"),
                ));
            }
            let raw_status = parsed
                .get("status")
                .or_else(|| parsed.pointer("/data/status"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let progress = parsed
                .get("progress")
                .or_else(|| parsed.pointer("/data/progress"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let out_url = parsed
                .get("video_url")
                .or_else(|| parsed.get("url"))
                .or_else(|| parsed.pointer("/metadata/url"))
                .or_else(|| parsed.pointer("/data/video_url"))
                .or_else(|| parsed.pointer("/data/url"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let err_msg = parsed.get("error").map(extract_json_error_msg).unwrap_or_default();
            let default_mime = if modality == "music" { "audio/mpeg" } else { "video/mp4" };
            let mut task = MediaTask {
                modality: modality.to_string(),
                provider: prov_name.to_string(),
                model: target_model.to_string(),
                upstream_task_id: up_id.to_string(),
                status_url: if modality == "music" { ep.to_string() } else { String::new() },
                status: normalize_generic_task_status(raw_status).to_string(),
                progress,
                prompt_summary: req.prompt.clone(),
                output_url: out_url.to_string(),
                mime_type: infer_mime_type_from_uri(out_url, default_mime),
                error_msg: err_msg,
                ..Default::default()
            };
            task.fill_url_aliases();
            Ok(task)
        }
        MediaProviderKind::GeminiStudio | MediaProviderKind::GeminiVertex => {
            let is_vertex = kind == MediaProviderKind::GeminiVertex;
            let clean_model = normalize_model_id(target_model);
            let (url, headers, secrets) =
                prepare_gemini_action(snap, p, is_vertex, &clean_model, "predictLongRunning").await?;
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let mut inst = Map::new();
            inst.insert("prompt".into(), json!(req.prompt));
            if !req.image_url.trim().is_empty() {
                let (data, ct) = fetch_safe_media_bytes(&req.image_url, 15 << 20, Vec::new()).await?;
                inst.insert(
                    "image".into(),
                    json!({"bytesBase64Encoded": BASE64.encode(&data), "mimeType": ct}),
                );
            }
            let mut params_obj = Map::new();
            if !req.aspect_ratio.is_empty() {
                params_obj.insert("aspectRatio".into(), json!(req.aspect_ratio));
            }
            if req.duration > 0 {
                params_obj.insert("durationSeconds".into(), json!(req.duration));
            }
            if !req.negative_prompt.is_empty() {
                params_obj.insert("negativePrompt".into(), json!(req.negative_prompt));
            }
            if !req.resolution.is_empty() {
                params_obj.insert("resolution".into(), json!(req.resolution));
            }
            if let Some(seed) = req.seed {
                params_obj.insert("seed".into(), json!(seed));
            }
            let mut payload = Map::new();
            payload.insert("instances".into(), json!([inst]));
            if !params_obj.is_empty() {
                payload.insert("parameters".into(), Value::Object(params_obj));
            }
            let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
            let resp = send_safe_upstream(Method::POST, &url, headers, Some(body), Duration::from_secs(120))
                .await
                .map_err(|e| e.redacted(&sec_refs))?;
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] Veo task creation returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
            let parsed: Value = serde_json::from_slice(&raw)
                .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid Veo JSON: {e}")))?;
            let op_name = parsed
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| MediaError::new(502, format!("[{prov_name}] Veo did not return operation name")))?;
            let mut task = MediaTask {
                modality: modality.to_string(),
                provider: prov_name.to_string(),
                model: clean_model,
                upstream_task_id: op_name.to_string(),
                status: MEDIA_TASK_STATUS_QUEUED.to_string(),
                prompt_summary: req.prompt.clone(),
                mime_type: "video/mp4".to_string(),
                ..Default::default()
            };
            task.fill_url_aliases();
            Ok(task)
        }
        MediaProviderKind::Fal => {
            let mut input = Map::new();
            input.insert("prompt".into(), json!(req.prompt));
            if !req.aspect_ratio.is_empty() {
                input.insert("aspect_ratio".into(), json!(req.aspect_ratio));
            }
            if req.duration > 0 {
                input.insert("duration".into(), json!(req.duration));
            }
            if !req.image_url.is_empty() {
                input.insert("image_url".into(), json!(req.image_url));
            }
            if !req.negative_prompt.is_empty() {
                input.insert("negative_prompt".into(), json!(req.negative_prompt));
            }
            for (k, v) in &req.extra {
                input.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let (task, _) = fal_submit(snap, p, target_model, Value::Object(input), modality, &req.prompt).await?;
            task.ok_or_else(|| MediaError::new(502, format!("[{prov_name}] fal.ai did not return a request_id")))
        }
        MediaProviderKind::Kie => {
            let nl = target_model.trim().to_lowercase();
            let (ep, payload) = if nl.starts_with("veo") {
                let mut body = Map::new();
                body.insert("prompt".into(), json!(req.prompt));
                body.insert("model".into(), json!(target_model.trim()));
                if !req.aspect_ratio.is_empty() {
                    body.insert("aspectRatio".into(), json!(req.aspect_ratio));
                }
                if !req.image_url.is_empty() {
                    body.insert("imageUrls".into(), json!([req.image_url]));
                }
                ("/api/v1/veo/generate", Value::Object(body))
            } else {
                let mut input = Map::new();
                input.insert("prompt".into(), json!(req.prompt));
                if !req.aspect_ratio.is_empty() {
                    input.insert("aspect_ratio".into(), json!(req.aspect_ratio));
                }
                if req.duration > 0 {
                    input.insert("duration".into(), json!(req.duration.to_string()));
                }
                if !req.image_url.is_empty() {
                    input.insert("image_urls".into(), json!([req.image_url]));
                }
                for (k, v) in &req.extra {
                    input.entry(k.clone()).or_insert_with(|| v.clone());
                }
                ("/api/v1/jobs/createTask", json!({"model": target_model.trim(), "input": input}))
            };
            kie_submit_job(snap, p, ep, payload, target_model, modality, &req.prompt).await
        }
        MediaProviderKind::Replicate => {
            let mut input = Map::new();
            input.insert("prompt".into(), json!(req.prompt));
            if !req.aspect_ratio.is_empty() {
                input.insert("aspect_ratio".into(), json!(req.aspect_ratio));
            }
            if req.duration > 0 {
                input.insert("duration".into(), json!(req.duration));
            }
            if !req.image_url.is_empty() {
                input.insert("image".into(), json!(req.image_url));
            }
            if !req.negative_prompt.is_empty() {
                input.insert("negative_prompt".into(), json!(req.negative_prompt));
            }
            for (k, v) in &req.extra {
                input.entry(k.clone()).or_insert_with(|| v.clone());
            }
            let (pred, _) = replicate_create(snap, p, target_model, Value::Object(input), 0).await?;
            Ok(replicate_prediction_to_task(prov_name, target_model, modality, &req.prompt, &pred))
        }
        MediaProviderKind::SeeAPI => {
            let mut input = Map::new();
            input.insert("prompt".into(), json!(req.prompt));
            if !req.aspect_ratio.is_empty() {
                input.insert("aspect_ratio".into(), json!(req.aspect_ratio));
            }
            if req.duration > 0 {
                input.insert("duration".into(), json!(req.duration));
            }
            if !req.image_url.is_empty() {
                input.insert("image_url".into(), json!(req.image_url));
            }
            let default_ep = if modality == "music" { "music" } else if modality == "image" { "image" } else { "video" };
            let endpoint = merge_seeapi_extra(&mut input, &req.extra, default_ep);
            seeapi_submit(snap, p, target_model, &endpoint, Value::Object(input), modality, &req.prompt).await
        }
    }
}

async fn exec_get_task(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    kind: MediaProviderKind,
    task: &MediaTask,
) -> Result<MediaTask, MediaError> {
    if task.upstream_task_id.trim().is_empty() {
        return Err(MediaError::new(400, "missing upstream task id"));
    }
    let prov_name = snap.provider_name(p);
    match kind {
        MediaProviderKind::OpenAI => {
            let base = resolve_openai_base_url(snap, p);
            let (task_path, default_mime) = if task.modality.eq_ignore_ascii_case("music") {
                let sp = task.status_url.trim();
                let path = if sp == "/audio/music" || sp == "/audio/generations" {
                    sp
                } else {
                    "/audio/generations"
                };
                (path, "audio/mpeg")
            } else {
                ("/videos", "video/mp4")
            };
            let ep = format!(
                "{base}{task_path}/{}",
                percent_encode_path_segment(&task.upstream_task_id)
            );
            let (headers, secrets) = openai_auth_headers(snap, p, None);
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let mut resp = send_safe_upstream(Method::GET, &ep, headers.clone(), None, Duration::from_secs(60))
                .await
                .map_err(|e| e.redacted(&sec_refs))?;
            if matches!(resp.status().as_u16(), 404 | 405) && task.modality.eq_ignore_ascii_case("music") {
                let alt = if task_path == "/audio/music" { "/audio/generations" } else { "/audio/music" };
                let alt_ep = format!("{base}{alt}/{}", percent_encode_path_segment(&task.upstream_task_id));
                resp = send_safe_upstream(Method::GET, &alt_ep, headers.clone(), None, Duration::from_secs(60))
                    .await
                    .map_err(|e| e.redacted(&sec_refs))?;
            }
            if matches!(resp.status().as_u16(), 404 | 405)
                && task_path == "/videos"
                && is_agnes_video_target(snap, p, &task.model)
            {
                let mut agnes_ep = format!(
                    "{base}/agnesapi?video_id={}",
                    percent_encode_path_segment(&task.upstream_task_id)
                );
                if !task.model.trim().is_empty() {
                    agnes_ep.push_str(&format!(
                        "&model_name={}",
                        percent_encode_path_segment(task.model.trim())
                    ));
                }
                resp = send_safe_upstream(Method::GET, &agnes_ep, headers, None, Duration::from_secs(60))
                    .await
                    .map_err(|e| e.redacted(&sec_refs))?;
            }
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] task query returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
            let parsed: Value = serde_json::from_slice(&raw)
                .map_err(|e| MediaError::new(502, e.to_string()))?;
            let mut updated = task.clone();
            let raw_status = parsed
                .get("status")
                .or_else(|| parsed.pointer("/data/status"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            updated.status = normalize_generic_task_status(raw_status).to_string();
            let prog = parsed
                .get("progress")
                .or_else(|| parsed.pointer("/data/progress"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if prog > 0 {
                updated.progress = prog;
            } else if updated.status == MEDIA_TASK_STATUS_COMPLETED {
                updated.progress = 100;
            }
            let out_url = parsed
                .get("video_url")
                .or_else(|| parsed.get("url"))
                .or_else(|| parsed.pointer("/output/url"))
                .or_else(|| parsed.pointer("/metadata/url"))
                .or_else(|| parsed.pointer("/data/video_url"))
                .or_else(|| parsed.pointer("/data/url"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !out_url.is_empty() {
                updated.output_url = out_url.to_string();
                if updated.mime_type.is_empty() {
                    updated.mime_type = infer_mime_type_from_uri(out_url, default_mime);
                }
            }
            let err_msg = parsed.get("error").map(extract_json_error_msg).unwrap_or_default();
            if !err_msg.is_empty() {
                updated.error_msg = err_msg;
            }
            updated.fill_url_aliases();
            Ok(updated)
        }
        MediaProviderKind::GeminiStudio | MediaProviderKind::GeminiVertex => {
            let is_vertex = kind == MediaProviderKind::GeminiVertex;
            let (resp, secrets) = if is_vertex {
                let (url, headers, secs) = prepare_gemini_action(
                    snap,
                    p,
                    true,
                    &normalize_model_id(&task.model),
                    "fetchPredictOperation",
                )
                .await?;
                let sec_refs: Vec<&str> = secs.iter().map(|s| s.as_str()).collect();
                let body = serde_json::to_vec(&json!({"operationName": task.upstream_task_id}))
                    .map_err(|e| MediaError::new(400, e.to_string()))?;
                let r = send_safe_upstream(Method::POST, &url, headers, Some(body), Duration::from_secs(60))
                    .await
                    .map_err(|e| e.redacted(&sec_refs))?;
                (r, secs)
            } else {
                let op_path = task.upstream_task_id.trim().trim_start_matches('/');
                validate_gemini_operation_path(op_path)?;
                let base_raw = snap.arena_str(p.base_url).trim().trim_end_matches('/');
                let base = if base_raw.is_empty() {
                    "https://generativelanguage.googleapis.com"
                } else {
                    base_raw
                };
                let prefix = if !base.ends_with("/v1beta") && !base.ends_with("/v1") && !base.contains("/models") {
                    format!("{base}/v1beta")
                } else if let Some(idx) = base.find("/models") {
                    base[..idx].trim_end_matches('/').to_string()
                } else {
                    base.to_string()
                };
                let api_key = snap.arena_str(p.api_key).trim().to_string();
                let url = format!(
                    "{prefix}/{op_path}?key={}",
                    percent_encode_path_segment(&api_key)
                );
                let secs = if api_key.is_empty() { Vec::new() } else { vec![api_key] };
                let sec_refs: Vec<&str> = secs.iter().map(|s| s.as_str()).collect();
                let r = send_safe_upstream(Method::GET, &url, Vec::new(), None, Duration::from_secs(60))
                    .await
                    .map_err(|e| e.redacted(&sec_refs))?;
                (r, secs)
            };
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] Veo operation query returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let raw = read_bounded_response_bytes(resp, MAX_VEO_POLL_JSON_BYTES).await?;
            let op: Value = serde_json::from_slice(&raw)
                .map_err(|e| MediaError::new(502, e.to_string()))?;
            let mut updated = task.clone();
            if !op.get("done").and_then(|v| v.as_bool()).unwrap_or(false) {
                updated.status = MEDIA_TASK_STATUS_IN_PROGRESS.to_string();
                return Ok(updated);
            }
            if let Some(err_obj) = op.get("error") {
                if !err_obj.is_null() {
                    updated.status = MEDIA_TASK_STATUS_FAILED.to_string();
                    updated.error_msg = extract_json_error_msg(err_obj);
                    return Ok(updated);
                }
            }
            let resp_val = op.get("response").unwrap_or(&Value::Null);
            let video_obj = resp_val
                .pointer("/generateVideoResponse/generatedSamples/0/video")
                .or_else(|| resp_val.pointer("/videos/0"));
            if let Some(v) = video_obj {
                if let Some(u) = v.get("uri").or_else(|| v.get("gcsUri")).and_then(|x| x.as_str()) {
                    if !u.is_empty() {
                        updated.output_url = u.to_string();
                    }
                }
                if let Some(mt) = v.get("mimeType").and_then(|x| x.as_str()) {
                    if !mt.is_empty() {
                        updated.mime_type = mt.to_string();
                    }
                }
                if let Some(b64) = v.get("bytesBase64Encoded").and_then(|x| x.as_str()) {
                    if !b64.is_empty() {
                        match BASE64.decode(b64) {
                            Ok(bytes) => updated.inline_bytes = bytes,
                            Err(e) => {
                                updated.status = MEDIA_TASK_STATUS_FAILED.to_string();
                                updated.error_msg = format!("failed to decode inline video payload: {e}");
                                updated.fill_url_aliases();
                                return Ok(updated);
                            }
                        }
                    }
                }
            }
            if updated.output_url.trim().is_empty() && updated.inline_bytes.is_empty() {
                updated.status = MEDIA_TASK_STATUS_FAILED.to_string();
                updated.error_msg = "upstream completed without returning video output".to_string();
                updated.fill_url_aliases();
                return Ok(updated);
            }
            updated.status = MEDIA_TASK_STATUS_COMPLETED.to_string();
            updated.progress = 100;
            updated.fill_url_aliases();
            Ok(updated)
        }
        MediaProviderKind::Fal => {
            let (raw_opt, updated) = fal_query_status_and_maybe_result(snap, p, task).await?;
            let mut out = updated;
            if let Some(raw) = raw_opt {
                if let Ok(v) = serde_json::from_slice::<Value>(&raw) {
                    if let Some(u) = v
                        .pointer("/video/url")
                        .or_else(|| v.pointer("/audio/url"))
                        .or_else(|| v.pointer("/images/0/url"))
                        .or_else(|| v.pointer("/image/url"))
                        .or_else(|| v.get("url"))
                        .and_then(|x| x.as_str())
                    {
                        out.output_url = u.to_string();
                        out.mime_type = infer_mime_type_from_uri(u, &out.mime_type);
                    }
                }
            }
            out.fill_url_aliases();
            Ok(out)
        }
        MediaProviderKind::Kie => kie_get_task(snap, p, task).await,
        MediaProviderKind::Replicate => {
            let base = resolve_replicate_base_url(snap, p);
            let url = format!(
                "{base}/predictions/{}",
                percent_encode_path_segment(&task.upstream_task_id)
            );
            let (headers, secrets) = openai_auth_headers(snap, p, None);
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let resp = send_safe_upstream(Method::GET, &url, headers, None, Duration::from_secs(60))
                .await
                .map_err(|e| e.redacted(&sec_refs))?;
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("[{prov_name}] replicate poll returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
            let pred: Value = serde_json::from_slice(&raw)
                .map_err(|e| MediaError::new(502, e.to_string()))?;
            let mut updated = task.clone();
            let st = pred.get("status").and_then(|v| v.as_str()).unwrap_or("");
            updated.status = normalize_generic_task_status(st).to_string();
            if updated.status == MEDIA_TASK_STATUS_COMPLETED {
                updated.progress = 100;
            }
            if let Some(out_v) = pred.get("output") {
                let urls = extract_urls_from_value(out_v);
                if let Some(u) = urls.first() {
                    updated.output_url = u.clone();
                    if updated.mime_type.is_empty() {
                        updated.mime_type = infer_mime_type_from_uri(u, "video/mp4");
                    }
                }
            }
            if let Some(err_v) = pred.get("error") {
                let em = extract_json_error_msg(err_v);
                if !em.is_empty() {
                    updated.error_msg = em;
                }
            }
            updated.fill_url_aliases();
            Ok(updated)
        }
        MediaProviderKind::SeeAPI => seeapi_get_task(snap, p, task).await,
    }
}

async fn poll_task_briefly(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    kind: MediaProviderKind,
    mut task: MediaTask,
    max_wait: Duration,
) -> MediaTask {
    let deadline = Instant::now() + max_wait;
    let mut consecutive_errors = 0u32;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        match exec_get_task(snap, p, kind, &task).await {
            Ok(updated) => {
                consecutive_errors = 0;
                task = updated;
                if task.is_terminal() {
                    return task;
                }
            }
            Err(_) => {
                consecutive_errors += 1;
                if consecutive_errors > 2 {
                    return task;
                }
            }
        }
    }
    task
}

async fn fetch_task_content_bytes(
    snap: &CatalogSnapshot,
    task: &MediaTask,
) -> Result<(Vec<u8>, String), MediaError> {
    let Some(p) = snap.provider_by_name(&task.provider) else {
        if !task.output_url.is_empty() {
            return fetch_safe_media_bytes(&task.output_url, MAX_MEDIA_DOWNLOAD_BYTES, Vec::new()).await;
        }
        return Err(MediaError::new(
            404,
            format!("provider {:?} no longer configured", task.provider),
        ));
    };
    let Some(kind) = media_provider_kind(snap.arena_str(p.provider_type)) else {
        if !task.output_url.is_empty() {
            return fetch_safe_media_bytes(&task.output_url, MAX_MEDIA_DOWNLOAD_BYTES, Vec::new()).await;
        }
        return Err(MediaError::new(400, "provider does not support media content fetch"));
    };
    match kind {
        MediaProviderKind::OpenAI if task.output_url.trim().is_empty() => {
            let base = resolve_openai_base_url(snap, p);
            let (task_path, default_mime) = if task.modality.eq_ignore_ascii_case("music") {
                ("/audio/generations", "audio/mpeg")
            } else {
                ("/videos", "video/mp4")
            };
            let ep = format!(
                "{base}{task_path}/{}/content",
                percent_encode_path_segment(&task.upstream_task_id)
            );
            let (headers, secrets) = openai_auth_headers(snap, p, None);
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            let resp = send_safe_upstream(Method::GET, &ep, headers, None, Duration::from_secs(120))
                .await
                .map_err(|e| e.redacted(&sec_refs))?;
            if !resp.status().is_success() {
                let sc = resp.status().as_u16();
                let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
                return Err(MediaError::new(
                    sc,
                    format!("media content returned HTTP {sc}: {eb}"),
                )
                .redacted(&sec_refs));
            }
            let ct = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or(default_mime)
                .split(';')
                .next()
                .unwrap_or(default_mime)
                .trim()
                .to_string();
            let bytes = read_bounded_response_bytes(resp, MAX_MEDIA_DOWNLOAD_BYTES).await?;
            Ok((bytes, ct))
        }
        MediaProviderKind::GeminiStudio | MediaProviderKind::GeminiVertex => {
            if task.output_url.trim().is_empty() {
                return Err(MediaError::new(404, "no video output URL available"));
            }
            let dl_url = gcs_uri_to_download_url(&task.output_url);
            let mut headers = Vec::new();
            let mut secrets = Vec::new();
            let api_key = snap.arena_str(p.api_key).trim().to_string();
            if !api_key.is_empty() {
                secrets.push(api_key.clone());
            }
            if let Ok(parsed) = reqwest::Url::parse(&dl_url) {
                if parsed.scheme() == "https" {
                    let host = parsed.host_str().unwrap_or("");
                    if kind == MediaProviderKind::GeminiVertex && is_trusted_google_api_host(host) {
                        let creds = snap.arena_str(p.credentials_json).trim();
                        if snap.provider_effective_auth_type(p) == "credentials_json" && !creds.is_empty() {
                            let tok = adapter::vertex_service_account_token(creds)
                                .await
                                .map_err(|e| MediaError::new(502, e))?;
                            secrets.push(tok.clone());
                            headers.push(("Authorization".to_string(), format!("Bearer {tok}")));
                        } else if !api_key.is_empty() {
                            headers.push(("x-goog-api-key".to_string(), api_key));
                        }
                    } else if host.eq_ignore_ascii_case("generativelanguage.googleapis.com")
                        && !api_key.is_empty()
                    {
                        headers.push(("x-goog-api-key".to_string(), api_key));
                    }
                }
            }
            let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
            fetch_safe_media_bytes(&dl_url, MAX_MEDIA_DOWNLOAD_BYTES, headers)
                .await
                .map_err(|e| e.redacted(&sec_refs))
        }
        _ => {
            if task.output_url.trim().is_empty() {
                return Err(MediaError::new(404, "no media output URL available"));
            }
            fetch_safe_media_bytes(&task.output_url, MAX_MEDIA_DOWNLOAD_BYTES, Vec::new()).await
        }
    }
}

// ---------------------------------------------------------------------------
// Provider-specific queue helpers (fal.ai, kie.ai, Replicate, SeeAPI)
// ---------------------------------------------------------------------------

async fn fal_submit(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    target_model: &str,
    payload: Value,
    modality: &str,
    prompt: &str,
) -> Result<(Option<MediaTask>, Option<Vec<u8>>), MediaError> {
    let prov_name = snap.provider_name(p);
    let clean_model = validate_fal_model_path(target_model)?;
    let base = resolve_fal_base_url(snap, p);
    let key = snap.arena_str(p.api_key).trim().to_string();
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    let secrets = if key.is_empty() {
        Vec::new()
    } else {
        headers.push(("Authorization".to_string(), format!("Key {key}")));
        vec![key]
    };
    let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
    let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
    let resp = send_safe_upstream(
        Method::POST,
        &format!("{base}/{clean_model}"),
        headers,
        Some(body),
        Duration::from_secs(120),
    )
    .await
    .map_err(|e| e.redacted(&sec_refs))?;
    if !resp.status().is_success() {
        let sc = resp.status().as_u16();
        let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
        return Err(MediaError::new(
            sc,
            format!("[{prov_name}] fal.ai returned HTTP {sc}: {eb}"),
        )
        .redacted(&sec_refs));
    }
    let raw = read_bounded_response_bytes(resp, MAX_IMAGE_RESPONSE_BYTES).await?;
    if let Ok(v) = serde_json::from_slice::<Value>(&raw) {
        if let Some(req_id) = v.get("request_id").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
            let status_url = v
                .get("status_url")
                .and_then(|x| x.as_str())
                .map(|s| validate_fal_callback_url(s, &base))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{base}/{clean_model}/requests/{}/status", percent_encode_path_segment(req_id)));
            let response_url = v
                .get("response_url")
                .and_then(|x| x.as_str())
                .map(|s| validate_fal_callback_url(s, &base))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{base}/{clean_model}/requests/{}", percent_encode_path_segment(req_id)));
            let st = v.get("status").and_then(|x| x.as_str()).unwrap_or("");
            let mut task = MediaTask {
                modality: modality.to_string(),
                provider: prov_name.to_string(),
                model: clean_model,
                upstream_task_id: req_id.to_string(),
                status_url,
                response_url,
                status: normalize_generic_task_status(st).to_string(),
                prompt_summary: prompt.to_string(),
                ..Default::default()
            };
            task.fill_url_aliases();
            return Ok((Some(task), None));
        }
    }
    Ok((None, Some(raw)))
}

async fn fal_query_status_and_maybe_result(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    task: &MediaTask,
) -> Result<(Option<Vec<u8>>, MediaTask), MediaError> {
    let prov_name = snap.provider_name(p);
    let base = resolve_fal_base_url(snap, p);
    let status_url = if !task.status_url.is_empty() {
        validate_fal_callback_url(&task.status_url, &base)
    } else {
        format!(
            "{base}/{}/requests/{}/status",
            validate_fal_model_path(&task.model)?,
            percent_encode_path_segment(&task.upstream_task_id)
        )
    };
    if status_url.is_empty() {
        return Err(MediaError::new(400, "invalid fal.ai status_url"));
    }
    let key = snap.arena_str(p.api_key).trim().to_string();
    let mut headers = Vec::new();
    let secrets = if key.is_empty() {
        Vec::new()
    } else {
        headers.push(("Authorization".to_string(), format!("Key {key}")));
        vec![key]
    };
    let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
    let resp = send_safe_upstream(Method::GET, &status_url, headers.clone(), None, Duration::from_secs(60))
        .await
        .map_err(|e| e.redacted(&sec_refs))?;
    if !resp.status().is_success() {
        let sc = resp.status().as_u16();
        let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
        return Err(MediaError::new(sc, format!("[{prov_name}] fal.ai status HTTP {sc}: {eb}")).redacted(&sec_refs));
    }
    let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
    let v: Value = serde_json::from_slice(&raw).map_err(|e| MediaError::new(502, e.to_string()))?;
    let mut updated = task.clone();
    let st = normalize_generic_task_status(v.get("status").and_then(|x| x.as_str()).unwrap_or(""));
    updated.status = st.to_string();
    if st == MEDIA_TASK_STATUS_FAILED {
        updated.error_msg = v.get("error").map(extract_json_error_msg).unwrap_or_default();
        return Ok((None, updated));
    }
    if st != MEDIA_TASK_STATUS_COMPLETED {
        return Ok((None, updated));
    }
    let response_url = if !task.response_url.is_empty() {
        validate_fal_callback_url(&task.response_url, &base)
    } else {
        format!(
            "{base}/{}/requests/{}",
            validate_fal_model_path(&task.model)?,
            percent_encode_path_segment(&task.upstream_task_id)
        )
    };
    if response_url.is_empty() {
        return Err(MediaError::new(400, "invalid fal.ai response_url"));
    }
    let res_resp = send_safe_upstream(Method::GET, &response_url, headers, None, Duration::from_secs(60))
        .await
        .map_err(|e| e.redacted(&sec_refs))?;
    if !res_resp.status().is_success() {
        let sc = res_resp.status().as_u16();
        let eb = read_bounded_text(res_resp, MAX_UPSTREAM_ERROR_BYTES).await;
        return Err(MediaError::new(sc, format!("[{prov_name}] fal.ai result HTTP {sc}: {eb}")).redacted(&sec_refs));
    }
    let res_raw = read_bounded_response_bytes(res_resp, MAX_IMAGE_RESPONSE_BYTES).await?;
    updated.progress = 100;
    Ok((Some(res_raw), updated))
}

async fn fal_poll_sync(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    mut task: MediaTask,
    max_wait: Duration,
) -> (Option<Vec<u8>>, MediaTask) {
    let deadline = Instant::now() + max_wait;
    let mut consecutive_errors = 0u32;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        match fal_query_status_and_maybe_result(snap, p, &task).await {
            Ok((raw_opt, updated)) => {
                consecutive_errors = 0;
                task = updated;
                if raw_opt.is_some() || task.is_terminal() {
                    return (raw_opt, task);
                }
            }
            Err(_) => {
                consecutive_errors += 1;
                if consecutive_errors > 2 {
                    return (None, task);
                }
            }
        }
    }
    (None, task)
}

async fn kie_submit_job(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    endpoint: &str,
    payload: Value,
    target_model: &str,
    modality: &str,
    prompt: &str,
) -> Result<MediaTask, MediaError> {
    let prov_name = snap.provider_name(p);
    let base = resolve_kie_base_url(snap, p);
    let (headers, secrets) = openai_auth_headers(snap, p, Some("application/json"));
    let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
    let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
    let resp = send_safe_upstream(
        Method::POST,
        &format!("{base}{endpoint}"),
        headers,
        Some(body),
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| e.redacted(&sec_refs))?;
    if !resp.status().is_success() {
        let sc = resp.status().as_u16();
        let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
        return Err(MediaError::new(sc, format!("[{prov_name}] kie.ai returned HTTP {sc}: {eb}")).redacted(&sec_refs));
    }
    let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
    let env: Value = serde_json::from_slice(&raw)
        .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid kie.ai JSON response: {e}")))?;
    let code = env.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
    if code != 0 && code != 200 {
        let msg = env.get("msg").and_then(|v| v.as_str()).unwrap_or("");
        return Err(MediaError::new(502, format!("[{prov_name}] kie.ai error ({code}): {msg}")));
    }
    let task_id = env
        .pointer("/data/taskId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MediaError::new(502, format!("[{prov_name}] kie.ai did not return taskId")))?;
    let status_path = match endpoint {
        "/api/v1/generate" => "/api/v1/generate/record-info",
        "/api/v1/veo/generate" => "/api/v1/veo/record-info",
        _ => "/api/v1/jobs/recordInfo",
    };
    let mut task = MediaTask {
        modality: modality.to_string(),
        provider: prov_name.to_string(),
        model: target_model.to_string(),
        upstream_task_id: task_id.to_string(),
        status_url: status_path.to_string(),
        status: MEDIA_TASK_STATUS_QUEUED.to_string(),
        prompt_summary: prompt.to_string(),
        expires_at: now_epoch() + KIE_RETENTION_SECS,
        ..Default::default()
    };
    task.fill_url_aliases();
    Ok(task)
}

async fn kie_get_task(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    task: &MediaTask,
) -> Result<MediaTask, MediaError> {
    let prov_name = snap.provider_name(p);
    let base = resolve_kie_base_url(snap, p);
    let status_path = match task.status_url.trim() {
        "/api/v1/generate/record-info" => "/api/v1/generate/record-info",
        "/api/v1/veo/record-info" => "/api/v1/veo/record-info",
        _ => "/api/v1/jobs/recordInfo",
    };
    let url = format!(
        "{base}{status_path}?taskId={}",
        percent_encode_path_segment(&task.upstream_task_id)
    );
    let (headers, secrets) = openai_auth_headers(snap, p, None);
    let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
    let resp = send_safe_upstream(Method::GET, &url, headers, None, Duration::from_secs(60))
        .await
        .map_err(|e| e.redacted(&sec_refs))?;
    if !resp.status().is_success() {
        let sc = resp.status().as_u16();
        let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
        return Err(MediaError::new(sc, format!("[{prov_name}] kie.ai query HTTP {sc}: {eb}")).redacted(&sec_refs));
    }
    let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
    let env: Value = serde_json::from_slice(&raw).map_err(|e| MediaError::new(502, e.to_string()))?;
    let data = env.get("data").unwrap_or(&Value::Null);
    let mut updated = task.clone();
    let state_str = data
        .get("state")
        .or_else(|| data.get("status"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let norm = match state_str.trim().to_lowercase().as_str() {
        "success" | "first_success" | "completed" => MEDIA_TASK_STATUS_COMPLETED,
        "fail" | "failed" | "create_task_failed" | "generate_audio_failed" | "callback_exception" | "sensitive_word_error" => {
            MEDIA_TASK_STATUS_FAILED
        }
        "generating" | "processing" | "running" | "text_success" => MEDIA_TASK_STATUS_IN_PROGRESS,
        _ => MEDIA_TASK_STATUS_QUEUED,
    };
    updated.status = norm.to_string();
    if norm == MEDIA_TASK_STATUS_COMPLETED {
        updated.progress = 100;
    }
    if norm == MEDIA_TASK_STATUS_FAILED {
        updated.error_msg = data
            .get("failMsg")
            .or_else(|| data.get("errorMessage"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
    }
    // Extract result URL from resultJson (stringified JSON), response.sunoData, or resultUrls
    if let Some(rj) = data.get("resultJson").and_then(|v| v.as_str()) {
        if let Ok(parsed_rj) = serde_json::from_str::<Value>(rj) {
            if let Some(u) = parsed_rj
                .pointer("/resultUrls/0")
                .or_else(|| parsed_rj.get("audio_url"))
                .or_else(|| parsed_rj.get("video_url"))
                .and_then(|x| x.as_str())
            {
                updated.output_url = u.to_string();
            }
        }
    }
    if updated.output_url.is_empty() {
        if let Some(u) = data
            .pointer("/response/sunoData/0/audioUrl")
            .or_else(|| data.pointer("/response/resultUrls/0"))
            .or_else(|| data.pointer("/resultUrls/0"))
            .and_then(|x| x.as_str())
        {
            updated.output_url = u.to_string();
        }
    }
    if !updated.output_url.is_empty() && updated.mime_type.is_empty() {
        let fb = if updated.modality == "music" { "audio/mpeg" } else if updated.modality == "image" { "image/png" } else { "video/mp4" };
        updated.mime_type = infer_mime_type_from_uri(&updated.output_url, fb);
    }
    updated.fill_url_aliases();
    Ok(updated)
}

async fn replicate_create(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    target_model: &str,
    input: Value,
    wait_secs: u64,
) -> Result<(Value, Vec<String>), MediaError> {
    let prov_name = snap.provider_name(p);
    let (owner_model, version) = parse_replicate_target(target_model)?;
    let base = resolve_replicate_base_url(snap, p);
    let (endpoint, payload) = if !version.is_empty() {
        (format!("{base}/predictions"), json!({"version": version, "input": input}))
    } else {
        let (owner, name) = owner_model.split_once('/').unwrap();
        (
            format!(
                "{base}/models/{}/{}/predictions",
                percent_encode_path_segment(owner),
                percent_encode_path_segment(name)
            ),
            json!({"input": input}),
        )
    };
    let (mut headers, secrets) = openai_auth_headers(snap, p, Some("application/json"));
    if wait_secs > 0 {
        headers.push(("Prefer".to_string(), format!("wait={wait_secs}")));
    }
    let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
    let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
    let resp = send_safe_upstream(Method::POST, &endpoint, headers, Some(body), Duration::from_secs(120))
        .await
        .map_err(|e| e.redacted(&sec_refs))?;
    if !resp.status().is_success() {
        let sc = resp.status().as_u16();
        let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
        return Err(MediaError::new(sc, format!("[{prov_name}] replicate returned HTTP {sc}: {eb}")).redacted(&sec_refs));
    }
    let raw = read_bounded_response_bytes(resp, MAX_IMAGE_RESPONSE_BYTES).await?;
    let pred: Value = serde_json::from_slice(&raw)
        .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid replicate JSON: {e}")))?;
    let urls = pred.get("output").map(extract_urls_from_value).unwrap_or_default();
    Ok((pred, urls))
}

fn replicate_prediction_to_task(
    provider: &str,
    model: &str,
    modality: &str,
    prompt: &str,
    pred: &Value,
) -> MediaTask {
    let up_id = pred.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let st = normalize_generic_task_status(pred.get("status").and_then(|v| v.as_str()).unwrap_or(""));
    let urls = pred.get("output").map(extract_urls_from_value).unwrap_or_default();
    let out_url = urls.into_iter().next().unwrap_or_default();
    let err_msg = pred.get("error").map(extract_json_error_msg).unwrap_or_default();
    let fb = match modality {
        "music" | "audio_tts" => "audio/mpeg",
        "image" => "image/png",
        _ => "video/mp4",
    };
    let mut task = MediaTask {
        modality: modality.to_string(),
        provider: provider.to_string(),
        model: model.to_string(),
        upstream_task_id: up_id,
        status: st.to_string(),
        progress: if st == MEDIA_TASK_STATUS_COMPLETED { 100 } else { 0 },
        prompt_summary: prompt.to_string(),
        output_url: out_url.clone(),
        mime_type: infer_mime_type_from_uri(&out_url, fb),
        error_msg: err_msg,
        expires_at: now_epoch() + REPLICATE_URL_TTL_SECS,
        ..Default::default()
    };
    task.fill_url_aliases();
    task
}

fn merge_seeapi_extra(input: &mut Map<String, Value>, extra: &HashMap<String, Value>, default_ep: &str) -> String {
    let mut endpoint = default_ep.to_string();
    for (k, v) in extra {
        if k == "endpoint" {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                endpoint = s.to_string();
            }
            continue;
        }
        input.entry(k.clone()).or_insert_with(|| v.clone());
    }
    endpoint
}

async fn seeapi_submit(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    target_model: &str,
    endpoint: &str,
    input: Value,
    modality: &str,
    prompt: &str,
) -> Result<MediaTask, MediaError> {
    let prov_name = snap.provider_name(p);
    let base = resolve_seeapi_base_url(snap, p);
    let payload = json!({
        "model": target_model.trim(),
        "endpoint": endpoint,
        "input": input,
    });
    let (mut headers, secrets) = openai_auth_headers(snap, p, Some("application/json"));
    headers.push(("Idempotency-Key".to_string(), new_idempotency_key()));
    let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
    let body = serde_json::to_vec(&payload).map_err(|e| MediaError::new(400, e.to_string()))?;
    let resp = send_safe_upstream(
        Method::POST,
        &format!("{base}/generations"),
        headers,
        Some(body),
        Duration::from_secs(60),
    )
    .await
    .map_err(|e| e.redacted(&sec_refs))?;
    if !resp.status().is_success() {
        let sc = resp.status().as_u16();
        let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
        return Err(MediaError::new(sc, format!("[{prov_name}] SeeAPI returned HTTP {sc}: {eb}")).redacted(&sec_refs));
    }
    let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
    let parsed: Value = serde_json::from_slice(&raw)
        .map_err(|e| MediaError::new(502, format!("[{prov_name}] invalid SeeAPI JSON: {e}")))?;
    let gen = parsed.get("generation").unwrap_or(&parsed);
    let mut task = seeapi_gen_to_task(prov_name, target_model, modality, prompt, gen);
    if task.upstream_task_id.is_empty() && task.output_url.is_empty() {
        return Err(MediaError::new(502, format!("[{prov_name}] SeeAPI did not return generation id")));
    }
    task.fill_url_aliases();
    Ok(task)
}

async fn seeapi_get_task(
    snap: &CatalogSnapshot,
    p: &ProviderEntry,
    task: &MediaTask,
) -> Result<MediaTask, MediaError> {
    let prov_name = snap.provider_name(p);
    let base = resolve_seeapi_base_url(snap, p);
    let url = format!(
        "{base}/generations/{}",
        percent_encode_path_segment(&task.upstream_task_id)
    );
    let (headers, secrets) = openai_auth_headers(snap, p, None);
    let sec_refs: Vec<&str> = secrets.iter().map(|s| s.as_str()).collect();
    let resp = send_safe_upstream(Method::GET, &url, headers, None, Duration::from_secs(60))
        .await
        .map_err(|e| e.redacted(&sec_refs))?;
    if !resp.status().is_success() {
        let sc = resp.status().as_u16();
        let eb = read_bounded_text(resp, MAX_UPSTREAM_ERROR_BYTES).await;
        return Err(MediaError::new(sc, format!("[{prov_name}] SeeAPI query HTTP {sc}: {eb}")).redacted(&sec_refs));
    }
    let raw = read_bounded_response_bytes(resp, MAX_UPSTREAM_RESPONSE_BYTES).await?;
    let parsed: Value = serde_json::from_slice(&raw).map_err(|e| MediaError::new(502, e.to_string()))?;
    let gen = parsed.get("generation").unwrap_or(&parsed);
    let mut updated = task.clone();
    let fresh = seeapi_gen_to_task(prov_name, &task.model, &task.modality, &task.prompt_summary, gen);
    updated.status = fresh.status;
    if fresh.progress > 0 {
        updated.progress = fresh.progress;
    }
    if !fresh.output_url.is_empty() {
        updated.output_url = fresh.output_url;
    }
    if !fresh.mime_type.is_empty() {
        updated.mime_type = fresh.mime_type;
    }
    if !fresh.error_msg.is_empty() {
        updated.error_msg = fresh.error_msg;
    }
    updated.fill_url_aliases();
    Ok(updated)
}

fn seeapi_gen_to_task(
    provider: &str,
    model: &str,
    modality: &str,
    prompt: &str,
    gen: &Value,
) -> MediaTask {
    let up_id = gen.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let st = normalize_generic_task_status(gen.get("status").and_then(|v| v.as_str()).unwrap_or(""));
    let progress = gen
        .get("progress")
        .and_then(|v| v.as_i64())
        .unwrap_or(if st == MEDIA_TASK_STATUS_COMPLETED { 100 } else { 0 });
    let out_url = gen
        .pointer("/result/assets/0/url")
        .or_else(|| gen.pointer("/result/url"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mime = gen
        .pointer("/result/assets/0/mime_type")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            let fb = match modality {
                "music" | "audio_tts" => "audio/mpeg",
                "image" => "image/png",
                _ => "video/mp4",
            };
            infer_mime_type_from_uri(&out_url, fb)
        });
    let err_msg = gen.get("error").map(extract_json_error_msg).unwrap_or_default();
    let mut task = MediaTask {
        modality: modality.to_string(),
        provider: provider.to_string(),
        model: model.to_string(),
        upstream_task_id: up_id,
        status: st.to_string(),
        progress,
        prompt_summary: prompt.to_string(),
        output_url: out_url,
        mime_type: mime,
        error_msg: err_msg,
        ..Default::default()
    };
    task.fill_url_aliases();
    task
}

// ---------------------------------------------------------------------------
// Task refresh & HTTP Range file serving helpers
// ---------------------------------------------------------------------------

async fn get_or_refresh_media_task(state: &ApiState, task_id: &str) -> Result<MediaTask, MediaError> {
    let Some(mut task) = get_media_task(&state.pool, task_id).map_err(|e| MediaError::new(500, e))? else {
        return Err(MediaError::new(404, "Media task not found"));
    };
    if !task.is_terminal() && !task.upstream_task_id.trim().is_empty() {
        let snap = state.snapshot();
        if let Some(p) = snap.provider_by_name(&task.provider) {
            if let Some(kind) = media_provider_kind(snap.arena_str(p.provider_type)) {
                let mut updated = exec_get_task(&snap, p, kind, &task).await?;
                cache_inline_bytes_if_present(state, &mut updated);
                let _ = save_media_task(&state.pool, &mut updated);
                task = updated;
            }
        }
    }
    Ok(task)
}

fn parse_single_byte_range(range_header: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let spec = range_header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if end_s.is_empty() {
        total_len - 1
    } else {
        end_s.parse::<u64>().ok()?.min(total_len - 1)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

fn serve_file_with_range(
    mut file: File,
    meta: &FileMeta,
    method: &Method,
    req_headers: &HeaderMap,
) -> Response {
    let safe_ct = sanitize_served_media_mime(&meta.mime_type, "");
    let total = meta.size;

    if let Some(range_val) = header_str(req_headers, "range") {
        if let Some((start, end)) = parse_single_byte_range(range_val, total) {
            let len = end - start + 1;
            let mut body_bytes = Vec::new();
            if *method != Method::HEAD {
                let cap = len.min(MAX_STORED_MEDIA_BYTES as u64) as usize;
                body_bytes.resize(cap, 0);
                if file.seek(SeekFrom::Start(start)).is_err()
                    || file.read_exact(&mut body_bytes).is_err()
                {
                    return openai_error(500, "server_error", "media_read_failed", "Failed to read media file");
                }
            }
            let mut resp = Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, safe_ct)
                .header(header::CONTENT_LENGTH, len.to_string())
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                .body(Body::from(body_bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            apply_media_security_headers(resp.headers_mut(), safe_ct);
            return resp;
        }
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{total}"))
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response());
    }

    let mut body_bytes = Vec::new();
    if *method != Method::HEAD {
        if total as usize > MAX_STORED_MEDIA_BYTES {
            return openai_error(413, "invalid_request_error", "file_too_large", "Media file exceeds limit");
        }
        if file.read_to_end(&mut body_bytes).is_err() {
            return openai_error(500, "server_error", "media_read_failed", "Failed to read media file");
        }
    }
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, safe_ct)
        .header(header::CONTENT_LENGTH, total.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .body(Body::from(body_bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    apply_media_security_headers(resp.headers_mut(), safe_ct);
    resp
}

// ---------------------------------------------------------------------------
// Public Axum HTTP Handlers
// ---------------------------------------------------------------------------

/// `POST /v1/images/generations` & `POST /api/playground/images`
pub async fn image_generations(State(state): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return openai_error(405, "invalid_request_error", "method_not_allowed", "Method Not Allowed");
    }
    let path = req.uri().path().to_string();
    let is_playground = is_media_admin_alias(&path);
    if !is_playground && !check_public_auth(&state, &req) {
        return unauthorized_response();
    }
    if state.paused.load(Ordering::SeqCst) {
        return openai_error(503, "server_error", "gateway_paused", "Gateway is paused");
    }
    let headers = req.headers().clone();
    let raw = match read_request_bytes(req, MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => return openai_error(400, "invalid_request_error", "invalid_body", &e.message),
    };
    let mut payload: ImageGenRequest = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => return openai_error(400, "invalid_request_error", "invalid_json", &format!("Invalid JSON: {e}")),
    };
    if payload.prompt.trim().is_empty() {
        return openai_error(400, "invalid_request_error", "missing_prompt", "prompt is required");
    }
    let (hdr_prov, hdr_no_fb) = target_provider_from_headers(&headers);
    if payload.target_provider.is_empty() {
        payload.target_provider = hdr_prov;
    }
    if !payload.no_fallback {
        payload.no_fallback = hdr_no_fb;
    }
    payload.client = detect_media_client(&path, &headers);

    let snap = state.snapshot();
    let cands = match resolve_media_candidates(
        &snap,
        &state,
        "image",
        &payload.model,
        &effective_target(&payload.target_provider, &payload.provider),
        payload.no_fallback,
    )
    .and_then(|c| filter_frozen_media_candidates(&state, c))
    {
        Ok(c) => c,
        Err(e) => return media_error_response(&e, "image_generation_failed"),
    };

    let mut attempts = Vec::new();
    let mut last_err = MediaError::new(502, "no image generation adapter succeeded");
    let mut last_prov = String::new();
    let mut last_model = String::new();
    let mut last_dur = 0i64;

    for (idx, cand) in cands.iter().enumerate() {
        let Some(p) = snap.provider_by_name(&cand.provider_name) else {
            continue;
        };
        let t0 = Instant::now();
        let res = exec_image_gen(&snap, p, cand.kind, &cand.model, &payload).await;
        let dur = t0.elapsed().as_millis() as i64;
        match res {
            Ok(mut out) => {
                record_media_outcome(&state, &snap, cand, None);
                out.provider_used = cand.provider_name.clone();
                out.executed_model = cand.model.clone();
                out.failover_used = idx > 0;
                let mut task_id = String::new();
                if let Some(ref mut task) = out.task {
                    if task.id.is_empty() {
                        task.id = new_local_task_id();
                    }
                    task.client = payload.client.clone();
                    task.fill_url_aliases();
                    let _ = save_media_task(&state.pool, task);
                    attach_task_content_url(task, is_playground);
                    task_id = task.id.clone();
                }
                attempts.push(AttemptRecord {
                    ordinal: (idx + 1) as i64,
                    provider: cand.provider_name.clone(),
                    model: cand.model.clone(),
                    outcome: "success".to_string(),
                    status_code: 200,
                    duration_ms: dur,
                    error_summary: String::new(),
                });
                record_media_metric(
                    &state,
                    &payload.client,
                    &payload.model,
                    &cand.provider_name,
                    &cand.model,
                    "image",
                    out.data.len() as i64,
                    &task_id,
                    dur,
                    if out.task.is_some() { 202 } else { 200 },
                    "",
                    attempts,
                );
                let status = if out.task.is_some() {
                    StatusCode::ACCEPTED
                } else {
                    StatusCode::OK
                };
                let mut resp = (status, Json(out)).into_response();
                apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                return resp;
            }
            Err(e) => {
                record_media_outcome(&state, &snap, cand, Some(&e));
                attempts.push(AttemptRecord {
                    ordinal: (idx + 1) as i64,
                    provider: cand.provider_name.clone(),
                    model: cand.model.clone(),
                    outcome: "error".to_string(),
                    status_code: e.http_status() as i64,
                    duration_ms: dur,
                    error_summary: e.message.chars().take(200).collect(),
                });
                last_prov = cand.provider_name.clone();
                last_model = cand.model.clone();
                last_dur = dur;
                last_err = e;
                if payload.no_fallback {
                    break;
                }
            }
        }
    }
    record_media_metric(
        &state,
        &payload.client,
        &payload.model,
        &last_prov,
        &last_model,
        "image",
        0,
        "",
        last_dur,
        last_err.http_status() as i64,
        &last_err.message,
        attempts,
    );
    media_error_response(&last_err, "image_generation_failed")
}

/// `POST /v1/audio/speech` & `POST /api/playground/audio/speech`
pub async fn audio_speech(State(state): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return openai_error(405, "invalid_request_error", "method_not_allowed", "Method Not Allowed");
    }
    let path = req.uri().path().to_string();
    let is_playground = is_media_admin_alias(&path);
    if !is_playground && !check_public_auth(&state, &req) {
        return unauthorized_response();
    }
    if state.paused.load(Ordering::SeqCst) {
        return openai_error(503, "server_error", "gateway_paused", "Gateway is paused");
    }
    let headers = req.headers().clone();
    let raw = match read_request_bytes(req, MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => return openai_error(400, "invalid_request_error", "invalid_body", &e.message),
    };
    let mut payload: SpeechRequest = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => return openai_error(400, "invalid_request_error", "invalid_json", &format!("Invalid JSON: {e}")),
    };
    if payload.effective_text().trim().is_empty() {
        return openai_error(400, "invalid_request_error", "missing_input", "input is required");
    }
    let (hdr_prov, hdr_no_fb) = target_provider_from_headers(&headers);
    if payload.target_provider.is_empty() {
        payload.target_provider = hdr_prov;
    }
    if !payload.no_fallback {
        payload.no_fallback = hdr_no_fb;
    }
    payload.client = detect_media_client(&path, &headers);

    let snap = state.snapshot();
    let cands = match resolve_media_candidates(
        &snap,
        &state,
        "audio_tts",
        &payload.model,
        &effective_target(&payload.target_provider, &payload.provider),
        payload.no_fallback,
    )
    .and_then(|c| filter_frozen_media_candidates(&state, c))
    {
        Ok(c) => c,
        Err(e) => return media_error_response(&e, "speech_generation_failed"),
    };

    let mut attempts = Vec::new();
    let mut last_err = MediaError::new(502, "no speech synthesis adapter succeeded");
    let mut last_prov = String::new();
    let mut last_model = String::new();
    let mut last_dur = 0i64;

    for (idx, cand) in cands.iter().enumerate() {
        let Some(p) = snap.provider_by_name(&cand.provider_name) else {
            continue;
        };
        let t0 = Instant::now();
        let res = exec_speech_gen(&snap, p, cand.kind, &cand.model, &payload).await;
        let dur = t0.elapsed().as_millis() as i64;
        match res {
            Ok(mut out) => {
                record_media_outcome(&state, &snap, cand, None);
                out.provider_used = cand.provider_name.clone();
                out.executed_model = cand.model.clone();
                out.failover_used = idx > 0;
                let mut task_id = String::new();
                if let Some(ref mut task) = out.task {
                    if task.id.is_empty() {
                        task.id = new_local_task_id();
                    }
                    task.client = payload.client.clone();
                    task.fill_url_aliases();
                    let _ = save_media_task(&state.pool, task);
                    attach_task_content_url(task, is_playground);
                    task_id = task.id.clone();
                }
                attempts.push(AttemptRecord {
                    ordinal: (idx + 1) as i64,
                    provider: cand.provider_name.clone(),
                    model: cand.model.clone(),
                    outcome: "success".to_string(),
                    status_code: 200,
                    duration_ms: dur,
                    error_summary: String::new(),
                });
                record_media_metric(
                    &state,
                    &payload.client,
                    &payload.model,
                    &cand.provider_name,
                    &cand.model,
                    "audio_tts",
                    1,
                    &task_id,
                    dur,
                    if out.task.is_some() { 202 } else { 200 },
                    "",
                    attempts,
                );
                if out.task.is_some() {
                    let mut resp = (StatusCode::ACCEPTED, Json(out)).into_response();
                    apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                    return resp;
                }
                if !out.audio_bytes.is_empty() {
                    let ct = sanitize_served_media_mime(&out.content_type, "audio/mpeg");
                    let len = out.audio_bytes.len();
                    let mut resp = Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, ct)
                        .header(header::CONTENT_LENGTH, len.to_string())
                        .body(Body::from(out.audio_bytes))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                    apply_media_security_headers(resp.headers_mut(), ct);
                    apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                    return resp;
                }
                let mut resp = (StatusCode::OK, Json(out)).into_response();
                apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                return resp;
            }
            Err(e) => {
                record_media_outcome(&state, &snap, cand, Some(&e));
                attempts.push(AttemptRecord {
                    ordinal: (idx + 1) as i64,
                    provider: cand.provider_name.clone(),
                    model: cand.model.clone(),
                    outcome: "error".to_string(),
                    status_code: e.http_status() as i64,
                    duration_ms: dur,
                    error_summary: e.message.chars().take(200).collect(),
                });
                last_prov = cand.provider_name.clone();
                last_model = cand.model.clone();
                last_dur = dur;
                last_err = e;
                if payload.no_fallback {
                    break;
                }
            }
        }
    }
    record_media_metric(
        &state,
        &payload.client,
        &payload.model,
        &last_prov,
        &last_model,
        "audio_tts",
        0,
        "",
        last_dur,
        last_err.http_status() as i64,
        &last_err.message,
        attempts,
    );
    media_error_response(&last_err, "speech_generation_failed")
}

/// `POST /v1/audio/transcriptions` & `POST /api/playground/audio/transcriptions`
pub async fn audio_transcriptions(State(state): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return openai_error(405, "invalid_request_error", "method_not_allowed", "Method Not Allowed");
    }
    let path = req.uri().path().to_string();
    let is_playground = is_media_admin_alias(&path);
    if !is_playground && !check_public_auth(&state, &req) {
        return unauthorized_response();
    }
    if state.paused.load(Ordering::SeqCst) {
        return openai_error(503, "server_error", "gateway_paused", "Gateway is paused");
    }
    let headers = req.headers().clone();
    let ct = header_str(&headers, "content-type").unwrap_or("").to_string();
    let raw = match read_request_bytes(req, MAX_MULTIPART_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => return openai_error(400, "invalid_request_error", "invalid_body", &e.message),
    };

    let mut payload = AudioTranscribeRequest::default();
    if ct.trim().to_lowercase().starts_with("multipart/form-data") {
        let parts = match parse_multipart_form(&ct, &raw) {
            Ok(p) => p,
            Err(e) => return openai_error(400, "invalid_request_error", "invalid_multipart", &e),
        };
        for part in parts {
            let as_text = || String::from_utf8_lossy(&part.data).trim().to_string();
            match part.name.as_str() {
                "model" => payload.model = as_text(),
                "language" => payload.language = as_text(),
                "prompt" => payload.prompt = as_text(),
                "response_format" => payload.response_format = as_text(),
                "provider" => payload.provider = as_text(),
                "target_provider" => payload.target_provider = as_text(),
                "audio_url" => payload.audio_url = as_text(),
                "no_fallback" => {
                    payload.no_fallback = matches!(as_text().to_lowercase().as_str(), "1" | "true" | "yes");
                }
                "temperature" => {
                    if let Ok(tv) = as_text().parse::<f64>() {
                        payload.temperature = Some(tv);
                    }
                }
                "file" => {
                    if part.data.len() > MAX_UPLOAD_AUDIO_BYTES {
                        return openai_error(
                            413,
                            "invalid_request_error",
                            "file_too_large",
                            "Audio file exceeds 32 MiB limit",
                        );
                    }
                    payload.file_data = part.data;
                    payload.file_name = part.filename.unwrap_or_default();
                    payload.mime_type = part.content_type.unwrap_or_default();
                }
                _ => {}
            }
        }
    } else {
        #[derive(Deserialize)]
        struct JsonTranscribe {
            #[serde(flatten)]
            inner: AudioTranscribeRequest,
            #[serde(default)]
            audio_base64: String,
        }
        let parsed: JsonTranscribe = match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(e) => return openai_error(400, "invalid_request_error", "invalid_json", &format!("Invalid JSON: {e}")),
        };
        payload = parsed.inner;
        if payload.file_data.is_empty() && !parsed.audio_base64.is_empty() {
            let mut b64 = parsed.audio_base64.as_str();
            if b64.to_lowercase().starts_with("data:") {
                if let Some(comma) = b64.find(',') {
                    if payload.mime_type.is_empty() {
                        let hdr = b64[5..comma].split(';').next().unwrap_or("").trim();
                        if hdr.contains('/') {
                            payload.mime_type = hdr.to_string();
                        }
                    }
                    b64 = &b64[comma + 1..];
                }
            }
            match BASE64.decode(b64.trim()) {
                Ok(decoded) => payload.file_data = decoded,
                Err(_) => {
                    return openai_error(
                        400,
                        "invalid_request_error",
                        "invalid_audio_base64",
                        "Invalid base64 audio payload",
                    )
                }
            }
        }
    }

    if payload.file_data.is_empty() && payload.audio_url.trim().is_empty() {
        return openai_error(
            400,
            "invalid_request_error",
            "missing_audio",
            "file or audio_url is required",
        );
    }
    let (hdr_prov, hdr_no_fb) = target_provider_from_headers(&headers);
    if payload.target_provider.is_empty() {
        payload.target_provider = hdr_prov;
    }
    if !payload.no_fallback {
        payload.no_fallback = hdr_no_fb;
    }
    payload.client = detect_media_client(&path, &headers);

    let snap = state.snapshot();
    let cands = match resolve_media_candidates(
        &snap,
        &state,
        "audio_stt",
        &payload.model,
        &effective_target(&payload.target_provider, &payload.provider),
        payload.no_fallback,
    )
    .and_then(|c| filter_frozen_media_candidates(&state, c))
    {
        Ok(c) => c,
        Err(e) => return media_error_response(&e, "transcription_failed"),
    };

    let mut attempts = Vec::new();
    let mut last_err = MediaError::new(502, "no audio transcription adapter succeeded");
    let mut last_prov = String::new();
    let mut last_model = String::new();
    let mut last_dur = 0i64;

    for (idx, cand) in cands.iter().enumerate() {
        let Some(p) = snap.provider_by_name(&cand.provider_name) else {
            continue;
        };
        let t0 = Instant::now();
        let res = exec_transcribe(&snap, p, cand.kind, &cand.model, &payload).await;
        let dur = t0.elapsed().as_millis() as i64;
        match res {
            Ok(mut out) => {
                record_media_outcome(&state, &snap, cand, None);
                out.provider_used = cand.provider_name.clone();
                out.executed_model = cand.model.clone();
                out.failover_used = idx > 0;
                attempts.push(AttemptRecord {
                    ordinal: (idx + 1) as i64,
                    provider: cand.provider_name.clone(),
                    model: cand.model.clone(),
                    outcome: "success".to_string(),
                    status_code: 200,
                    duration_ms: dur,
                    error_summary: String::new(),
                });
                record_media_metric(
                    &state,
                    &payload.client,
                    &payload.model,
                    &cand.provider_name,
                    &cand.model,
                    "audio_stt",
                    1,
                    "",
                    dur,
                    200,
                    "",
                    attempts,
                );
                let rf = payload.response_format.trim().to_lowercase();
                if rf == "text" || rf == "srt" || rf == "vtt" {
                    let mut resp = Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                        .body(Body::from(out.text))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                    apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                    return resp;
                }
                if !out.raw_json.is_empty() && !is_playground {
                    let mut resp = Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(out.raw_json))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                    apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                    return resp;
                }
                let mut resp = (StatusCode::OK, Json(out)).into_response();
                apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                return resp;
            }
            Err(e) => {
                record_media_outcome(&state, &snap, cand, Some(&e));
                attempts.push(AttemptRecord {
                    ordinal: (idx + 1) as i64,
                    provider: cand.provider_name.clone(),
                    model: cand.model.clone(),
                    outcome: "error".to_string(),
                    status_code: e.http_status() as i64,
                    duration_ms: dur,
                    error_summary: e.message.chars().take(200).collect(),
                });
                last_prov = cand.provider_name.clone();
                last_model = cand.model.clone();
                last_dur = dur;
                last_err = e;
                if payload.no_fallback {
                    break;
                }
            }
        }
    }
    record_media_metric(
        &state,
        &payload.client,
        &payload.model,
        &last_prov,
        &last_model,
        "audio_stt",
        0,
        "",
        last_dur,
        last_err.http_status() as i64,
        &last_err.message,
        attempts,
    );
    media_error_response(&last_err, "transcription_failed")
}

/// `POST /v1/audio/music` & `POST /api/playground/audio/music`
pub async fn audio_music(State(state): State<ApiState>, req: Request) -> Response {
    if req.method() != Method::POST {
        return openai_error(405, "invalid_request_error", "method_not_allowed", "Method Not Allowed");
    }
    let path = req.uri().path().to_string();
    let is_playground = is_media_admin_alias(&path);
    if !is_playground && !check_public_auth(&state, &req) {
        return unauthorized_response();
    }
    if state.paused.load(Ordering::SeqCst) {
        return openai_error(503, "server_error", "gateway_paused", "Gateway is paused");
    }
    let headers = req.headers().clone();
    let raw = match read_request_bytes(req, MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => return openai_error(400, "invalid_request_error", "invalid_body", &e.message),
    };
    let mut payload: MusicGenRequest = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => return openai_error(400, "invalid_request_error", "invalid_json", &format!("Invalid JSON: {e}")),
    };
    if payload.prompt.trim().is_empty() {
        return openai_error(400, "invalid_request_error", "missing_prompt", "prompt is required");
    }
    if payload.duration <= 0 && payload.duration_seconds > 0 {
        payload.duration = payload.duration_seconds;
    }
    let (hdr_prov, hdr_no_fb) = target_provider_from_headers(&headers);
    if payload.target_provider.is_empty() {
        payload.target_provider = hdr_prov;
    }
    if !payload.no_fallback {
        payload.no_fallback = hdr_no_fb;
    }
    payload.client = detect_media_client(&path, &headers);

    let snap = state.snapshot();
    let cands = match resolve_media_candidates(
        &snap,
        &state,
        "music",
        &payload.model,
        &effective_target(&payload.target_provider, &payload.provider),
        payload.no_fallback,
    )
    .and_then(|c| filter_frozen_media_candidates(&state, c))
    {
        Ok(c) => c,
        Err(e) => return media_error_response(&e, "music_generation_failed"),
    };

    let accept_audio = header_str(&headers, "accept")
        .map(|v| v.to_lowercase().contains("audio/"))
        .unwrap_or(false);
    let mut attempts = Vec::new();
    let mut last_err = MediaError::new(502, "no music generation adapter succeeded");
    let mut last_prov = String::new();
    let mut last_model = String::new();
    let mut last_dur = 0i64;

    for (idx, cand) in cands.iter().enumerate() {
        let Some(p) = snap.provider_by_name(&cand.provider_name) else {
            continue;
        };
        let t0 = Instant::now();
        let res = exec_music_gen(&snap, p, cand.kind, &cand.model, &payload).await;
        let dur = t0.elapsed().as_millis() as i64;
        match res {
            Ok(mut out) => {
                record_media_outcome(&state, &snap, cand, None);
                out.provider_used = cand.provider_name.clone();
                out.executed_model = cand.model.clone();
                out.failover_used = idx > 0;
                let mut task_id = String::new();
                if let Some(ref mut task) = out.task {
                    if task.id.is_empty() {
                        task.id = new_local_task_id();
                    }
                    task.client = payload.client.clone();
                    task.fill_url_aliases();
                    let _ = save_media_task(&state.pool, task);
                    attach_task_content_url(task, is_playground);
                    task_id = task.id.clone();
                }
                attempts.push(AttemptRecord {
                    ordinal: (idx + 1) as i64,
                    provider: cand.provider_name.clone(),
                    model: cand.model.clone(),
                    outcome: "success".to_string(),
                    status_code: 200,
                    duration_ms: dur,
                    error_summary: String::new(),
                });
                record_media_metric(
                    &state,
                    &payload.client,
                    &payload.model,
                    &cand.provider_name,
                    &cand.model,
                    "music",
                    1,
                    &task_id,
                    dur,
                    if out.task.is_some() { 202 } else { 200 },
                    "",
                    attempts,
                );
                if out.task.is_some() {
                    let mut resp = (StatusCode::ACCEPTED, Json(out)).into_response();
                    apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                    return resp;
                }
                if !out.audio_bytes.is_empty() && accept_audio {
                    let ct = sanitize_served_media_mime(&out.content_type, "audio/wav");
                    let len = out.audio_bytes.len();
                    let mut resp = Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, ct)
                        .header(header::CONTENT_LENGTH, len.to_string())
                        .body(Body::from(out.audio_bytes))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                    apply_media_security_headers(resp.headers_mut(), ct);
                    apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                    return resp;
                }
                if out.b64_json.is_empty() && !out.audio_bytes.is_empty() {
                    out.b64_json = BASE64.encode(&out.audio_bytes);
                }
                let mut resp = (StatusCode::OK, Json(out)).into_response();
                apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                return resp;
            }
            Err(e) => {
                record_media_outcome(&state, &snap, cand, Some(&e));
                attempts.push(AttemptRecord {
                    ordinal: (idx + 1) as i64,
                    provider: cand.provider_name.clone(),
                    model: cand.model.clone(),
                    outcome: "error".to_string(),
                    status_code: e.http_status() as i64,
                    duration_ms: dur,
                    error_summary: e.message.chars().take(200).collect(),
                });
                last_prov = cand.provider_name.clone();
                last_model = cand.model.clone();
                last_dur = dur;
                last_err = e;
                if payload.no_fallback {
                    break;
                }
            }
        }
    }
    record_media_metric(
        &state,
        &payload.client,
        &payload.model,
        &last_prov,
        &last_model,
        "music",
        0,
        "",
        last_dur,
        last_err.http_status() as i64,
        &last_err.message,
        attempts,
    );
    media_error_response(&last_err, "music_generation_failed")
}

/// `POST /v1/videos`, `POST /v1/video/generations`, `POST /api/playground/videos`
pub async fn videos_root(State(state): State<ApiState>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let is_playground = is_media_admin_alias(&path);
    if !is_playground && !check_public_auth(&state, &req) {
        return unauthorized_response();
    }
    if req.method() == Method::GET {
        let mut tasks = list_media_tasks(&state.pool, "video", 30).unwrap_or_default();
        for t in &mut tasks {
            attach_task_content_url(t, is_playground);
        }
        return Json(json!({"items": tasks, "total": tasks.len()})).into_response();
    }
    if req.method() != Method::POST {
        return openai_error(405, "invalid_request_error", "method_not_allowed", "Method Not Allowed");
    }
    if state.paused.load(Ordering::SeqCst) {
        return openai_error(503, "server_error", "gateway_paused", "Gateway is paused");
    }
    let headers = req.headers().clone();
    let raw = match read_request_bytes(req, MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => return openai_error(400, "invalid_request_error", "invalid_body", &e.message),
    };
    let mut payload: MediaTaskRequest = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => return openai_error(400, "invalid_request_error", "invalid_json", &format!("Invalid JSON: {e}")),
    };
    if payload.prompt.trim().is_empty() {
        return openai_error(400, "invalid_request_error", "missing_prompt", "prompt is required");
    }
    let modality = if payload.modality.trim().is_empty() {
        "video".to_string()
    } else {
        payload.modality.trim().to_lowercase()
    };
    if !matches!(modality.as_str(), "video" | "music" | "image" | "audio_tts") {
        return openai_error(
            400,
            "invalid_request_error",
            "invalid_modality",
            "Unsupported media task modality",
        );
    }
    payload.modality = modality.clone();
    let (hdr_prov, hdr_no_fb) = target_provider_from_headers(&headers);
    if payload.target_provider.is_empty() {
        payload.target_provider = hdr_prov;
    }
    if !payload.no_fallback {
        payload.no_fallback = hdr_no_fb;
    }
    payload.client = detect_media_client(&path, &headers);

    let snap = state.snapshot();
    let cands = match resolve_media_candidates(
        &snap,
        &state,
        &modality,
        &payload.model,
        &effective_target(&payload.target_provider, &payload.provider),
        payload.no_fallback,
    )
    .and_then(|c| filter_frozen_media_candidates(&state, c))
    {
        Ok(c) => c,
        Err(e) => return media_error_response(&e, "video_generation_failed"),
    };

    let mut attempts = Vec::new();
    let mut last_err = MediaError::new(502, "no media task adapter succeeded");
    let mut last_prov = String::new();
    let mut last_model = String::new();
    let mut last_dur = 0i64;

    for (idx, cand) in cands.iter().enumerate() {
        let Some(p) = snap.provider_by_name(&cand.provider_name) else {
            continue;
        };
        let t0 = Instant::now();
        let res = exec_create_task(&snap, p, cand.kind, &cand.model, &payload).await;
        let dur = t0.elapsed().as_millis() as i64;
        match res {
            Ok(mut task) => {
                record_media_outcome(&state, &snap, cand, None);
                if task.id.is_empty() {
                    task.id = new_local_task_id();
                }
                task.provider = cand.provider_name.clone();
                task.model = cand.model.clone();
                task.modality = modality.clone();
                task.client = payload.client.clone();
                if task.prompt_summary.is_empty() {
                    task.prompt_summary = payload.prompt.clone();
                }
                task.fill_url_aliases();
                let _ = save_media_task(&state.pool, &mut task);
                cache_inline_bytes_if_present(&state, &mut task);
                attach_task_content_url(&mut task, is_playground);
                attempts.push(AttemptRecord {
                    ordinal: (idx + 1) as i64,
                    provider: cand.provider_name.clone(),
                    model: cand.model.clone(),
                    outcome: "success".to_string(),
                    status_code: if task.is_terminal() { 200 } else { 202 },
                    duration_ms: dur,
                    error_summary: String::new(),
                });
                record_media_metric(
                    &state,
                    &payload.client,
                    &payload.model,
                    &cand.provider_name,
                    &cand.model,
                    &modality,
                    1,
                    &task.id,
                    dur,
                    if task.is_terminal() { 200 } else { 202 },
                    "",
                    attempts,
                );
                let sc = if task.is_terminal() {
                    StatusCode::OK
                } else {
                    StatusCode::ACCEPTED
                };
                let mut resp = (sc, Json(task)).into_response();
                apply_provider_headers(&mut resp, &cand.provider_name, &cand.model);
                return resp;
            }
            Err(e) => {
                record_media_outcome(&state, &snap, cand, Some(&e));
                attempts.push(AttemptRecord {
                    ordinal: (idx + 1) as i64,
                    provider: cand.provider_name.clone(),
                    model: cand.model.clone(),
                    outcome: "error".to_string(),
                    status_code: e.http_status() as i64,
                    duration_ms: dur,
                    error_summary: e.message.chars().take(200).collect(),
                });
                last_prov = cand.provider_name.clone();
                last_model = cand.model.clone();
                last_dur = dur;
                last_err = e;
                if payload.no_fallback {
                    break;
                }
            }
        }
    }
    record_media_metric(
        &state,
        &payload.client,
        &payload.model,
        &last_prov,
        &last_model,
        &modality,
        0,
        "",
        last_dur,
        last_err.http_status() as i64,
        &last_err.message,
        attempts,
    );
    media_error_response(&last_err, "video_generation_failed")
}

/// `GET/HEAD /v1/videos/{*rest}`, `/v1/video/generations/{*rest}`, `/api/playground/videos/{*rest}`
pub async fn videos_by_path(
    State(state): State<ApiState>,
    AxumPath(rest): AxumPath<String>,
    req: Request,
) -> Response {
    handle_task_by_suffix(state, rest, req).await
}

/// `GET/HEAD /v1/tasks/{*rest}` & `/api/playground/tasks/{*rest}`
pub async fn media_tasks_by_path(
    State(state): State<ApiState>,
    AxumPath(rest): AxumPath<String>,
    req: Request,
) -> Response {
    handle_task_by_suffix(state, rest, req).await
}

async fn handle_task_by_suffix(state: ApiState, rest: String, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let is_playground = is_media_admin_alias(&path);
    if !is_playground && !check_public_auth(&state, &req) {
        return unauthorized_response();
    }
    let parts: Vec<&str> = rest.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return openai_error(400, "invalid_request_error", "missing_task_id", "task id is required");
    }
    let task_id = parts[0];
    let is_content = parts.len() >= 2 && parts[1] == "content";
    let method = req.method().clone();
    if method != Method::GET && !(is_content && method == Method::HEAD) {
        return openai_error(405, "invalid_request_error", "method_not_allowed", "Method Not Allowed");
    }

    let mut task = match get_or_refresh_media_task(&state, task_id).await {
        Ok(t) => t,
        Err(e) => {
            let code = if e.http_status() == 404 { "task_not_found" } else { "task_query_failed" };
            return media_error_response(&e, code);
        }
    };

    if is_content {
        return stream_task_content(&state, &mut task, &method, req.headers()).await;
    }
    attach_task_content_url(&mut task, is_playground);
    Json(task).into_response()
}

async fn stream_task_content(
    state: &ApiState,
    task: &mut MediaTask,
    method: &Method,
    req_headers: &HeaderMap,
) -> Response {
    let store = ensure_media_store(state);
    if let Some(ref st) = store {
        if !task.local_media_id.is_empty() {
            if let Ok((file, meta)) = st.open(&task.local_media_id) {
                return serve_file_with_range(file, &meta, method, req_headers);
            }
        }
    }
    if task.status != MEDIA_TASK_STATUS_COMPLETED {
        return openai_error(
            409,
            "invalid_request_error",
            "task_not_ready",
            "Media task has not completed yet",
        );
    }
    let snap = state.snapshot();
    let (bytes, ct) = match fetch_task_content_bytes(&snap, task).await {
        Ok(res) => res,
        Err(e) => return media_error_response(&e, "media_fetch_failed"),
    };
    let save_ct = if (ct.is_empty() || ct.eq_ignore_ascii_case("application/octet-stream"))
        && !task.mime_type.is_empty()
    {
        task.mime_type.clone()
    } else {
        ct
    };
    if let Some(ref st) = store {
        match st.save_bytes(&bytes, &save_ct, "") {
            Ok(meta) => {
                task.local_media_id = meta.id.clone();
                if meta.mime_type != "application/octet-stream" {
                    task.mime_type = meta.mime_type.clone();
                }
                let _ = save_media_task(&state.pool, task);
                if let Ok((file, open_meta)) = st.open(&meta.id) {
                    return serve_file_with_range(file, &open_meta, method, req_headers);
                }
            }
            Err(e) => {
                return openai_error(502, "upstream_error", "media_cache_failed", &e);
            }
        }
    }
    let safe_ct = sanitize_served_media_mime(&save_ct, "");
    let len = bytes.len();
    let body = if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(bytes)
    };
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, safe_ct)
        .header(header::CONTENT_LENGTH, len.to_string())
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    apply_media_security_headers(resp.headers_mut(), safe_ct);
    resp
}

/// `GET/HEAD /v1/media/{*path}` & `GET/HEAD /api/media/{*path}`
pub async fn serve_local_media(
    State(state): State<ApiState>,
    AxumPath(media_path): AxumPath<String>,
    req: Request,
) -> Response {
    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return openai_error(405, "invalid_request_error", "method_not_allowed", "Method Not Allowed");
    }
    let path = req.uri().path().to_string();
    let is_admin = is_media_admin_alias(&path);
    if !is_admin && !check_public_auth(&state, &req) {
        return unauthorized_response();
    }
    let Some(store) = ensure_media_store(&state) else {
        return openai_error(404, "invalid_request_error", "not_found", "Media store unavailable");
    };
    let Ok((file, meta)) = store.open(&media_path) else {
        return openai_error(404, "invalid_request_error", "not_found", "Media file not found");
    };
    serve_file_with_range(file, &meta, &method, req.headers())
}

/// `GET /api/media-tasks` (mirrors Go `handleAPIMediaTasksList`; returns 405 for other methods).
pub async fn api_media_tasks(
    State(state): State<ApiState>,
    Query(q): Query<HashMap<String, String>>,
    req: Request,
) -> Response {
    if req.method() != Method::GET {
        return crate::api::json_error(405, "Method Not Allowed");
    }
    let modality = q.get("modality").map(|s| s.as_str()).unwrap_or("");
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0 && n <= 100)
        .unwrap_or(30);
    let mut tasks = list_media_tasks(&state.pool, modality, limit).unwrap_or_default();
    for t in &mut tasks {
        attach_task_content_url(t, true);
    }
    Json(json!({
        "items": tasks,
        "total": tasks.len(),
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Unit tests (isolated temp dirs, zero live upstream calls)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    fn tmp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, AtomicOrdering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "lapwingd-media-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create tmp dir");
        dir
    }

    #[test]
    fn media_store_save_resolve_and_traversal_guards() {
        let dir = tmp_dir("store");
        let store = MediaStore::new(&dir).expect("new store");
        let meta = store
            .save_bytes(b"fake-png-bytes", "image/png", "")
            .expect("save bytes");
        assert!(is_media_id_valid(&meta.id));
        assert_eq!(meta.mime_type, "image/png");
        assert!(meta.filename.ends_with(".png"));

        // Safe resolution by ID and ID.ext
        let r1 = store.resolve(&meta.id).expect("resolve id");
        assert_eq!(r1.id, meta.id);
        let r2 = store.resolve(&meta.filename).expect("resolve filename");
        assert_eq!(r2.id, meta.id);

        // Wrong extension rejected
        assert!(store.resolve(&format!("{}.jpg", meta.id)).is_err());

        // Path traversal & invalid IDs strictly rejected
        for bad in [
            "",
            ".",
            "..",
            "../config.toml",
            "..%2fconfig.toml",
            "a/b",
            "a\\b",
            "deadbeef",
            "ZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZZ",
            &format!("{}\0.png", meta.id),
            &format!("../media/{}", meta.filename),
        ] {
            assert!(store.resolve(bad).is_err(), "expected traversal rejected for {bad:?}");
        }

        // Unsafe MIME coerced to octet-stream / .bin
        let bad_mime = store
            .save_bytes(b"<script>alert(1)</script>", "text/html", "")
            .expect("save html bytes");
        assert_eq!(bad_mime.mime_type, "application/octet-stream");
        assert!(bad_mime.filename.ends_with(".bin"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(store.dir()).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            let file_mode = fs::metadata(&meta.path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
        }

        // Symlink escape rejected
        #[cfg(unix)]
        {
            let outside = dir.join("secret.png");
            fs::write(&outside, b"secret").unwrap();
            let fake_id = "0123456789abcdef0123456789abcdef";
            let link_path = store.dir().join(format!("{fake_id}.png"));
            std::os::unix::fs::symlink(&outside, &link_path).unwrap();
            assert!(store.resolve(fake_id).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_tasks_sqlite_roundtrip_and_terminal_lock() {
        let dir = tmp_dir("tasks");
        let pool = StoragePool::open(&dir).expect("open pool");

        let mut task = MediaTask {
            id: "task_abc123".to_string(),
            modality: "video".to_string(),
            provider: "fake-prov".to_string(),
            model: "veo-3".to_string(),
            upstream_task_id: "op/123".to_string(),
            status: MEDIA_TASK_STATUS_QUEUED.to_string(),
            progress: 10,
            prompt_summary: "a".repeat(300),
            client: "playground".to_string(),
            ..Default::default()
        };
        save_media_task(&pool, &mut task).expect("insert task");
        assert_eq!(task.object, "video.task");
        assert!(task.prompt_summary.ends_with('…'));
        assert_eq!(task.prompt_summary.chars().count(), 241);

        // Transition to completed
        task.status = MEDIA_TASK_STATUS_COMPLETED.to_string();
        task.progress = 100;
        task.output_url = "https://example.com/out.mp4".to_string();
        save_media_task(&pool, &mut task).expect("complete task");

        // Terminal state must NOT regress back to queued/failed
        let mut stale = task.clone();
        stale.status = MEDIA_TASK_STATUS_QUEUED.to_string();
        stale.progress = 5;
        stale.error_msg = "late error".to_string();
        save_media_task(&pool, &mut stale).expect("stale update");

        let loaded = get_media_task(&pool, "task_abc123")
            .expect("get task")
            .expect("task exists");
        assert_eq!(loaded.status, MEDIA_TASK_STATUS_COMPLETED);
        assert_eq!(loaded.progress, 100);
        assert_eq!(loaded.error_msg, "");
        assert_eq!(loaded.video_url, "https://example.com/out.mp4");
        assert!(loaded.completed_at > 0);

        let list = list_media_tasks(&pool, "video", 10).expect("list tasks");
        assert_eq!(list.len(), 1);
        assert!(list_media_tasks(&pool, "music", 10).expect("list music").is_empty());

        assert!(delete_media_task(&pool, "task_abc123").expect("delete"));
        assert!(get_media_task(&pool, "task_abc123").expect("get after del").is_none());

        drop(pool);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ssrf_guards_block_internal_and_metadata_urls() {
        for bad in [
            "http://127.0.0.1:8080/a.mp3",
            "http://localhost/a.mp3",
            "http://10.0.0.1/a.png",
            "http://172.16.0.5/a.png",
            "http://192.168.1.1/a.png",
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://[::1]/a.mp4",
            "http://[::ffff:127.0.0.1]/a.mp4",
            "http://100.64.0.1/a.mp4",
            "file:///etc/passwd",
            "ftp://example.com/a.mp3",
        ] {
            assert!(
                validate_safe_media_url(bad).is_err(),
                "expected SSRF block for {bad}"
            );
        }
        assert!(validate_safe_media_url("https://cdn.example.com/video.mp4").is_ok());
    }

    #[test]
    fn multipart_parser_handles_fields_and_binary_file() {
        let boundary = "----TestBoundary123";
        let ct = format!("multipart/form-data; boundary={boundary}");
        let mut body = Vec::new();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"model\"\r\n\r\n\
                 whisper-1\r\n\
                 --{boundary}\r\n\
                 Content-Disposition: form-data; name=\"temperature\"\r\n\r\n\
                 0.2\r\n\
                 --{boundary}\r\n\
                 Content-Disposition: form-data; name=\"file\"; filename=\"clip.wav\"\r\n\
                 Content-Type: audio/wav\r\n\r\n"
            )
            .as_bytes(),
        );
        let binary_audio = [0u8, 1, 2, 255, 13, 10, 42, 0];
        body.extend_from_slice(&binary_audio);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let parts = parse_multipart_form(&ct, &body).expect("parse multipart");
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].name, "model");
        assert_eq!(parts[0].data, b"whisper-1");
        assert_eq!(parts[1].name, "temperature");
        assert_eq!(parts[1].data, b"0.2");
        assert_eq!(parts[2].name, "file");
        assert_eq!(parts[2].filename.as_deref(), Some("clip.wav"));
        assert_eq!(parts[2].content_type.as_deref(), Some("audio/wav"));
        assert_eq!(parts[2].data, binary_audio);
    }

    #[test]
    fn byte_range_parser_and_pcm_wav_wrap() {
        assert_eq!(parse_single_byte_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_single_byte_range("bytes=90-", 100), Some((90, 99)));
        assert_eq!(parse_single_byte_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_single_byte_range("bytes=100-200", 100), None);
        assert_eq!(parse_single_byte_range("bytes=0-1,2-3", 100), None);

        let wav = wrap_pcm_as_wav(&[0, 0, 1, 0], 24_000, 1, 16);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 48);
    }

    #[test]
    fn secret_redaction_and_mime_sanitization() {
        let msg = "GET https://example.com?key=sk-test%2Bsecret failed";
        assert!(!redact_secrets(msg.to_string(), &["sk-test+secret"]).contains("sk-test"));
        assert_eq!(sanitize_served_media_mime("image/svg+xml", ""), "application/octet-stream");
        assert_eq!(sanitize_served_media_mime("text/html; charset=utf-8", "audio/mpeg"), "audio/mpeg");
        assert_eq!(sanitize_served_media_mime("image/png; charset=binary", ""), "image/png");
    }
}
