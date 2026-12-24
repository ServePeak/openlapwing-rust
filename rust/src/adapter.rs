//! Outbound inference adapters (M3): OpenAI Chat Completions, OpenAI
//! Responses and Anthropic Messages, plus protocol translation for the
//! OpenAI/Anthropic inbound surfaces. Gemini/Vertex adapters and
//! thoughtSignature handling land in M4.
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

use crate::catalog::{CatalogSnapshot, ProviderEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Chat,
    Responses,
    Messages,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamKind {
    OpenAiChat,
    OpenAiResponses,
    Anthropic,
    Unsupported,
}

pub fn upstream_kind(provider_type: &str) -> UpstreamKind {
    match provider_type.trim().to_lowercase().as_str() {
        "openai_compatible" | "openai" | "openai_chat" | "custom_openai" | "ollama" | "local" => {
            UpstreamKind::OpenAiChat
        }
        "openai_responses" | "responses" => UpstreamKind::OpenAiResponses,
        "anthropic" | "anthropic_messages" | "claude" => UpstreamKind::Anthropic,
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
/// `[Remote Media: <url>]` placeholder (used by Gemini/Vertex payloads M4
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

fn convert_inbound_to_upstream(
    inbound: Protocol,
    kind: UpstreamKind,
    provider: &ProviderEntry,
    snap: &CatalogSnapshot,
    target_model: &str,
    inbound_body: &Value,
) -> Result<(Value, bool), String> {
    let mut obj = ensure_object(inbound_body)?;
    let stream = inbound_body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    obj.insert("model".to_string(), Value::String(target_model.to_string()));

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
        (_, UpstreamKind::Unsupported) => {
            let typ = snap.arena_str(provider.provider_type);
            return Err(format!(
                "provider type [{typ}] is not implemented in M3 (Gemini/Vertex land in M4)"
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
) -> Result<PreparedRequest, String> {
    let provider_type = snap.arena_str(provider.provider_type);
    let kind = upstream_kind(provider_type);
    let base_url = snap.arena_str(provider.base_url);
    let url = match kind {
        UpstreamKind::OpenAiChat => resolve_chat_url(base_url),
        UpstreamKind::OpenAiResponses => resolve_responses_url(base_url),
        UpstreamKind::Anthropic => resolve_messages_url(base_url),
        UpstreamKind::Unsupported => {
            return Err(format!(
                "provider type [{provider_type}] is not implemented in M3 (Gemini/Vertex land in M4)"
            ))
        }
    };
    validate_upstream_url(&url)?;

    let (body, stream) = convert_inbound_to_upstream(
        inbound,
        kind,
        provider,
        snap,
        target_model,
        inbound_body,
    )?;

    let mut headers: Vec<(String, String)> = Vec::new();
    headers.push(("Content-Type".into(), "application/json".into()));
    if inbound == Protocol::Messages {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    if stream {
        headers.push(("Accept".into(), "text/event-stream".into()));
    }
    let api_key = snap.arena_str(provider.api_key).trim();
    match kind {
        UpstreamKind::Anthropic => {
            if !api_key.is_empty() {
                headers.push(("x-api-key".into(), api_key.to_string()));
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
        UpstreamKind::Anthropic => Usage {
            prompt_tokens: i64_field(json, &["usage", "input_tokens"]),
            completion_tokens: i64_field(json, &["usage", "output_tokens"]),
            cached_tokens: i64_field(json, &["usage", "cache_read_input_tokens"]),
            reasoning_tokens: 0,
        },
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
                    if matches!(k.as_str(), "messages" | "input" | "system" | "content" | "text" | "tools") {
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

fn upstream_text(kind: UpstreamKind, json: &Value) -> String {
    match kind {
        UpstreamKind::OpenAiChat => chat_text_from_upstream(json),
        UpstreamKind::OpenAiResponses => responses_text_from_upstream(json),
        UpstreamKind::Anthropic => anthropic_text_from_upstream(json),
        UpstreamKind::Unsupported => String::new(),
    }
}

/// Convert an upstream JSON response into the inbound protocol's shape.
/// Same-protocol responses are returned untouched.
pub fn convert_response(
    upstream: UpstreamKind,
    inbound: Protocol,
    upstream_json: &Value,
) -> Value {
    let same = matches!(
        (inbound, upstream),
        (Protocol::Chat, UpstreamKind::OpenAiChat)
            | (Protocol::Responses, UpstreamKind::OpenAiResponses)
            | (Protocol::Messages, UpstreamKind::Anthropic)
    );
    if same || upstream == UpstreamKind::Unsupported {
        return upstream_json.clone();
    }
    let text = upstream_text(upstream, upstream_json);
    let usage = extract_usage(upstream, upstream_json);
    let model = upstream_json
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match inbound {
        Protocol::Chat => json!({
            "id": upstream_json.get("id").cloned().unwrap_or_else(|| json!("chatcmpl-converted")),
            "object": "chat.completion",
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": text},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": usage.prompt_tokens,
                "completion_tokens": usage.completion_tokens,
                "total_tokens": usage.prompt_tokens + usage.completion_tokens,
                "prompt_tokens_details": {"cached_tokens": usage.cached_tokens},
                "completion_tokens_details": {"reasoning_tokens": usage.reasoning_tokens}
            }
        }),
        Protocol::Responses => json!({
            "id": upstream_json.get("id").cloned().unwrap_or_else(|| json!("resp-converted")),
            "object": "response",
            "status": "completed",
            "model": model,
            "output": [{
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
        }),
        Protocol::Messages => json!({
            "id": upstream_json.get("id").cloned().unwrap_or_else(|| json!("msg-converted")),
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn",
            "stop_sequence": null,
            "usage": {
                "input_tokens": usage.prompt_tokens,
                "output_tokens": usage.completion_tokens,
                "cache_read_input_tokens": usage.cached_tokens,
                "cache_creation_input_tokens": 0
            }
        }),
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

pub fn classify_upstream_status(status: u16, body: &str) -> AdapterError {
    let snippet: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated = if snippet.len() > 240 {
        format!("{}...", &snippet[..237])
    } else {
        snippet
    };
    let (outcome, retryable) = match status {
        429 => ("rate_limited", true),
        401 | 403 => ("auth_error", true),
        408 | 409 | 425 | 500..=599 => ("upstream_error", true),
        404 => ("not_found", false),
        400..=499 => ("invalid_request", false),
        _ => ("upstream_error", true),
    };
    let message = if truncated.is_empty() {
        format!("upstream HTTP {status}")
    } else {
        format!("upstream HTTP {status}: {truncated}")
    };
    AdapterError {
        status,
        message,
        outcome: outcome.to_string(),
        retryable,
    }
}

pub fn adapter_error_status(err: &AdapterError) -> u16 {
    if err.status == 429 {
        429
    } else if (400..500).contains(&err.status) {
        err.status
    } else {
        502
    }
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
        let prepared = prepare_request(&snap, p, "m1", Protocol::Chat, &body, &h).unwrap();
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
        let prepared = prepare_request(&snap, p, "m1", Protocol::Chat, &body, &HeaderMap::new()).unwrap();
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
        assert_eq!(resp["usage"]["input_tokens"], json!(11));
        let anth = convert_response(UpstreamKind::OpenAiChat, Protocol::Messages, &chat);
        assert_eq!(anth["content"][0]["text"], json!("hello"));
        assert_eq!(anth["usage"]["output_tokens"], json!(7));
    }

    #[test]
    fn cross_protocol_request_builders() {
        let row = provider_row("p1", "anthropic", "http://127.0.0.1:18500");
        let snap = snap_with(row);
        let p = snap.provider_by_name("p1").unwrap();
        let body = json!({"model":"m1","messages":[{"role":"system","content":"be brief"},{"role":"user","content":"hi"}],"max_tokens":64});
        let prepared = prepare_request(&snap, p, "m1", Protocol::Chat, &body, &HeaderMap::new()).unwrap();
        assert_eq!(prepared.url, "http://127.0.0.1:18500/v1/messages");
        assert_eq!(prepared.body["system"], json!("be brief"));
        assert_eq!(prepared.body["messages"][0]["content"], json!("hi"));
        assert_eq!(prepared.body["max_tokens"], json!(64));
        assert!(prepared.headers.iter().any(|(k, v)| k == "x-api-key" && v == "sk-test-key"));
    }
}
