//! Outbound inference adapters for OpenAI Chat Completions, OpenAI Responses,
//! Anthropic Messages, Google AI Studio, and Vertex AI, plus bidirectional
//! protocol translation and thought-signature handling.
//!
//! Security invariants carried from Go `internal/adapter`:
//! - Client headers are allowlisted/sanitized (`forward_headers.go`): only a
//!   safe User-Agent, anthropic-beta and x-opencode-session may pass through;
//!   Host is never copied (reqwest derives it from the target URL).
//! - Provider custom headers are validated before applying (invalid or
//!   forbidden names such as Host/Content-Length are skipped).
//! - Provider custom body fields are merged last (custom wins).
//! - Remote media URLs to private/loopback/link-local hosts are replaced
//!   with a `[Remote Media: <url>]` placeholder and never fetched.

use std::net::IpAddr;

use axum::http::HeaderMap;
use reqwest::header::{HeaderName, HeaderValue};
use serde_json::{json, Map, Value};

use crate::signatures::{next_call_id, normalize_model_name, SignatureEntry, SignatureStore};
use crate::catalog::{CatalogSnapshot, ProviderEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Chat,
    Responses,
    Messages,
    Gemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamKind {
    OpenAiChat,
    OpenAiResponses,
    Anthropic,
    GeminiStudio,
    GeminiVertex,
    Unsupported,
}

impl UpstreamKind {
    pub fn is_gemini(self) -> bool {
        matches!(self, UpstreamKind::GeminiStudio | UpstreamKind::GeminiVertex)
    }
}

pub fn upstream_kind(provider_type: &str) -> UpstreamKind {
    match provider_type.trim().to_lowercase().as_str() {
        "openai_compatible" | "openai" | "openai_chat" | "custom_openai" | "ollama" | "local" => {
            UpstreamKind::OpenAiChat
        }
        "openai_responses" | "responses" => UpstreamKind::OpenAiResponses,
        "anthropic" | "anthropic_messages" | "claude" => UpstreamKind::Anthropic,
        "google_ai_studio" | "ai_studio" | "google_gemini" | "gemini" | "gemini_studio" => {
            UpstreamKind::GeminiStudio
        }
        "gcp_vertex_ai" | "gcp_vertex" | "vertex_ai" | "vertex" | "gcp" => {
            UpstreamKind::GeminiVertex
        }
        _ => UpstreamKind::Unsupported,
    }
}

pub fn resolve_chat_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let base = if base.is_empty() { "https://api.openai.com/v1" } else { base };
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else {
        format!("{base}/chat/completions")
    }
}

pub fn resolve_responses_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let base = if base.is_empty() { "https://api.openai.com/v1" } else { base };
    if base.ends_with("/responses") {
        base.to_string()
    } else if base.ends_with("/v1") || base.contains("/v1/") {
        format!("{base}/responses")
    } else {
        format!("{base}/v1/responses")
    }
}

pub fn resolve_messages_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let base = if base.is_empty() { "https://api.anthropic.com/v1" } else { base };
    if base.ends_with("/messages") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

fn append_query_pairs(base: String, pairs: &[(&str, &str)]) -> String {
    if pairs.is_empty() {
        return base;
    }
    match reqwest::Url::parse(&base) {
        Ok(mut u) => {
            {
                let mut q = u.query_pairs_mut();
                for (k, v) in pairs {
                    if !v.is_empty() {
                        q.append_pair(k, v);
                    }
                }
            }
            u.to_string()
        }
        Err(_) => base,
    }
}

pub fn resolve_gemini_studio_url(base_url: &str, model: &str, stream: bool, api_key: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let base = if base.is_empty() {
        "https://generativelanguage.googleapis.com"
    } else {
        base
    };
    let action = if stream { "streamGenerateContent" } else { "generateContent" };
    let mut target = if base.contains("/models") {
        format!("{base}/{model}:{action}")
    } else if base.ends_with("/v1beta") || base.ends_with("/v1") {
        format!("{base}/models/{model}:{action}")
    } else {
        format!("{base}/v1beta/models/{model}:{action}")
    };
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    if stream {
        pairs.push(("alt", "sse"));
    }
    let key = api_key.trim();
    if !key.is_empty() {
        pairs.push(("key", key));
    }
    target = append_query_pairs(target, &pairs);
    target
}

pub fn resolve_gemini_vertex_url(
    base_url: &str,
    project_id: &str,
    location: &str,
    model: &str,
    stream: bool,
    api_key: &str,
) -> String {
    let location = {
        let v = location.trim();
        if v.is_empty() { "global" } else { v }
    };
    let base = base_url.trim().trim_end_matches('/');
    let host_default = if location.eq_ignore_ascii_case("global") {
        "https://aiplatform.googleapis.com".to_string()
    } else {
        format!("https://{location}-aiplatform.googleapis.com")
    };
    let base = if base.is_empty() { host_default.as_str() } else { base };
    let action = if stream { "streamGenerateContent" } else { "generateContent" };
    let project = project_id.trim();
    let mut target = if base.contains("/models") {
        format!("{base}/{model}:{action}")
    } else if project.is_empty() {
        format!("{base}/v1/publishers/google/models/{model}:{action}")
    } else {
        format!(
            "{base}/v1/projects/{project}/locations/{location}/publishers/google/models/{model}:{action}"
        )
    };
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    if stream {
        pairs.push(("alt", "sse"));
    }
    let key = api_key.trim();
    if !key.is_empty() {
        pairs.push(("key", key));
    }
    target = append_query_pairs(target, &pairs);
    target
}

fn host_is_blocked(host: &str) -> bool {
    let h = host.trim().trim_matches(|c| c == '[' || c == ']').to_lowercase();
    if h == "metadata.google.internal" || h == "metadata" {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast(),
            IpAddr::V6(v6) => {
                let seg = v6.segments()[0];
                (seg & 0xffc0) == 0xfe80 || v6.is_unspecified()
            }
        };
    }
    false
}

/// Reject link-local/metadata provider URLs before dialing (loopback is
/// allowed by design for local providers and tests).
pub fn validate_upstream_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("invalid provider base_url: {e}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported provider URL scheme {scheme}"));
    }
    let host = parsed.host_str().unwrap_or("");
    if host_is_blocked(host) {
        return Err(format!("provider host {host} is blocked (link-local/metadata SSRF guard)"));
    }
    Ok(())
}

fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Redact a provider API key from transport/error text, both raw and as the
/// percent-encoded query value used in Gemini/Vertex URLs.
pub fn redact_query_secret(input: &str, secret: &str) -> String {
    let s = secret.trim();
    if s.is_empty() {
        return input.to_string();
    }
    let mut out = input.replace(s, "[REDACTED]");
    let encoded = percent_encode_query(s);
    if encoded != s {
        out = out.replace(&encoded, "[REDACTED]");
    }
    out
}

/// True when a remote media URL points at a private/loopback/link-local
/// address (or non-http scheme). Such URLs are never fetched by the gateway.
pub fn is_private_media_url(raw: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw.trim()) else {
        return true;
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return true;
    }
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    if host == "localhost" || host.ends_with(".localhost") || host == "metadata.google.internal" {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_private()
                    || v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

/// Replace private remote media URLs in a JSON request tree with the Go
/// `[Remote Media: <url>]` placeholder (used when sanitizing media URLs).
/// and shared media translation helpers).
pub fn replace_private_media_urls(value: &mut Value) -> usize {
    let mut replaced = 0usize;
    match value {
        Value::Object(map) => {
            let mut keys: Vec<String> = map.keys().cloned().collect();
            keys.sort();
            for key in keys {
                if key == "url" || key == "image_url" || key == "file_uri" || key == "fileUri"
                {
                    if let Some(s) = map.get(&key).and_then(|v| v.as_str()) {
                        if is_private_media_url(s) {
                            map.insert(
                                key,
                                Value::String(format!("[Remote Media: {}]", s.trim())),
                            );
                            replaced += 1;
                            continue;
                        }
                    }
                }
                if let Some(child) = map.get_mut(&key) {
                    replaced += replace_private_media_urls(child);
                }
            }
        }
        Value::Array(arr) => {
            for child in arr {
                replaced += replace_private_media_urls(child);
            }
        }
        _ => {}
    }
    replaced
}

fn sanitize_user_agent(raw: &str) -> String {
    let ua = raw.trim();
    if ua.is_empty() || ua.len() > 512 || ua.chars().any(|c| (c as u32) < 0x20 || c == '\x7f') {
        return String::new();
    }
    let lower = ua.to_lowercase();
    for banned in [
        "mozilla/",
        "applewebkit/",
        "chrome/",
        "safari/",
        "firefox/",
        "edg/",
        "webkit/",
        "trident/",
        "go-http-client",
        "lapwing",
        "wails",
    ] {
        if lower.contains(banned) {
            return String::new();
        }
    }
    ua.to_string()
}

fn sanitize_anthropic_beta(raw: &str) -> String {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() || token.chars().any(|c| c.is_whitespace() || (c as u32) < 0x20 || c == '\x7f') {
            continue;
        }
        if seen.iter().any(|s: &String| s == token) {
            continue;
        }
        seen.push(token.to_string());
        out.push(token);
    }
    let joined = out.join(",");
    if joined.len() > 1024 {
        String::new()
    } else {
        joined
    }
}

fn sanitize_opencode_session(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() || s.len() > 128 {
        return String::new();
    }
    if s.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')
    }) {
        s.to_string()
    } else {
        String::new()
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub fn forward_headers(client_headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(ua) = header_str(client_headers, "user-agent") {
        let s = sanitize_user_agent(ua);
        if !s.is_empty() {
            out.push(("User-Agent".to_string(), s));
        }
    }
    if let Some(beta) = header_str(client_headers, "anthropic-beta") {
        let s = sanitize_anthropic_beta(beta);
        if !s.is_empty() {
            out.push(("anthropic-beta".to_string(), s));
        }
    }
    if let Some(sess) = header_str(client_headers, "x-opencode-session") {
        let s = sanitize_opencode_session(sess);
        if !s.is_empty() {
            out.push(("x-opencode-session".to_string(), s));
        }
    }
    out
}

fn text_of_content(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|b| {
                b.get("text")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        b.get("content")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                    })
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn messages_from_value(body: &Value) -> Vec<Value> {
    body.get("messages")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default()
}

fn responses_input_text(body: &Value) -> String {
    match body.get("input") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|it| {
                if let Some(s) = it.as_str() {
                    s.to_string()
                } else {
                    let role = it.get("role").and_then(|v| v.as_str()).unwrap_or("user");
                    let content = it.get("content").map(text_of_content).unwrap_or_default();
                    if role == "assistant" {
                        format!("assistant: {content}")
                    } else {
                        content
                    }
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

fn extract_system_prompt(body: &Value) -> Option<String> {
    if let Some(Value::String(s)) = body.get("system") {
        if !s.trim().is_empty() {
            return Some(s.clone());
        }
    }
    if let Some(Value::Array(items)) = body.get("system") {
        let text = items
            .iter()
            .filter_map(|it| {
                it.as_str()
                    .map(|s| s.to_string())
                    .or_else(|| it.get("text").and_then(|v| v.as_str()).map(|s| s.to_string()))
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !text.trim().is_empty() {
            return Some(text);
        }
    }
    let msgs = messages_from_value(body);
    let sys: Vec<String> = msgs
        .iter()
        .filter(|m| m.get("role").and_then(|v| v.as_str()) == Some("system"))
        .map(|m| m.get("content").map(text_of_content).unwrap_or_default())
        .filter(|s| !s.trim().is_empty())
        .collect();
    if sys.is_empty() {
        None
    } else {
        Some(sys.join("\n"))
    }
}

fn simple_messages(body: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for m in messages_from_value(body) {
        let role = m
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("user")
            .to_string();
        if role == "system" {
            continue;
        }
        let role = if role == "assistant" { "assistant" } else { "user" };
        out.push((
            role.to_string(),
            m.get("content").map(text_of_content).unwrap_or_default(),
        ));
    }
    out
}

fn ensure_object(body: &Value) -> Result<Map<String, Value>, String> {
    body.as_object()
        .cloned()
        .ok_or_else(|| "request body must be a JSON object".to_string())
}

fn media_part_from_url(url: &str) -> Value {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("data:") {
        if let Some((header, data)) = rest.split_once(',') {
            let mime = header.split(';').next().unwrap_or("").trim();
            if !mime.is_empty() && !data.is_empty() {
                return json!({"inlineData": {"mimeType": mime, "data": data}});
            }
        }
    }
    // Remote URLs are never fetched by the adapter (SSRF guard); private
    // remote media becomes Go's `[Remote Media: <url>]` placeholder text.
    json!({"text": format!("[Remote Media: {trimmed}]")})
}

fn extract_image_url(block: &Value) -> Option<String> {
    if let Some(v) = block.get("image_url") {
        if let Some(s) = v.as_str() {
            return Some(s.to_string());
        }
        if let Some(s) = v.get("url").and_then(|x| x.as_str()) {
            return Some(s.to_string());
        }
    }
    for k in ["url", "file_url", "file_data"] {
        if let Some(s) = block.get(k).and_then(|x| x.as_str()) {
            return Some(s.to_string());
        }
    }
    None
}

fn gemini_parts_from_openai_content(content: &Value) -> Vec<Value> {
    let mut parts = Vec::new();
    match content {
        Value::String(s) => {
            if !s.trim().is_empty() {
                parts.push(json!({"text": s}));
            }
        }
        Value::Array(arr) => {
            for block in arr {
                if let Some(s) = block.as_str() {
                    if !s.trim().is_empty() {
                        parts.push(json!({"text": s}));
                    }
                    continue;
                }
                if let Some(audio) = block.get("input_audio") {
                    let data = audio.get("data").and_then(|v| v.as_str()).unwrap_or("");
                    let format = audio.get("format").and_then(|v| v.as_str()).unwrap_or("wav");
                    if !data.is_empty() {
                        parts.push(json!({"inlineData": {
                            "mimeType": format!("audio/{}", format.trim_start_matches("audio/")),
                            "data": data
                        }}));
                        continue;
                    }
                }
                let typ = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if typ == "image_url" || block.get("image_url").is_some() {
                    if let Some(url) = extract_image_url(block) {
                        parts.push(media_part_from_url(&url));
                        continue;
                    }
                }
                if let Some(text) = block
                    .get("text")
                    .or_else(|| block.get("input_text"))
                    .and_then(|v| v.as_str())
                {
                    if !text.trim().is_empty() {
                        parts.push(json!({"text": text}));
                    }
                }
            }
        }
        Value::Null => {}
        other => {
            let s = other.to_string();
            if !s.trim().is_empty() {
                parts.push(json!({"text": s}));
            }
        }
    }
    parts
}

fn gemini_function_declarations(body: &Value) -> Vec<Value> {
    let mut decls = Vec::new();
    let Some(tools) = body.get("tools").and_then(|v| v.as_array()) else {
        return decls;
    };
    for tool in tools {
        let typ = tool.get("type").and_then(|v| v.as_str()).unwrap_or("function");
        if typ != "function" {
            continue;
        }
        let fn_obj = tool.get("function").unwrap_or(tool);
        let Some(name) = fn_obj.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if name.trim().is_empty() {
            continue;
        }
        let mut decl = Map::new();
        decl.insert("name".into(), json!(name.trim()));
        if let Some(desc) = fn_obj.get("description").and_then(|v| v.as_str()) {
            if !desc.is_empty() {
                decl.insert("description".into(), json!(desc));
            }
        }
        if let Some(params) = fn_obj.get("parameters") {
            if params.is_object() {
                let empty_props = params
                    .get("properties")
                    .and_then(|v| v.as_object())
                    .map(|m| m.is_empty())
                    .unwrap_or(true);
                if !empty_props {
                    decl.insert("parameters".into(), params.clone());
                }
            }
        }
        decls.push(Value::Object(decl));
    }
    decls
}

pub(crate) fn build_gemini_body_from_chat(
    body: &Value,
    target_model: &str,
    strip_call_ids: bool,
    signatures: Option<&SignatureStore>,
    provider_name: &str,
) -> Result<Value, String> {
    let messages = messages_from_value(body);
    let effective_model = normalize_model_name(target_model);

    let mut system_texts: Vec<String> = Vec::new();
    let mut tool_msg_exists: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut tool_name_by_call_id: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for m in &messages {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
        if role == "system" || role == "developer" {
            let text = m.get("content").map(text_of_content).unwrap_or_default();
            if !text.trim().is_empty() {
                system_texts.push(text);
            }
        }
        if role == "tool" {
            if let Some(id) = m.get("tool_call_id").and_then(|v| v.as_str()) {
                if !id.is_empty() {
                    tool_msg_exists.insert(id.to_string());
                }
            }
        }
        if role == "assistant" {
            if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
                for tc in tcs {
                    let id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !id.is_empty() && !name.is_empty() {
                        tool_name_by_call_id.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
    }

    let mut kept: std::collections::HashMap<String, SignatureEntry> =
        std::collections::HashMap::new();
    for m in &messages {
        if m.get("role").and_then(|v| v.as_str()) != Some("assistant") {
            continue;
        }
        let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) else {
            continue;
        };
        for tc in tcs {
            let id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if id.is_empty() || !tool_msg_exists.contains(id) {
                continue;
            }
            let Some(store) = signatures else {
                continue;
            };
            let Some(entry) = store.recall(id) else {
                continue;
            };
            let provider_ok = entry.provider.is_empty()
                || provider_name.is_empty()
                || entry.provider.eq_ignore_ascii_case(provider_name);
            let model_ok = entry.model.is_empty()
                || effective_model.is_empty()
                || normalize_model_name(&entry.model) == effective_model;
            if provider_ok && model_ok && !entry.thought_signature.is_empty() {
                kept.insert(id.to_string(), entry);
            }
        }
    }

    let mut contents: Vec<Value> = Vec::new();
    for m in &messages {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        match role {
            "system" | "developer" => continue,
            "tool" => {
                let cid = m.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
                let content = m.get("content").map(text_of_content).unwrap_or_default();
                let fallback_name = tool_name_by_call_id
                    .get(cid)
                    .cloned()
                    .unwrap_or_else(|| "tool_call".to_string());
                if let Some(entry) = kept.get(cid) {
                    let name = if entry.fn_name.is_empty() {
                        fallback_name
                    } else {
                        entry.fn_name.clone()
                    };
                    let mut fr = Map::new();
                    if !strip_call_ids && !entry.fn_id.is_empty() {
                        fr.insert("id".into(), json!(entry.fn_id));
                    }
                    fr.insert("name".into(), json!(name));
                    fr.insert("response".into(), json!({"result": content}));
                    contents.push(json!({
                        "role": "user",
                        "parts": [{"functionResponse": Value::Object(fr)}]
                    }));
                } else {
                    let summary = format!(
                        "Earlier turn summary: the {fallback_name} tool returned:\n{content}"
                    );
                    contents.push(json!({"role": "user", "parts": [{"text": summary}]}));
                }
            }
            "assistant" => {
                let mut parts =
                    gemini_parts_from_openai_content(m.get("content").unwrap_or(&Value::Null));
                if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_array()) {
                    for tc in tcs {
                        let cid = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let fn_obj = tc.get("function");
                        let raw_name = fn_obj
                            .and_then(|f| f.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool_call");
                        let args_raw = fn_obj
                            .and_then(|f| f.get("arguments"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if let Some(entry) = kept.get(cid) {
                            let fn_name = if entry.fn_name.is_empty() {
                                raw_name.to_string()
                            } else {
                                entry.fn_name.clone()
                            };
                            let args: Value = serde_json::from_str(args_raw)
                                .ok()
                                .filter(|v: &Value| v.is_object())
                                .unwrap_or_else(|| json!({}));
                            let mut fc = Map::new();
                            if !strip_call_ids && !entry.fn_id.is_empty() {
                                fc.insert("id".into(), json!(entry.fn_id));
                            }
                            fc.insert("name".into(), json!(fn_name));
                            fc.insert("args".into(), args);
                            parts.push(json!({
                                "thoughtSignature": entry.thought_signature,
                                "functionCall": Value::Object(fc)
                            }));
                        } else {
                            parts.push(json!({
                                "text": format!(
                                    "Earlier turn summary: invoked the {raw_name} tool with input {args_raw}."
                                )
                            }));
                        }
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            _ => {
                let parts =
                    gemini_parts_from_openai_content(m.get("content").unwrap_or(&Value::Null));
                if !parts.is_empty() {
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
        }
    }
    if contents.is_empty() {
        contents.push(json!({"role": "user", "parts": [{"text": "Hello"}]}));
    }

    let mut out = Map::new();
    out.insert("contents".into(), Value::Array(contents));
    if !system_texts.is_empty() {
        let parts: Vec<Value> = system_texts.iter().map(|t| json!({"text": t})).collect();
        out.insert("systemInstruction".into(), json!({"parts": parts}));
    }
    let decls = gemini_function_declarations(body);
    if !decls.is_empty() {
        out.insert("tools".into(), json!([{"functionDeclarations": decls}]));
    }
    let mut gen = Map::new();
    for src in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
        if let Some(v) = body.get(src).and_then(|x| x.as_i64()) {
            if v > 0 {
                gen.insert("maxOutputTokens".into(), json!(v));
                break;
            }
        }
    }
    if let Some(v) = body.get("temperature") {
        if v.is_number() {
            gen.insert("temperature".into(), v.clone());
        }
    }
    if let Some(v) = body.get("top_p") {
        if v.is_number() {
            gen.insert("topP".into(), v.clone());
        }
    }
    if let Some(stop) = body.get("stop") {
        let seqs: Vec<Value> = match stop {
            Value::String(s) if !s.is_empty() => vec![json!(s)],
            Value::Array(arr) => arr.clone(),
            _ => Vec::new(),
        };
        if !seqs.is_empty() {
            gen.insert("stopSequences".into(), Value::Array(seqs));
        }
    }
    if !gen.is_empty() {
        out.insert("generationConfig".into(), Value::Object(gen));
    }
    Ok(Value::Object(out))
}

fn gemini_contents_to_chat_messages(body: &Value) -> Vec<Value> {
    let mut msgs = Vec::new();
    if let Some(sys) = body.get("systemInstruction").or_else(|| body.get("system_instruction")) {
        let mut text = String::new();
        if let Some(parts) = sys.get("parts").and_then(|v| v.as_array()) {
            for p in parts {
                if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                    text.push_str(t);
                }
            }
        }
        if !text.trim().is_empty() {
            msgs.push(json!({"role": "system", "content": text}));
        }
    }
    if let Some(contents) = body.get("contents").and_then(|v| v.as_array()) {
        for c in contents {
            let role = match c.get("role").and_then(|v| v.as_str()).unwrap_or("user") {
                "model" | "assistant" => "assistant",
                _ => "user",
            };
            let mut text = String::new();
            if let Some(parts) = c.get("parts").and_then(|v| v.as_array()) {
                for p in parts {
                    if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(t);
                    }
                }
            }
            if !text.trim().is_empty() {
                msgs.push(json!({"role": role, "content": text}));
            }
        }
    }
    msgs
}

fn build_gemini_body_from_responses(
    body: &Value,
    target_model: &str,
    strip_call_ids: bool,
    signatures: Option<&SignatureStore>,
    provider_name: &str,
) -> Result<Value, String> {
    let mut msgs: Vec<Value> = Vec::new();
    if let Some(sys) = extract_system_prompt(body) {
        msgs.push(json!({"role": "system", "content": sys}));
    }
    msgs.push(json!({"role": "user", "content": responses_input_text(body)}));
    let synth = json!({"messages": msgs});
    build_gemini_body_from_chat(&synth, target_model, strip_call_ids, signatures, provider_name)
}

fn build_gemini_body_from_messages(
    body: &Value,
    target_model: &str,
    strip_call_ids: bool,
    signatures: Option<&SignatureStore>,
    provider_name: &str,
) -> Result<Value, String> {
    let mut msgs: Vec<Value> = Vec::new();
    if let Some(sys) = extract_system_prompt(body) {
        msgs.push(json!({"role": "system", "content": sys}));
    }
    for (role, content) in simple_messages(body) {
        msgs.push(json!({"role": role, "content": content}));
    }
    let synth = json!({"messages": msgs});
    build_gemini_body_from_chat(&synth, target_model, strip_call_ids, signatures, provider_name)
}

fn convert_inbound_to_upstream(
    inbound: Protocol,
    kind: UpstreamKind,
    provider: &ProviderEntry,
    snap: &CatalogSnapshot,
    target_model: &str,
    inbound_body: &Value,
    signatures: Option<&SignatureStore>,
) -> Result<(Value, bool), String> {
    let mut obj = ensure_object(inbound_body)?;
    let stream = inbound_body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    obj.insert("model".to_string(), Value::String(target_model.to_string()));
    let provider_name = snap.provider_name(provider);
    let mut out = match (inbound, kind) {
        (Protocol::Chat, UpstreamKind::OpenAiChat)
        | (Protocol::Responses, UpstreamKind::OpenAiResponses)
        | (Protocol::Messages, UpstreamKind::Anthropic) => Value::Object(obj),
        (Protocol::Chat, UpstreamKind::Anthropic) => {
            let mut m = Map::new();
            m.insert("model".into(), json!(target_model));
            let max_tokens = obj
                .get("max_tokens")
                .cloned()
                .unwrap_or_else(|| json!(4096));
            m.insert("max_tokens".into(), max_tokens);
            if let Some(sys) = extract_system_prompt(inbound_body) {
                m.insert("system".into(), json!(sys));
            }
            let msgs: Vec<Value> = simple_messages(inbound_body)
                .into_iter()
                .map(|(role, content)| json!({"role": role, "content": content}))
                .collect();
            m.insert("messages".into(), Value::Array(msgs));
            if stream {
                m.insert("stream".into(), json!(true));
            }
            if let Some(t) = obj.get("temperature") {
                m.insert("temperature".into(), t.clone());
            }
            Value::Object(m)
        }
        (Protocol::Chat, UpstreamKind::OpenAiResponses) => {
            let mut m = Map::new();
            m.insert("model".into(), json!(target_model));
            m.insert("input".into(), json!(responses_input_from_chat(inbound_body)));
            if stream {
                m.insert("stream".into(), json!(true));
            }
            Value::Object(m)
        }
        (Protocol::Responses, UpstreamKind::OpenAiChat) => {
            let mut m = Map::new();
            m.insert("model".into(), json!(target_model));
            let mut msgs: Vec<Value> = Vec::new();
            if let Some(sys) = extract_system_prompt(inbound_body) {
                msgs.push(json!({"role": "system", "content": sys}));
            }
            msgs.push(json!({"role": "user", "content": responses_input_text(inbound_body)}));
            m.insert("messages".into(), Value::Array(msgs));
            if let Some(mt) = obj.get("max_output_tokens") {
                m.insert("max_tokens".into(), mt.clone());
            }
            if stream {
                m.insert("stream".into(), json!(true));
            }
            Value::Object(m)
        }
        (Protocol::Responses, UpstreamKind::Anthropic) => {
            let mut m = Map::new();
            m.insert("model".into(), json!(target_model));
            m.insert(
                "max_tokens".into(),
                obj.get("max_output_tokens").cloned().unwrap_or_else(|| json!(4096)),
            );
            if let Some(sys) = extract_system_prompt(inbound_body) {
                m.insert("system".into(), json!(sys));
            }
            m.insert(
                "messages".into(),
                json!([{"role": "user", "content": responses_input_text(inbound_body)}]),
            );
            if stream {
                m.insert("stream".into(), json!(true));
            }
            Value::Object(m)
        }
        (Protocol::Messages, UpstreamKind::OpenAiChat) => {
            let mut m = Map::new();
            m.insert("model".into(), json!(target_model));
            let mut msgs: Vec<Value> = Vec::new();
            if let Some(sys) = extract_system_prompt(inbound_body) {
                msgs.push(json!({"role": "system", "content": sys}));
            }
            for (role, content) in simple_messages(inbound_body) {
                msgs.push(json!({"role": role, "content": content}));
            }
            m.insert("messages".into(), Value::Array(msgs));
            if let Some(mt) = obj.get("max_tokens") {
                m.insert("max_tokens".into(), mt.clone());
            }
            if stream {
                m.insert("stream".into(), json!(true));
            }
            Value::Object(m)
        }
        (Protocol::Messages, UpstreamKind::OpenAiResponses) => {
            let mut m = Map::new();
            m.insert("model".into(), json!(target_model));
            let text = simple_messages(inbound_body)
                .into_iter()
                .map(|(r, c)| if r == "assistant" { format!("assistant: {c}") } else { c })
                .collect::<Vec<_>>()
                .join("\n");
            m.insert("input".into(), json!(text));
            if stream {
                m.insert("stream".into(), json!(true));
            }
            Value::Object(m)
        }
        (Protocol::Gemini, UpstreamKind::GeminiStudio)
        | (Protocol::Gemini, UpstreamKind::GeminiVertex) => {
            let mut m = obj;
            m.remove("model");
            m.remove("stream");
            let mut v = Value::Object(m);
            replace_private_media_urls(&mut v);
            v
        }
        (Protocol::Chat, UpstreamKind::GeminiStudio)
        | (Protocol::Chat, UpstreamKind::GeminiVertex) => {
            build_gemini_body_from_chat(
                inbound_body,
                target_model,
                kind == UpstreamKind::GeminiVertex,
                signatures,
                provider_name,
            )?
        }
        (Protocol::Responses, UpstreamKind::GeminiStudio)
        | (Protocol::Responses, UpstreamKind::GeminiVertex) => {
            build_gemini_body_from_responses(
                inbound_body,
                target_model,
                kind == UpstreamKind::GeminiVertex,
                signatures,
                provider_name,
            )?
        }
        (Protocol::Messages, UpstreamKind::GeminiStudio)
        | (Protocol::Messages, UpstreamKind::GeminiVertex) => {
            build_gemini_body_from_messages(
                inbound_body,
                target_model,
                kind == UpstreamKind::GeminiVertex,
                signatures,
                provider_name,
            )?
        }
        (Protocol::Gemini, UpstreamKind::OpenAiChat) => {
            let mut m = Map::new();
            m.insert("model".into(), json!(target_model));
            m.insert(
                "messages".into(),
                Value::Array(gemini_contents_to_chat_messages(inbound_body)),
            );
            if stream {
                m.insert("stream".into(), json!(true));
            }
            Value::Object(m)
        }
        (Protocol::Gemini, UpstreamKind::OpenAiResponses) => {
            let text = gemini_contents_to_chat_messages(inbound_body)
                .iter()
                .map(|m| {
                    let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
                    let content = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
                    if role == "assistant" {
                        format!("assistant: {content}")
                    } else {
                        content.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut m = Map::new();
            m.insert("model".into(), json!(target_model));
            m.insert("input".into(), json!(text));
            if stream {
                m.insert("stream".into(), json!(true));
            }
            Value::Object(m)
        }
        (Protocol::Gemini, UpstreamKind::Anthropic) => {
            let mut m = Map::new();
            m.insert("model".into(), json!(target_model));
            m.insert("max_tokens".into(), json!(4096));
            let msgs = gemini_contents_to_chat_messages(inbound_body);
            let sys: Vec<&str> = msgs
                .iter()
                .filter(|x| x.get("role").and_then(|v| v.as_str()) == Some("system"))
                .filter_map(|x| x.get("content").and_then(|v| v.as_str()))
                .collect();
            if !sys.is_empty() {
                m.insert("system".into(), json!(sys.join("\n")));
            }
            let chat_msgs: Vec<Value> = msgs
                .into_iter()
                .filter(|x| x.get("role").and_then(|v| v.as_str()) != Some("system"))
                .collect();
            m.insert("messages".into(), Value::Array(chat_msgs));
            if stream {
                m.insert("stream".into(), json!(true));
            }
            Value::Object(m)
        }
        (_, UpstreamKind::Unsupported) => {
            let typ = snap.arena_str(provider.provider_type);
            return Err(format!(
                "provider type [{typ}] is not supported by the adapter"
            ));
        }
    };

    // Merge provider custom_body last (custom wins).
    if !provider.custom_body.is_empty() {
        let Some(map) = out.as_object_mut() else {
            return Err("custom request body requires a JSON object payload".to_string());
        };
        for (k_ref, v_ref) in &provider.custom_body {
            let key = snap.arena_str(*k_ref);
            let raw = snap.arena_str(*v_ref);
            if key.trim().is_empty() {
                continue;
            }
            let parsed: Value = serde_json::from_str(raw)
                .map_err(|_| "invalid custom body value".to_string())?;
            map.insert(key.to_string(), parsed);
        }
    }
    Ok((out, stream))
}

fn responses_input_from_chat(body: &Value) -> String {
    let mut parts = Vec::new();
    for m in messages_from_value(body) {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let content = m.get("content").map(text_of_content).unwrap_or_default();
        if role == "assistant" {
            parts.push(format!("assistant: {content}"));
        } else if role == "system" {
            parts.push(format!("system: {content}"));
        } else {
            parts.push(content);
        }
    }
    parts.join("\n")
}

/// Build the outbound URL, headers and JSON body for one candidate.
pub struct PreparedRequest {
    pub url: String,
    pub kind: UpstreamKind,
    pub stream: bool,
    pub body: Value,
    pub headers: Vec<(String, String)>,
}

pub fn prepare_request(
    snap: &CatalogSnapshot,
    provider: &ProviderEntry,
    target_model: &str,
    inbound: Protocol,
    inbound_body: &Value,
    client_headers: &HeaderMap,
    signatures: Option<&SignatureStore>,
) -> Result<PreparedRequest, String> {
    prepare_request_with_token(
        snap, provider, target_model, inbound, inbound_body, client_headers, signatures, None,
    )
}

pub fn prepare_request_with_token(
    snap: &CatalogSnapshot,
    provider: &ProviderEntry,
    target_model: &str,
    inbound: Protocol,
    inbound_body: &Value,
    client_headers: &HeaderMap,
    signatures: Option<&SignatureStore>,
    oauth_token: Option<&str>,
) -> Result<PreparedRequest, String> {
    let provider_type = snap.arena_str(provider.provider_type);
    let kind = upstream_kind(provider_type);
    let base_url = snap.arena_str(provider.base_url);
    let api_key = snap.arena_str(provider.api_key).trim();
    let stream_hint = inbound_body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let url = match kind {
        UpstreamKind::OpenAiChat => resolve_chat_url(base_url),
        UpstreamKind::OpenAiResponses => resolve_responses_url(base_url),
        UpstreamKind::Anthropic => resolve_messages_url(base_url),
        UpstreamKind::GeminiStudio => {
            resolve_gemini_studio_url(base_url, target_model, stream_hint, api_key)
        }
        UpstreamKind::GeminiVertex => {
            let creds = snap.arena_str(provider.credentials_json).trim();
            if api_key.is_empty() && !creds.is_empty() && oauth_token.is_none() {
                return Err("Vertex credentials_json OAuth token was not provided".to_string());
            }
            let key_for_url = if api_key.is_empty() { "" } else { api_key };
            resolve_gemini_vertex_url(
                base_url,
                snap.arena_str(provider.project_id),
                snap.arena_str(provider.location),
                target_model,
                stream_hint,
                key_for_url,
            )
        }
        UpstreamKind::Unsupported => {
            return Err(format!(
                "provider type [{provider_type}] is not supported by the adapter"
            ))
        }
    };
    validate_upstream_url(&url)?;

    let (mut body, stream) = convert_inbound_to_upstream(
        inbound,
        kind,
        provider,
        snap,
        target_model,
        inbound_body,
        signatures,
    )?;

    // v0.1.19 c056000: strip inbound `reasoning_content` for Groq hosts to
    // avoid HTTP 400 on multi-turn tool calls.
    if kind == UpstreamKind::OpenAiChat && is_groq_host(base_url) {
        if let Some(msgs) = body.get_mut("messages").and_then(|v| v.as_array_mut()) {
            for m in msgs.iter_mut() {
                if let Some(obj) = m.as_object_mut() {
                    obj.remove("reasoning_content");
                }
            }
        }
    }

    let mut headers: Vec<(String, String)> = Vec::new();
    headers.push(("Content-Type".into(), "application/json".into()));
    if inbound == Protocol::Messages {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    if stream {
        headers.push(("Accept".into(), "text/event-stream".into()));
    }
    match kind {
        UpstreamKind::Anthropic => {
            if !api_key.is_empty() {
                headers.push(("x-api-key".into(), api_key.to_string()));
            }
        }
        UpstreamKind::GeminiStudio => {
            // API key travels in the query string; no Authorization header.
        }
        UpstreamKind::GeminiVertex => {
            headers.push((
                "x-goog-api-client".into(),
                "vertex-agent-studio-getcode/1".into(),
            ));
            if api_key.is_empty() {
                if let Some(tok) = oauth_token {
                    if !tok.is_empty() {
                        headers.push(("Authorization".into(), format!("Bearer {tok}")));
                    }
                }
            }
        }
        _ => {
            if !api_key.is_empty() {
                headers.push(("Authorization".into(), format!("Bearer {api_key}")));
            }
        }
    }
    // Forward sanitized allowlisted client headers.
    for (k, v) in forward_headers(client_headers) {
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case(&k));
        headers.push((k, v));
    }
    // Provider custom headers last (validated; invalid skipped).
    for (k_ref, v_ref) in &provider.custom_headers {
        let name = snap.arena_str(*k_ref);
        let value = snap.arena_str(*v_ref);
        if crate::device_config::validate_custom_header(name, value).is_err() {
            continue;
        }
        headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        headers.push((name.to_string(), value.to_string()));
    }

    Ok(PreparedRequest {
        url,
        kind,
        stream,
        body,
        headers,
    })
}

pub fn apply_headers(
    builder: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> Result<reqwest::RequestBuilder, String> {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| e.to_string())?;
        let val = HeaderValue::from_str(v).map_err(|e| e.to_string())?;
        map.insert(name, val);
    }
    Ok(builder.headers(map))
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Usage {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cached_tokens: i64,
    pub reasoning_tokens: i64,
}

fn i64_field(v: &Value, path: &[&str]) -> i64 {
    let mut cur = v;
    for p in path {
        match cur.get(*p) {
            Some(next) => cur = next,
            None => return 0,
        }
    }
    cur.as_i64().unwrap_or(0)
}

pub fn extract_usage(kind: UpstreamKind, json: &Value) -> Usage {
    match kind {
        UpstreamKind::OpenAiChat => Usage {
            prompt_tokens: i64_field(json, &["usage", "prompt_tokens"]),
            completion_tokens: i64_field(json, &["usage", "completion_tokens"]),
            cached_tokens: i64_field(json, &["usage", "prompt_tokens_details", "cached_tokens"]),
            reasoning_tokens: i64_field(
                json,
                &["usage", "completion_tokens_details", "reasoning_tokens"],
            ),
        },
        UpstreamKind::OpenAiResponses => Usage {
            prompt_tokens: i64_field(json, &["usage", "input_tokens"]),
            completion_tokens: i64_field(json, &["usage", "output_tokens"]),
            cached_tokens: i64_field(json, &["usage", "input_tokens_details", "cached_tokens"]),
            reasoning_tokens: i64_field(
                json,
                &["usage", "output_tokens_details", "reasoning_tokens"],
            ),
        },
        UpstreamKind::Anthropic => {
            let raw_in = i64_field(json, &["usage", "input_tokens"]);
            let cached = i64_field(json, &["usage", "cache_read_input_tokens"]);
            let cache_create = i64_field(json, &["usage", "cache_creation_input_tokens"]);
            Usage {
                prompt_tokens: raw_in + cached + cache_create,
                completion_tokens: i64_field(json, &["usage", "output_tokens"]),
                cached_tokens: cached,
                reasoning_tokens: 0,
            }
        }
        UpstreamKind::GeminiStudio | UpstreamKind::GeminiVertex => {
            let prompt = i64_field(json, &["usageMetadata", "promptTokenCount"]);
            let candidates = i64_field(json, &["usageMetadata", "candidatesTokenCount"]);
            let thoughts = i64_field(json, &["usageMetadata", "thoughtsTokenCount"]);
            let cached = i64_field(json, &["usageMetadata", "cachedContentTokenCount"]);
            Usage {
                prompt_tokens: prompt,
                completion_tokens: candidates + thoughts,
                cached_tokens: cached,
                reasoning_tokens: thoughts,
            }
        }
        UpstreamKind::Unsupported => Usage::default(),
    }
}

/// Parse usage from a buffered SSE stream (last `data:` JSON with usage).
pub fn extract_stream_usage(kind: UpstreamKind, bytes: &[u8]) -> Usage {
    let text = String::from_utf8_lossy(bytes);
    let mut usage = Usage::default();
    for line in text.lines() {
        let line = line.trim();
        let Some(payload) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(payload) {
            let u = extract_usage(kind, &v);
            if u.prompt_tokens > 0 || u.completion_tokens > 0 {
                usage = u;
            }
        }
    }
    usage
}

pub fn usage_prompt_tokens(body: &Value) -> i64 {
    // Rough character/4 estimate for local count_tokens.
    fn walk(v: &Value, n: &mut usize) {
        match v {
            Value::String(s) => *n += s.len(),
            Value::Array(a) => {
                for x in a {
                    walk(x, n);
                }
            }
            Value::Object(m) => {
                for (k, x) in m {
                    if matches!(
                        k.as_str(),
                        "messages" | "input" | "system" | "content" | "text" | "tools" | "contents"
                    ) {
                        walk(x, n);
                    }
                }
            }
            _ => {}
        }
    }
    let mut bytes = 0usize;
    walk(body, &mut bytes);
    ((bytes / 4).max(1)) as i64
}

fn chat_text_from_upstream(json: &Value) -> String {
    json.get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .to_string()
}

fn responses_text_from_upstream(json: &Value) -> String {
    let mut text = String::new();
    if let Some(output) = json.get("output").and_then(|v| v.as_array()) {
        for item in output {
            if let Some(content) = item.get("content").and_then(|v| v.as_array()) {
                for c in content {
                    if let Some(t) = c.get("text").and_then(|v| v.as_str()) {
                        text.push_str(t);
                    }
                }
            }
        }
    }
    text
}

fn anthropic_text_from_upstream(json: &Value) -> String {
    let mut text = String::new();
    if let Some(content) = json.get("content").and_then(|v| v.as_array()) {
        for b in content {
            if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                text.push_str(t);
            }
        }
    }
    text
}

fn gemini_text_from_upstream(json: &Value) -> String {
    let mut text = String::new();
    if let Some(parts) = json
        .get("candidates")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for p in parts {
            if p.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                text.push_str(t);
            }
        }
    }
    text
}

fn upstream_text(kind: UpstreamKind, json: &Value) -> String {
    match kind {
        UpstreamKind::OpenAiChat => chat_text_from_upstream(json),
        UpstreamKind::OpenAiResponses => responses_text_from_upstream(json),
        UpstreamKind::Anthropic => anthropic_text_from_upstream(json),
        UpstreamKind::GeminiStudio | UpstreamKind::GeminiVertex => {
            gemini_text_from_upstream(json)
        }
        UpstreamKind::Unsupported => String::new(),
    }
}

pub fn same_protocol(inbound: Protocol, upstream: UpstreamKind) -> bool {
    matches!(
        (inbound, upstream),
        (Protocol::Chat, UpstreamKind::OpenAiChat)
            | (Protocol::Responses, UpstreamKind::OpenAiResponses)
            | (Protocol::Messages, UpstreamKind::Anthropic)
    ) || (inbound == Protocol::Gemini && upstream.is_gemini())
}

#[derive(Clone, Copy)]
pub struct ResponseContext<'a> {
    pub signatures: Option<&'a SignatureStore>,
    pub provider: &'a str,
    pub model: &'a str,
}

fn gemini_finish_reason(raw: &str) -> String {
    match raw.trim().to_uppercase().as_str() {
        "" | "STOP" | "FINISH_REASON_UNSPECIFIED" => "stop".to_string(),
        "MAX_TOKENS" | "CONTINUATION" => "max_tokens".to_string(),
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
        | "IMAGE_SAFETY" => "content_filter".to_string(),
        other => other.to_lowercase(),
    }
}

fn parse_gemini_parts(
    json: &Value,
    ctx: Option<&ResponseContext<'_>>,
) -> (String, String, Vec<Value>, String) {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut finish_reason = "stop".to_string();
    let Some(cand) = json
        .get("candidates")
        .and_then(|c| c.as_array())
        .and_then(|c| c.get(0))
    else {
        return (text, reasoning, tool_calls, finish_reason);
    };
    if let Some(fr) = cand.get("finishReason").and_then(|v| v.as_str()) {
        finish_reason = gemini_finish_reason(fr);
    }
    if let Some(parts) = cand
        .get("content")
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for p in parts {
            let thought = p.get("thought").and_then(|v| v.as_bool()).unwrap_or(false);
            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                if thought {
                    reasoning.push_str(t);
                } else {
                    text.push_str(t);
                }
            }
            if let Some(fc) = p.get("functionCall").and_then(|v| v.as_object()) {
                let name = fc
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool_call")
                    .to_string();
                let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                let args_str = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
                let call_id = next_call_id();
                let sig = p
                    .get("thoughtSignature")
                    .and_then(|v| v.as_str())
                    .or_else(|| p.get("thought_signature").and_then(|v| v.as_str()))
                    .unwrap_or("");
                let fn_id = fc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(ctx) = ctx {
                    if let Some(store) = ctx.signatures {
                        store.remember(&call_id, sig, &name, fn_id, ctx.provider, ctx.model);
                    }
                }
                tool_calls.push(json!({
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": args_str}
                }));
            }
        }
    }
    if !tool_calls.is_empty() && finish_reason == "stop" {
        finish_reason = "tool_calls".to_string();
    }
    (text, reasoning, tool_calls, finish_reason)
}

fn gemini_converted_response(text: &str, usage: Usage, model: &str) -> Value {
    let candidates = usage
        .completion_tokens
        .saturating_sub(usage.reasoning_tokens)
        .max(0);
    let mut um = serde_json::Map::new();
    um.insert("promptTokenCount".into(), json!(usage.prompt_tokens));
    um.insert("candidatesTokenCount".into(), json!(candidates));
    um.insert("totalTokenCount".into(), json!(usage.prompt_tokens + usage.completion_tokens));
    if usage.cached_tokens > 0 {
        um.insert("cachedContentTokenCount".into(), json!(usage.cached_tokens));
    }
    if usage.reasoning_tokens > 0 {
        um.insert("thoughtsTokenCount".into(), json!(usage.reasoning_tokens));
    }
    json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": text}]},
            "finishReason": "STOP",
            "index": 0
        }],
        "usageMetadata": Value::Object(um),
        "modelVersion": model
    })
}

static RESP_ITEM_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn next_response_item_id(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = RESP_ITEM_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}_{nanos}_{seq}")
}

fn build_chat_response(
    id: Value,
    created: i64,
    model: &str,
    provider: &str,
    message: Value,
    finish_reason: &str,
    usage: Usage,
) -> Value {
    json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "provider": provider,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason
        }],
        "usage": {
            "prompt_tokens": usage.prompt_tokens,
            "completion_tokens": usage.completion_tokens,
            "total_tokens": usage.prompt_tokens + usage.completion_tokens,
            "prompt_tokens_details": {"cached_tokens": usage.cached_tokens},
            "completion_tokens_details": {"reasoning_tokens": usage.reasoning_tokens}
        }
    })
}

fn build_responses_response(
    id: Value,
    created_at: i64,
    model: &str,
    text: &str,
    usage: Usage,
) -> Value {
    json!({
        "id": id,
        "object": "response",
        "created_at": created_at,
        "status": "completed",
        "model": model,
        "output": [{
            "id": next_response_item_id("msg"),
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]
        }],
        "usage": {
            "input_tokens": usage.prompt_tokens,
            "output_tokens": usage.completion_tokens,
            "total_tokens": usage.prompt_tokens + usage.completion_tokens,
            "input_tokens_details": {"cached_tokens": usage.cached_tokens},
            "output_tokens_details": {"reasoning_tokens": usage.reasoning_tokens}
        }
    })
}

fn build_messages_response(id: Value, model: &str, text: &str, usage: Usage) -> Value {
    let uncached_input = usage.prompt_tokens.saturating_sub(usage.cached_tokens).max(0);
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {
            "input_tokens": uncached_input,
            "output_tokens": usage.completion_tokens,
            "cache_read_input_tokens": usage.cached_tokens
        }
    })
}

/// Convert an upstream JSON response into the inbound protocol's shape.
/// Same-protocol responses are returned untouched when `ctx` is `None`.
pub fn convert_response(
    upstream: UpstreamKind,
    inbound: Protocol,
    upstream_json: &Value,
) -> Value {
    convert_response_with_ctx(upstream, inbound, upstream_json, None)
}

pub fn convert_response_with_ctx(
    upstream: UpstreamKind,
    inbound: Protocol,
    upstream_json: &Value,
    ctx: Option<&ResponseContext<'_>>,
) -> Value {
    if upstream == UpstreamKind::Unsupported {
        return upstream_json.clone();
    }
    let now = unix_now_secs();
    if same_protocol(inbound, upstream) {
        let Some(ctx) = ctx else {
            return upstream_json.clone();
        };
        let mut out = upstream_json.clone();
        if let Some(obj) = out.as_object_mut() {
            let model_override = (!ctx.model.is_empty()).then_some(ctx.model);
            match inbound {
                Protocol::Chat => {
                    if !obj.contains_key("created") {
                        obj.insert("created".into(), json!(now));
                    }
                    if !ctx.provider.is_empty() && !obj.contains_key("provider") {
                        obj.insert("provider".into(), json!(ctx.provider));
                    }
                    if let Some(m) = model_override {
                        obj.insert("model".into(), json!(m));
                    }
                }
                Protocol::Responses => {
                    if !obj.contains_key("created_at") {
                        obj.insert("created_at".into(), json!(now));
                    }
                    if let Some(m) = model_override {
                        obj.insert("model".into(), json!(m));
                    }
                    if let Some(outputs) = obj.get_mut("output").and_then(|v| v.as_array_mut()) {
                        for item in outputs.iter_mut() {
                            if let Some(item_obj) = item.as_object_mut() {
                                let missing_id = item_obj
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.is_empty())
                                    .unwrap_or(true);
                                if missing_id {
                                    let prefix =
                                        match item_obj.get("type").and_then(|v| v.as_str()) {
                                            Some("reasoning") => "rs",
                                            Some("function_call") => "fc",
                                            Some("custom_tool_call") => "ctc",
                                            _ => "msg",
                                        };
                                    item_obj
                                        .insert("id".into(), json!(next_response_item_id(prefix)));
                                }
                            }
                        }
                    }
                }
                Protocol::Messages => {
                    if let Some(m) = model_override {
                        obj.insert("model".into(), json!(m));
                    }
                    if let Some(u) = obj.get_mut("usage").and_then(|v| v.as_object_mut()) {
                        if u.get("cache_creation_input_tokens").and_then(|v| v.as_i64()) == Some(0)
                        {
                            u.remove("cache_creation_input_tokens");
                        }
                    }
                }
                Protocol::Gemini => {}
            }
        }
        return out;
    }

    let usage = extract_usage(upstream, upstream_json);
    let model = ctx
        .map(|c| c.model)
        .filter(|s| !s.is_empty())
        .or_else(|| upstream_json.get("model").and_then(|v| v.as_str()))
        .unwrap_or("");
    let provider = ctx.map(|c| c.provider).unwrap_or("");
    let created = upstream_json
        .get("created")
        .and_then(|v| v.as_i64())
        .or_else(|| upstream_json.get("created_at").and_then(|v| v.as_i64()))
        .unwrap_or(now);

    if upstream.is_gemini() {
        let (text, _reasoning, tool_calls, finish_reason) =
            parse_gemini_parts(upstream_json, ctx);
        return match inbound {
            Protocol::Chat => {
                let mut message = Map::new();
                message.insert("role".into(), json!("assistant"));
                message.insert("content".into(), json!(text));
                if !tool_calls.is_empty() {
                    message.insert("tool_calls".into(), Value::Array(tool_calls));
                }
                let id = upstream_json
                    .get("id")
                    .cloned()
                    .unwrap_or_else(|| json!("chatcmpl-converted"));
                build_chat_response(
                    id,
                    created,
                    model,
                    provider,
                    Value::Object(message),
                    &finish_reason,
                    usage,
                )
            }
            Protocol::Responses => {
                build_responses_response(json!("resp-converted"), created, model, &text, usage)
            }
            Protocol::Messages => {
                build_messages_response(json!("msg-converted"), model, &text, usage)
            }
            Protocol::Gemini => upstream_json.clone(),
        };
    }

    let text = upstream_text(upstream, upstream_json);
    if inbound == Protocol::Gemini {
        return gemini_converted_response(&text, usage, model);
    }
    match inbound {
        Protocol::Chat => {
            let id = upstream_json
                .get("id")
                .cloned()
                .unwrap_or_else(|| json!("chatcmpl-converted"));
            build_chat_response(
                id,
                created,
                model,
                provider,
                json!({"role": "assistant", "content": text}),
                "stop",
                usage,
            )
        }
        Protocol::Responses => {
            let id = upstream_json
                .get("id")
                .cloned()
                .unwrap_or_else(|| json!("resp-converted"));
            build_responses_response(id, created, model, &text, usage)
        }
        Protocol::Messages => {
            let id = upstream_json
                .get("id")
                .cloned()
                .unwrap_or_else(|| json!("msg-converted"));
            build_messages_response(id, model, &text, usage)
        }
        Protocol::Gemini => unreachable!(),
    }
}

/// Minimal upstream error shape. `retryable` drives router failover.
#[derive(Debug, Clone)]
pub struct AdapterError {
    pub status: u16,
    pub message: String,
    pub outcome: String,
    pub retryable: bool,
}

/// v0.1.19 c056000: match Groq hosts (`api.groq.com` / `*.groq.com`) so
/// inbound `reasoning_content` is stripped before multi-turn tool calls.
pub fn is_groq_host(base_url: &str) -> bool {
    let trimmed = base_url.trim();
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = after_scheme
        .split(&['/', '?', '#'][..])
        .next()
        .unwrap_or("");
    let host = if authority.starts_with('[') {
        authority.split(']').next().unwrap_or(authority)
    } else {
        authority.split(':').next().unwrap_or(authority)
    }
    .to_ascii_lowercase();
    host == "api.groq.com" || host.ends_with(".groq.com")
}

/// Exact mirror of Go's `isNonRetryableClientError` (internal/router/router.go:934).
pub fn is_non_retryable_client_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("blocked prompt")
        || lower.contains("content_filter")
        || lower.contains("context_length")
        || lower.contains("exceeds the maximum")
        || lower.contains("too many tokens")
        || lower.contains("token count exceeds")
}

/// Go `isPaymentOrAccountQuotaError` mirror (internal/router/pool.go:440).
pub fn is_payment_or_account_quota_error(status: u16, msg: &str) -> bool {
    if is_non_retryable_client_error(msg) {
        return false;
    }
    let lower = msg.to_ascii_lowercase();
    status == 402
        || lower.contains("http 402")
        || lower.contains("402 payment required")
        || lower.contains("payment required")
        || lower.contains("insufficient_quota")
        || lower.contains("insufficient balance")
        || lower.contains("balance will not cover")
        || lower.contains("billing_hard_limit")
        || lower.contains("out of credits")
        || lower.contains("account_suspended")
        || lower.contains("account suspended")
}

/// Go `isQuotaExhausted` mirror (internal/router/router.go:712).
pub fn is_quota_exhausted(status: u16, msg: &str) -> bool {
    if is_non_retryable_client_error(msg) {
        return false;
    }
    if status == 429 {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    lower.contains("http 429")
        || lower.contains("429 too many requests")
        || lower.contains("too many requests")
        || lower.contains("resource_exhausted")
        || lower.contains("resource exhausted")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("quota")
}

/// Go `isDailyQuotaExhaustedError` mirror (internal/router/pool.go:456).
pub fn is_daily_quota_exhausted(msg: &str) -> bool {
    if is_non_retryable_client_error(msg) {
        return false;
    }
    let lower = msg.to_ascii_lowercase();
    let has_daily = lower.contains("daily")
        || lower.contains("per day")
        || lower.contains("per-day")
        || lower.contains("per_day")
        || lower.contains("today")
        || lower.contains("requestsperday")
        || lower.contains("tokensperday")
        || lower.contains("rpd");
    if !has_daily {
        return false;
    }
    lower.contains("quota")
        || lower.contains("limit")
        || lower.contains("exhaust")
        || lower.contains("allocation")
        || lower.contains("used up")
        || lower.contains("exceeded")
        || lower.contains("reached")
}

/// True when a daily quota 429 explicitly scopes itself to free / 0-cost
/// models (e.g. `free_model_daily_limit_exceeded`, "Daily free-model limit
/// reached ... applies only to 0-cost free models"), so only the model should
/// cool down until daily reset instead of freezing the entire provider.
pub fn is_free_model_daily_quota_error(msg: &str) -> bool {
    if is_non_retryable_client_error(msg) {
        return false;
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("free_model_daily_limit")
        || lower.contains("free-model daily limit")
        || lower.contains("daily free-model limit")
        || lower.contains("daily free model limit")
    {
        return true;
    }
    is_daily_quota_exhausted(msg)
        && (lower.contains("only to 0-cost free models")
            || lower.contains("only to free models")
            || lower.contains("applies only to free"))
}

/// Parse an HTTP `Retry-After` header value (integer seconds, clamped to 24h).
pub fn parse_retry_after_header(raw: &str) -> Option<std::time::Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let secs = trimmed.parse::<u64>().ok()?;
    if secs == 0 {
        return None;
    }
    Some(std::time::Duration::from_secs(secs.min(86_400)))
}

/// Returns true if `raw` mentions an HTTP status code `target` using the same
/// boundary rules as Go's `http429StatusRegex` / `http401StatusRegex` /
/// `http403StatusRegex` / `http400StatusRegex` (`internal/server/server.go:759`).
/// Avoids false positives on IDs/counts like `request_id=429001`, `call_40123`,
/// or `context 4038 tokens`.
fn contains_http_status_code(raw: &str, target: u16) -> bool {
    let lower = raw.to_ascii_lowercase();
    let code_str = target.to_string();
    let bytes = lower.as_bytes();
    let code_bytes = code_str.as_bytes();

    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let check_phrase_before = |pos: usize| -> bool {
        // Walk back over optional whitespace and optional ':' or '='.
        let mut i = pos;
        while i > 0 && bytes[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        if i > 0 && (bytes[i - 1] == b':' || bytes[i - 1] == b'=') {
            i -= 1;
            while i > 0 && bytes[i - 1].is_ascii_whitespace() {
                i -= 1;
            }
        }
        let prefixes: &[&[u8]] = &[
            b"http status",
            b"status code",
            b"http",
            b"status",
            b"error",
            b"err",
        ];
        for p in prefixes {
            if i >= p.len() && &bytes[i - p.len()..i] == *p {
                let start = i - p.len();
                let left_ok = start == 0 || !is_word(bytes[start - 1]);
                // Normalize multi-whitespace inside "http status" / "status code" handled below.
                if left_ok {
                    return true;
                }
            }
        }
        // Also handle arbitrary whitespace between "http" and "status" or "status" and "code".
        for (first, second) in [(b"http".as_slice(), b"status".as_slice()), (b"status".as_slice(), b"code".as_slice())] {
            if i >= second.len() && &bytes[i - second.len()..i] == second {
                let mut j = i - second.len();
                if j > 0 && bytes[j - 1].is_ascii_whitespace() {
                    while j > 0 && bytes[j - 1].is_ascii_whitespace() {
                        j -= 1;
                    }
                    if j >= first.len() && &bytes[j - first.len()..j] == first {
                        let start = j - first.len();
                        if start == 0 || !is_word(bytes[start - 1]) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    };
    let check_phrase_after = |end: usize| -> bool {
        let rest = &lower[end..];
        let trimmed = rest.trim_start();
        if trimmed.len() == rest.len() {
            return false;
        }
        let words: &[&str] = match target {
            429 => &["too many requests"],
            401 => &["unauthorized"],
            403 => &["forbidden"],
            _ => &[],
        };
        for w in words {
            if let Some(after) = trimmed.strip_prefix(w) {
                let right_ok = after.is_empty() || !is_word(after.as_bytes()[0]);
                if right_ok {
                    return true;
                }
            }
        }
        false
    };

    let mut pos = 0;
    while pos + code_bytes.len() <= bytes.len() {
        if let Some(rel) = lower[pos..].find(&code_str) {
            let start = pos + rel;
            let end = start + code_bytes.len();
            let left_ok = start == 0 || !is_word(bytes[start - 1]);
            let right_ok = end == bytes.len() || !is_word(bytes[end]);
            if left_ok && right_ok && (check_phrase_before(start) || check_phrase_after(end)) {
                return true;
            }
            pos = start + 1;
        } else {
            break;
        }
    }
    false
}

/// Exact mirror of Go's `classifyUpstreamError` (`internal/server/server.go:766`).
/// Returns `(http_status, error_type, error_code)`.
pub fn classify_upstream_error(raw: &str) -> (u16, &'static str, &'static str) {
    let msg = raw.to_ascii_lowercase();
    if contains_http_status_code(raw, 429)
        || msg.contains("resource_exhausted")
        || msg.contains("rate limit")
        || msg.contains("rate_limit")
        || msg.contains("too many requests")
        || msg.contains("quota")
    {
        (429, "rate_limit_error", "rate_limit_exceeded")
    } else if msg.contains("exceeds the maximum")
        || msg.contains("context_length")
        || msg.contains("too many tokens")
        || msg.contains("token count exceeds")
    {
        (400, "invalid_request_error", "context_length_exceeded")
    } else if contains_http_status_code(raw, 401)
        || contains_http_status_code(raw, 403)
        || msg.contains("api key not valid")
        || msg.contains("permission_denied")
        || msg.contains("unauthorized")
    {
        (401, "authentication_error", "invalid_api_key")
    } else if msg.contains("blocked prompt") || msg.contains("content_filter") {
        (400, "invalid_request_error", "content_filter")
    } else if msg.contains("has no enabled target models")
        || msg.contains("has no available active targets")
    {
        (400, "invalid_request_error", "route_unavailable")
    } else if contains_http_status_code(raw, 400) || msg.contains("invalid_argument") {
        (400, "invalid_request_error", "invalid_request")
    } else {
        (502, "server_error", "upstream_error")
    }
}

/// Exact mirror of Go's `classifyAttemptOutcome` (`internal/router/router.go:1301`).
pub fn classify_attempt_outcome(raw: &str) -> &'static str {
    if is_quota_exhausted(0, raw) {
        return "rate_limited";
    }
    let msg = raw.to_ascii_lowercase();
    if msg.contains("http 401")
        || msg.contains("http 402")
        || msg.contains("http 403")
        || msg.contains("invalid_api_key")
        || msg.contains("unauthorized")
    {
        "auth_error"
    } else if msg.contains("timeout") || msg.contains("deadline exceeded") {
        "timeout"
    } else {
        "error"
    }
}

/// Exact mirror of Go's `metrics.ExtractHTTPStatusCode` (`internal/metrics/metrics.go:469`).
/// Bounded to `(400|401|403|404|408|413|429|500|502|503|504)` and defaults to `502`.
pub fn extract_http_status_code(raw: &str) -> u16 {
    const CODES: &[u16] = &[400, 401, 403, 404, 408, 413, 429, 500, 502, 503, 504];
    for &c in CODES {
        if contains_http_status_code(raw, c) {
            return c;
        }
    }
    let bytes = raw.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for &c in CODES {
        let s = c.to_string();
        let sb = s.as_bytes();
        let mut pos = 0;
        while pos + sb.len() <= bytes.len() {
            if let Some(rel) = raw[pos..].find(&s) {
                let start = pos + rel;
                let end = start + sb.len();
                let left_ok = start == 0 || !is_word(bytes[start - 1]);
                let right_ok = end == bytes.len() || !is_word(bytes[end]);
                if left_ok && right_ok {
                    return c;
                }
                pos = start + 1;
            } else {
                break;
            }
        }
    }
    502
}

/// Exact mirror of Go's `grpcStatusForHTTP` (`internal/server/gemini_generate.go:299`).
pub fn grpc_status_for_http(status: u16) -> &'static str {
    match status {
        400 | 405 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        429 => "RESOURCE_EXHAUSTED",
        503 | 502 => "UNAVAILABLE",
        _ => "INTERNAL",
    }
}

pub fn classify_upstream_status(status: u16, body: &str) -> AdapterError {
    let snippet: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower_body = snippet.to_ascii_lowercase();
    let truncated = if snippet.chars().count() > 240 {
        let head: String = snippet.chars().take(237).collect();
        format!("{head}...")
    } else {
        snippet
    };
    let message = if truncated.is_empty() {
        format!("upstream HTTP {status}")
    } else {
        format!("upstream HTTP {status}: {truncated}")
    };
    let (outcome, retryable) = if is_non_retryable_client_error(&lower_body) {
        ("invalid_request", false)
    } else if is_payment_or_account_quota_error(status, &lower_body) {
        ("quota_revoked", true)
    } else if is_quota_exhausted(status, &lower_body) {
        ("rate_limited", true)
    } else if status == 401
        || lower_body.contains("invalid_api_key")
        || lower_body.contains("invalid api key")
        || lower_body.contains("authentication_error")
    {
        ("auth_error", true)
    } else if status == 403
        || lower_body.contains("permission_denied")
        || lower_body.contains("account_suspended")
    {
        ("auth_error", true)
    } else if status == 410
        || lower_body.contains("model_not_found")
        || lower_body.contains("does not exist")
    {
        ("not_found", true)
    } else {
        // Go `internal/router/router.go:1649, 2058` fails over on every error
        // unless `isNonRetryableClientError(err)` matches.
        match status {
            405 | 408 | 409 | 425 | 500..=599 => ("upstream_error", true),
            404 => ("not_found", true),
            400..=499 => ("invalid_request", true),
            _ => ("upstream_error", true),
        }
    };
    AdapterError {
        status,
        message,
        outcome: outcome.to_string(),
        retryable,
    }
}

pub fn adapter_error_status(err: &AdapterError) -> u16 {
    classify_upstream_error(&err.message).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{
        ModelHealth, ProviderRow, ProviderSettingsPayload,
    };
    use axum::http::HeaderValue;

    fn provider_row(name: &str, typ: &str, base_url: &str) -> ProviderRow {
        let mut settings = ProviderSettingsPayload {
            base_url: base_url.into(),
            api_key: "sk-test-key".into(),
            models: vec!["m1".into()],
            custom_headers: std::collections::HashMap::new(),
            custom_body: std::collections::HashMap::new(),
            ..Default::default()
        };
        settings.model_status.insert(
            "m1".into(),
            ModelHealth {
                available: true,
                latency_ms: 10,
                updated_at: 1700000000,
                ..Default::default()
            },
        );
        settings
            .custom_headers
            .insert("X-Oracle-Custom".into(), "custom-value".into());
        settings.custom_body.insert(
            "custom_field".into(),
            serde_json::value::RawValue::from_string("\"marker\"".into()).unwrap(),
        );
        ProviderRow {
            name: name.into(),
            provider_type: typ.into(),
            enabled: true,
            settings,
        }
    }

    fn snap_with(row: ProviderRow) -> CatalogSnapshot {
        CatalogSnapshot::build(vec![row], vec!["p1".into()], Vec::new())
    }

    #[test]
    fn urls_join_like_go() {
        assert_eq!(
            resolve_chat_url("http://127.0.0.1:18500/v1"),
            "http://127.0.0.1:18500/v1/chat/completions"
        );
        assert_eq!(
            resolve_responses_url("http://127.0.0.1:18500/v1"),
            "http://127.0.0.1:18500/v1/responses"
        );
        assert_eq!(
            resolve_messages_url("http://127.0.0.1:18500"),
            "http://127.0.0.1:18500/v1/messages"
        );
        assert!(validate_upstream_url("http://127.0.0.1:18500/v1").is_ok());
        assert!(validate_upstream_url("http://169.254.169.254/v1").is_err());
        assert!(validate_upstream_url("http://metadata.google.internal/").is_err());
    }

    #[test]
    fn header_allowlist_and_custom_merge() {
        let mut h = HeaderMap::new();
        h.insert("user-agent", HeaderValue::from_static("oracle-contract-agent/1.0"));
        h.insert("x-evil-inject", HeaderValue::from_static("pwned"));
        h.insert("host", HeaderValue::from_static("evil.example"));
        h.insert("anthropic-beta", HeaderValue::from_static("a,b,a"));
        let fwd = forward_headers(&h);
        assert_eq!(
            fwd,
            vec![
                ("User-Agent".to_string(), "oracle-contract-agent/1.0".to_string()),
                ("anthropic-beta".to_string(), "a,b".to_string())
            ]
        );
        // Browser/lapwing UA is stripped.
        let mut h2 = HeaderMap::new();
        h2.insert("user-agent", HeaderValue::from_static("Mozilla/5.0 Chrome/1"));
        assert!(forward_headers(&h2).is_empty());

        let row = provider_row("p1", "openai_compatible", "http://127.0.0.1:18500/v1");
        let snap = snap_with(row);
        let p = snap.provider_by_name("p1").unwrap();
        let body = json!({"model":"m1","messages":[{"role":"user","content":"hi"}]});
        let prepared = prepare_request(&snap, p, "m1", Protocol::Chat, &body, &h, None).unwrap();
        assert_eq!(prepared.kind, UpstreamKind::OpenAiChat);
        assert_eq!(prepared.url, "http://127.0.0.1:18500/v1/chat/completions");
        assert!(prepared
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "Bearer sk-test-key"));
        assert!(prepared
            .headers
            .iter()
            .any(|(k, v)| k == "X-Oracle-Custom" && v == "custom-value"));
        assert!(!prepared.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")));
        assert!(!prepared.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-evil-inject")));
        assert_eq!(prepared.body["custom_field"], json!("marker"));
        assert_eq!(prepared.body["model"], json!("m1"));
        let err_402 = classify_upstream_status(
            402,
            r#"{"error":{"message":"your balance will not cover this job; add funds and send it again."}}"#,
        );
        assert_eq!(err_402.outcome, "quota_revoked");
        assert!(err_402.retryable, "402 insufficient balance must fail over to the next candidate");

        // Complete matrix matching Go classifyCooldownForError / isNonRetryableClientError / isQuotaExhausted.
        for (status, body, want_outcome, want_retryable) in [
            (400, r#"{"error":"context_length_exceeded"}"#, "invalid_request", false),
            (400, r#"{"error":"blocked prompt by safety"}"#, "invalid_request", false),
            (400, r#"{"error":"content_filter triggered"}"#, "invalid_request", false),
            (400, r#"{"error":"too many tokens in prompt"}"#, "invalid_request", false),
            (400, r#"{"error":"invalid_api_key"}"#, "auth_error", true),
            (401, r#"{"error":"unauthorized"}"#, "auth_error", true),
            (402, r#"{"error":"payment required"}"#, "quota_revoked", true),
            (400, r#"{"error":"insufficient_quota"}"#, "quota_revoked", true),
            (400, r#"{"error":"insufficient balance"}"#, "quota_revoked", true),
            (400, r#"{"error":"out of credits"}"#, "quota_revoked", true),
            (400, r#"{"error":"billing_hard_limit"}"#, "quota_revoked", true),
            (403, r#"{"error":"forbidden"}"#, "auth_error", true),
            (400, r#"{"error":"permission_denied"}"#, "auth_error", true),
            (400, r#"{"error":"account_suspended"}"#, "quota_revoked", true),
            (404, r#"{"error":"not found"}"#, "not_found", true),
            (404, r#"{"error":"model_not_found"}"#, "not_found", true),
            (404, r#"{"error":"that model does not exist"}"#, "not_found", true),
            (405, r#"{"error":"method not allowed"}"#, "upstream_error", true),
            (408, r#"{"error":"timeout"}"#, "upstream_error", true),
            (409, r#"{"error":"conflict"}"#, "upstream_error", true),
            (410, r#"{"error":"model retired"}"#, "not_found", true),
            (413, r#"{"error":"payload too large"}"#, "invalid_request", true),
            (422, r#"{"error":"unprocessable"}"#, "invalid_request", true),
            (425, r#"{"error":"too early"}"#, "upstream_error", true),
            (429, r#"{"error":"too many requests"}"#, "rate_limited", true),
            (400, r#"{"error":"RESOURCE_EXHAUSTED"}"#, "rate_limited", true),
            (429, r#"{"error":"context_length exceeded"}"#, "invalid_request", false),
            (500, r#"{"error":"internal"}"#, "upstream_error", true),
            (502, r#"{"error":"bad gateway"}"#, "upstream_error", true),
            (503, r#"{"error":"unavailable"}"#, "upstream_error", true),
            (504, r#"{"error":"gateway timeout"}"#, "upstream_error", true),
            (529, r#"{"error":"overloaded"}"#, "upstream_error", true),
        ] {
            let e = classify_upstream_status(status, body);
            assert_eq!(e.outcome, want_outcome, "status={status} body={body}");
            assert_eq!(e.retryable, want_retryable, "status={status} body={body}");
        }

        // Exact Go `classifyUpstreamError` parity (`internal/server/server.go:766`).
        for (raw, want) in [
            ("upstream HTTP 402: your balance will not cover this job", (502, "server_error", "upstream_error")),
            ("upstream HTTP 402: insufficient_quota", (429, "rate_limit_error", "rate_limit_exceeded")),
            ("upstream HTTP 401: invalid_api_key", (401, "authentication_error", "invalid_api_key")),
            ("upstream HTTP 403: permission_denied", (401, "authentication_error", "invalid_api_key")),
            ("upstream HTTP 400: context_length_exceeded", (400, "invalid_request_error", "context_length_exceeded")),
            ("upstream HTTP 400: blocked prompt", (400, "invalid_request_error", "content_filter")),
            ("upstream HTTP 400: content_filter", (400, "invalid_request_error", "content_filter")),
            ("route [r] has no available active targets", (400, "invalid_request_error", "route_unavailable")),
            ("route [r] has no enabled target models", (400, "invalid_request_error", "route_unavailable")),
            ("upstream HTTP 400: invalid parameter", (400, "invalid_request_error", "invalid_request")),
            ("upstream HTTP 404: endpoint not found", (502, "server_error", "upstream_error")),
            ("upstream HTTP 405: method not allowed", (502, "server_error", "upstream_error")),
            ("upstream HTTP 410: model retired", (502, "server_error", "upstream_error")),
            ("upstream HTTP 429: too many requests", (429, "rate_limit_error", "rate_limit_exceeded")),
            ("upstream HTTP 500: internal server error", (502, "server_error", "upstream_error")),
            // False-positive ID guards matching Go `fixes_coverage_test.go:395`.
            ("upstream error request_id=429001", (502, "server_error", "upstream_error")),
            ("call_40123 failed", (502, "server_error", "upstream_error")),
            ("context 4038 tokens", (502, "server_error", "upstream_error")),
        ] {
            assert_eq!(classify_upstream_error(raw), want, "raw={raw}");
        }

        // Exact Go `classifyAttemptOutcome` parity (`internal/router/router.go:1301`).
        assert_eq!(classify_attempt_outcome("upstream HTTP 429: too many requests"), "rate_limited");
        assert_eq!(classify_attempt_outcome("upstream HTTP 402: balance will not cover"), "auth_error");
        assert_eq!(classify_attempt_outcome("upstream HTTP 401: invalid_api_key"), "auth_error");
        assert_eq!(classify_attempt_outcome("upstream HTTP 403: forbidden"), "auth_error");
        assert_eq!(classify_attempt_outcome("context deadline exceeded"), "timeout");
        assert_eq!(classify_attempt_outcome("upstream HTTP 500: boom"), "error");
        assert_eq!(classify_attempt_outcome("upstream HTTP 404: not found"), "error");

        // Exact Go `metrics.ExtractHTTPStatusCode` parity (`internal/metrics/metrics.go:469`).
        assert_eq!(extract_http_status_code("upstream HTTP 400: bad"), 400);
        assert_eq!(extract_http_status_code("upstream HTTP 401: unauth"), 401);
        assert_eq!(extract_http_status_code("upstream HTTP 402: balance"), 502);
        assert_eq!(extract_http_status_code("upstream HTTP 403: forbidden"), 403);
        assert_eq!(extract_http_status_code("upstream HTTP 404: missing"), 404);
        assert_eq!(extract_http_status_code("upstream HTTP 405: method"), 502);
        assert_eq!(extract_http_status_code("upstream HTTP 410: gone"), 502);
        assert_eq!(extract_http_status_code("upstream HTTP 429: rate"), 429);
        assert_eq!(extract_http_status_code("upstream HTTP 500: boom"), 500);
        assert_eq!(extract_http_status_code("upstream HTTP 503: down"), 503);

        // Exact Go `grpcStatusForHTTP` parity (`internal/server/gemini_generate.go:299`).
        assert_eq!(grpc_status_for_http(400), "INVALID_ARGUMENT");
        assert_eq!(grpc_status_for_http(405), "INVALID_ARGUMENT");
        assert_eq!(grpc_status_for_http(401), "UNAUTHENTICATED");
        assert_eq!(grpc_status_for_http(403), "PERMISSION_DENIED");
        assert_eq!(grpc_status_for_http(404), "NOT_FOUND");
        assert_eq!(grpc_status_for_http(429), "RESOURCE_EXHAUSTED");
        assert_eq!(grpc_status_for_http(502), "UNAVAILABLE");
        assert_eq!(grpc_status_for_http(503), "UNAVAILABLE");
        assert_eq!(grpc_status_for_http(500), "INTERNAL");

        assert!(is_daily_quota_exhausted("exceeded your daily quota limit"));
        assert!(is_daily_quota_exhausted("requestsPerDay limit reached"));
        assert!(!is_daily_quota_exhausted("rate limit per minute exceeded"));
        assert!(!is_daily_quota_exhausted("context_length exceeded today"));
        assert!(is_free_model_daily_quota_error(
            r#"upstream HTTP 429: {"error":{"code":"free_model_daily_limit_exceeded","message":"Daily free-model limit reached (676 requests/day per user). This cap applies only to 0-cost free models and resets at 00:00 UTC."}}"#
        ));
        assert!(is_free_model_daily_quota_error("daily quota exhausted; applies only to free models"));
        assert!(!is_free_model_daily_quota_error("exceeded your daily quota limit"));
        assert!(!is_free_model_daily_quota_error("free_model_daily_limit_exceeded context_length exceeded"));
        assert_eq!(parse_retry_after_header("120"), Some(std::time::Duration::from_secs(120)));
        assert_eq!(parse_retry_after_header("999999"), Some(std::time::Duration::from_secs(86_400)));
        assert_eq!(parse_retry_after_header("0"), None);
        assert_eq!(parse_retry_after_header("not-a-number"), None);
    }

    #[test]
    fn forbidden_custom_header_is_skipped() {
        let mut row = provider_row("p1", "openai_compatible", "http://127.0.0.1:18500/v1");
        row.settings
            .custom_headers
            .insert("Host".into(), "evil.example".into());
        let snap = snap_with(row);
        let p = snap.provider_by_name("p1").unwrap();
        let body = json!({"messages":[{"role":"user","content":"hi"}]});
        let prepared = prepare_request(&snap, p, "m1", Protocol::Chat, &body, &HeaderMap::new(), None).unwrap();
        assert!(!prepared.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")));
    }

    #[test]
    fn private_media_urls_are_placeholdered() {
        assert!(is_private_media_url("http://169.254.169.254/latest/meta-data/image.png"));
        assert!(is_private_media_url("http://127.0.0.1:18500/secret.png"));
        assert!(is_private_media_url("http://10.0.0.1/x.png"));
        assert!(!is_private_media_url("https://example.com/public.png"));
        let mut v = json!({"messages":[{"content":[
            {"type":"text","text":"describe"},
            {"type":"image_url","image_url":{"url":"http://169.254.169.254/x.png"}}
        ]}]});
        assert_eq!(replace_private_media_urls(&mut v), 1);
        assert_eq!(
            v["messages"][0]["content"][1]["image_url"]["url"],
            json!("[Remote Media: http://169.254.169.254/x.png]")
        );
    }

    #[test]
    fn redacts_query_secret_and_truncates_utf8() {
        let secret = "sk-test+/=key";
        let encoded = percent_encode_query(secret);
        let msg = format!(
            "error sending request for url (http://127.0.0.1:18500/v1beta/models/m:generateContent?key={encoded})"
        );
        let redacted = redact_query_secret(&msg, secret);
        assert!(!redacted.contains("sk-test"), "{redacted}");
        assert!(!redacted.contains(&encoded), "{redacted}");
        assert!(redacted.contains("[REDACTED]"), "{redacted}");
        let raw = format!("failed with {secret}");
        let redacted_raw = redact_query_secret(&raw, secret);
        assert!(!redacted_raw.contains(secret));
        assert!(redacted_raw.contains("[REDACTED]"));

        // v0.1.19 c056000: Groq host strips inbound reasoning_content to avoid HTTP 400.
        assert!(is_groq_host("https://api.groq.com/openai/v1"));
        assert!(is_groq_host("https://us.groq.com/openai/v1"));
        assert!(!is_groq_host("https://api.openai.com/v1"));
        let groq_row = provider_row("gq", "openai_compatible", "https://api.groq.com/openai/v1");
        let gsnap = snap_with(groq_row);
        let gp = gsnap.provider_by_name("gq").unwrap();
        let gbody = json!({"messages":[
            {"role":"assistant","content":"","reasoning_content":"secret-thought","tool_calls":[]},
            {"role":"user","content":"hi"}
        ]});
        let gprep = prepare_request(&gsnap, gp, "m1", Protocol::Chat, &gbody, &HeaderMap::new(), None).unwrap();
        assert!(gprep.body["messages"][0].get("reasoning_content").is_none());

        // Multibyte provider text must never panic at a byte boundary.
        let long = "é".repeat(300);
        let err = classify_upstream_status(500, &long);
        assert!(err.message.starts_with("upstream HTTP 500: "));
        assert!(err.message.ends_with("..."));
    }

    #[test]
    fn response_conversion_and_usage() {
        let chat = json!({
            "id":"chatcmpl-x","model":"m1",
            "choices":[{"message":{"role":"assistant","content":"hello"}}],
            "usage":{"prompt_tokens":11,"completion_tokens":7,
                "prompt_tokens_details":{"cached_tokens":3},
                "completion_tokens_details":{"reasoning_tokens":2}}
        });
        let u = extract_usage(UpstreamKind::OpenAiChat, &chat);
        assert_eq!((u.prompt_tokens, u.completion_tokens, u.cached_tokens, u.reasoning_tokens), (11, 7, 3, 2));
        let resp = convert_response(UpstreamKind::OpenAiChat, Protocol::Responses, &chat);
        assert_eq!(resp["output"][0]["content"][0]["text"], json!("hello"));
        assert!(resp["created_at"].as_i64().is_some());
        assert!(resp["output"][0]["id"]
            .as_str()
            .is_some_and(|s| s.starts_with("msg_")));
        assert_eq!(resp["usage"]["input_tokens"], json!(11));
        let anth = convert_response(UpstreamKind::OpenAiChat, Protocol::Messages, &chat);
        assert_eq!(anth["content"][0]["text"], json!("hello"));
        assert_eq!(anth["usage"]["input_tokens"], json!(8));
        assert_eq!(anth["usage"]["output_tokens"], json!(7));
        assert_eq!(anth["usage"]["cache_read_input_tokens"], json!(3));
        assert!(anth["usage"].get("cache_creation_input_tokens").is_none());

        let ctx = ResponseContext {
            signatures: None,
            provider: "upstream-a",
            model: "req-model",
        };
        let chat_from_anth = convert_response_with_ctx(
            UpstreamKind::Anthropic,
            Protocol::Chat,
            &anth,
            Some(&ctx),
        );
        assert!(chat_from_anth["created"].as_i64().is_some());
        assert_eq!(chat_from_anth["provider"], json!("upstream-a"));
        assert_eq!(chat_from_anth["model"], json!("req-model"));

        // Same-protocol shaping with ctx echoes metadata without double-subtracting Anthropic input_tokens.
        let same_chat = convert_response_with_ctx(
            UpstreamKind::OpenAiChat,
            Protocol::Chat,
            &chat,
            Some(&ctx),
        );
        assert!(same_chat["created"].as_i64().is_some());
        assert_eq!(same_chat["provider"], json!("upstream-a"));
        assert_eq!(same_chat["model"], json!("req-model"));
        let same_resp = convert_response_with_ctx(
            UpstreamKind::OpenAiResponses,
            Protocol::Responses,
            &json!({"id":"r1","object":"response","model":"up","output":[{"type":"message","role":"assistant","content":[]}]}),
            Some(&ctx),
        );
        assert!(same_resp["created_at"].as_i64().is_some());
        assert!(same_resp["output"][0]["id"]
            .as_str()
            .is_some_and(|s| s.starts_with("msg_")));
        assert_eq!(same_resp["model"], json!("req-model"));
        let same_anth = convert_response_with_ctx(
            UpstreamKind::Anthropic,
            Protocol::Messages,
            &json!({"id":"m1","type":"message","model":"up","content":[],"usage":{"input_tokens":8,"output_tokens":7,"cache_read_input_tokens":3,"cache_creation_input_tokens":0}}),
            Some(&ctx),
        );
        assert_eq!(same_anth["usage"]["input_tokens"], json!(8));
        assert!(same_anth["usage"].get("cache_creation_input_tokens").is_none());
        assert_eq!(same_anth["model"], json!("req-model"));
        // Same-protocol without ctx remains untouched.
        assert_eq!(
            convert_response(UpstreamKind::OpenAiChat, Protocol::Chat, &chat),
            chat
        );
    }

    #[test]
    fn cross_protocol_request_builders() {
        let row = provider_row("p1", "anthropic", "http://127.0.0.1:18500");
        let snap = snap_with(row);
        let p = snap.provider_by_name("p1").unwrap();
        let body = json!({"model":"m1","messages":[{"role":"system","content":"be brief"},{"role":"user","content":"hi"}],"max_tokens":64});
        let prepared = prepare_request(&snap, p, "m1", Protocol::Chat, &body, &HeaderMap::new(), None).unwrap();
        assert_eq!(prepared.url, "http://127.0.0.1:18500/v1/messages");
        assert_eq!(prepared.body["system"], json!("be brief"));
        assert_eq!(prepared.body["messages"][0]["content"], json!("hi"));
        assert_eq!(prepared.body["max_tokens"], json!(64));
        assert!(prepared.headers.iter().any(|(k, v)| k == "x-api-key" && v == "sk-test-key"));
    }
}

/// Build and exchange a Google service-account JWT for a Vertex OAuth token.
/// Uses ring RSA-PKCS1-SHA256 so no external OpenSSL process is needed.
pub async fn vertex_service_account_token(credentials_json: &str) -> Result<String, String> {
    use base64::Engine as _;
    use ring::rand::SystemRandom;
    use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};

    let creds: Value = serde_json::from_str(credentials_json)
        .map_err(|e| format!("invalid Vertex credentials_json: {e}"))?;
    let client_email = creds.get("client_email").and_then(|v| v.as_str())
        .ok_or_else(|| "Vertex credentials_json missing client_email".to_string())?;
    let private_key = creds.get("private_key").and_then(|v| v.as_str())
        .ok_or_else(|| "Vertex credentials_json missing private_key".to_string())?;
    let token_uri = creds.get("token_uri").and_then(|v| v.as_str())
        .unwrap_or("https://oauth2.googleapis.com/token");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let header = serde_json::json!({"alg":"RS256","typ":"JWT"});
    let claims = serde_json::json!({
        "iss": client_email,
        "scope": "https://www.googleapis.com/auth/cloud-platform",
        "aud": token_uri,
        "iat": now,
        "exp": now + 3600,
    });
    let enc = |v: &Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
    let signing_input = format!("{}.{}", enc(&header), enc(&claims));

    let pem_body: String = private_key
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");
    let der = base64::engine::general_purpose::STANDARD
        .decode(pem_body.trim())
        .map_err(|e| format!("invalid Vertex private_key PEM: {e}"))?;
    let key_pair = RsaKeyPair::from_pkcs8(&der)
        .map_err(|e| format!("invalid Vertex private_key: {e}"))?;
    let mut sig = vec![0u8; key_pair.public().modulus_len()];
    key_pair
        .sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), signing_input.as_bytes(), &mut sig)
        .map_err(|e| format!("Vertex JWT signing failed: {e}"))?;
    let jwt = format!(
        "{signing_input}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&sig)
    );

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let form_body = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={jwt}"
    );
    let resp = client
        .post(token_uri)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_body)
        .send()
        .await
        .map_err(|e| format!("Vertex OAuth token request failed: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("Vertex OAuth failed (HTTP {status}): {}", text.chars().take(200).collect::<String>()));
    }
    let val: Value = resp.json().await.map_err(|e| format!("Vertex OAuth response invalid: {e}"))?;
    val.get("access_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "Vertex OAuth response missing access_token".to_string())
}
