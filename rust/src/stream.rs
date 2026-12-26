//! Cross-protocol SSE stream translation.
//!
//! Same-protocol streaming relays upstream bytes unchanged (see `api.rs`).
//! When the inbound protocol differs from the upstream provider's protocol,
//! this module parses the upstream SSE events into normalized deltas and
//! re-emits them in the inbound protocol's SSE shape.
//!
//! Text and reasoning deltas stream through as they arrive; tool calls are
//! accumulated and emitted at finish, which keeps the emitted stream valid
//! without needing per-fragment tool-argument state machines for every
//! upstream dialect.

use serde_json::{json, Value};

use crate::adapter::{Protocol, UpstreamKind, Usage};

#[derive(Debug, Clone)]
enum Ev {
    Text(String),
    Reasoning(String),
    Tool {
        index: usize,
        id: String,
        name: String,
        args: String,
    },
    Finish(String),
    Usage(Usage),
    Done,
}

#[derive(Default, Clone)]
struct ToolAcc {
    id: String,
    name: String,
    args: String,
}

pub struct Translator {
    inbound: Protocol,
    upstream: UpstreamKind,
    model: String,
    buf: Vec<u8>,
    created: i64,
    msg_id: String,
    started: bool,
    done: bool,
    text: String,
    reasoning: String,
    tools: Vec<ToolAcc>,
    finish: Option<String>,
    usage: Usage,
    // Anthropic inbound block state
    next_block: i32,
    open_block: Option<(&'static str, i32)>,
    // Responses inbound state
    resp_output_index: i32,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn normalize_finish(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "length" | "max_tokens" | "max_output_tokens" => "length".to_string(),
        "tool_calls" | "function_call" | "tool_use" => "tool_calls".to_string(),
        "content_filter" | "safety" | "recitation" | "blocklist" => "content_filter".to_string(),
        "stop" | "end_turn" | "stop_sequence" | "completed" | "" => "stop".to_string(),
        _ => "stop".to_string(),
    }
}

impl Translator {
    pub fn new(inbound: Protocol, upstream: UpstreamKind, model: &str) -> Self {
        let now = now_secs();
        Self {
            inbound,
            upstream,
            model: model.to_string(),
            buf: Vec::new(),
            created: now,
            msg_id: format!("msg_{:x}", now),
            started: false,
            done: false,
            text: String::new(),
            reasoning: String::new(),
            tools: Vec::new(),
            finish: None,
            usage: Usage::default(),
            next_block: 0,
            open_block: None,
            resp_output_index: 0,
        }
    }

    /// Feed raw upstream bytes; returns inbound SSE bytes for whatever
    /// complete upstream events were parsed.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(chunk);
        let mut out = String::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line[..line.len() - 1]).to_string();
            self.handle_line(&line, &mut out);
        }
        out.into_bytes()
    }

    /// Flush any trailing buffered line and emit the finish/usage events.
    pub fn finish(&mut self) -> Vec<u8> {
        let mut out = String::new();
        if !self.buf.is_empty() {
            let line = String::from_utf8_lossy(&self.buf).to_string();
            self.buf.clear();
            self.handle_line(&line, &mut out);
        }
        self.emit_finish(&mut out);
        out.into_bytes()
    }

    fn handle_line(&mut self, line: &str, out: &mut String) {
        let line = line.trim();
        let Some(payload) = line.strip_prefix("data:") else {
            return;
        };
        let payload = payload.trim();
        if payload.is_empty() {
            return;
        }
        if payload == "[DONE]" {
            self.emit_finish(out);
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        for ev in self.parse_ev(&v) {
            self.apply(ev, out);
        }
    }

    // -----------------------------------------------------------------
    // Upstream parsing
    // -----------------------------------------------------------------

    fn parse_ev(&mut self, v: &Value) -> Vec<Ev> {
        match self.upstream {
            UpstreamKind::OpenAiChat => self.parse_chat(v),
            UpstreamKind::OpenAiResponses => self.parse_responses(v),
            UpstreamKind::Anthropic => self.parse_anthropic(v),
            UpstreamKind::GeminiStudio | UpstreamKind::GeminiVertex => self.parse_gemini(v),
            UpstreamKind::Unsupported => Vec::new(),
        }
    }

    fn parse_chat(&mut self, v: &Value) -> Vec<Ev> {
        let mut evs = Vec::new();
        if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
            for c in choices {
                if let Some(delta) = c.get("delta") {
                    if let Some(t) = delta.get("content").and_then(|x| x.as_str()) {
                        if !t.is_empty() {
                            evs.push(Ev::Text(t.to_string()));
                        }
                    }
                    let reasoning = delta
                        .get("reasoning_content")
                        .and_then(|x| x.as_str())
                        .or_else(|| delta.get("reasoning").and_then(|x| x.as_str()));
                    if let Some(r) = reasoning {
                        if !r.is_empty() {
                            evs.push(Ev::Reasoning(r.to_string()));
                        }
                    }
                    if let Some(calls) = delta.get("tool_calls").and_then(|x| x.as_array()) {
                        for (i, tc) in calls.iter().enumerate() {
                            let idx = tc
                                .get("index")
                                .and_then(|x| x.as_u64())
                                .map(|n| n as usize)
                                .unwrap_or(i);
                            let id = tc
                                .get("id")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            let f = tc.get("function");
                            let name = f
                                .and_then(|f| f.get("name"))
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            let args = f
                                .and_then(|f| f.get("arguments"))
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            evs.push(Ev::Tool {
                                index: idx,
                                id,
                                name,
                                args,
                            });
                        }
                    }
                }
                if let Some(fr) = c.get("finish_reason").and_then(|x| x.as_str()) {
                    if !fr.is_empty() {
                        evs.push(Ev::Finish(normalize_finish(fr)));
                    }
                }
            }
        }
        if v.get("usage").map(|u| u.is_object()).unwrap_or(false) {
            let u = crate::adapter::extract_usage(UpstreamKind::OpenAiChat, v);
            if u.prompt_tokens > 0 || u.completion_tokens > 0 {
                evs.push(Ev::Usage(u));
            }
        }
        evs
    }

    fn parse_responses(&mut self, v: &Value) -> Vec<Ev> {
        let mut evs = Vec::new();
        let typ = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        match typ {
            "response.output_text.delta" => {
                if let Some(d) = v.get("delta").and_then(|x| x.as_str()) {
                    if !d.is_empty() {
                        evs.push(Ev::Text(d.to_string()));
                    }
                }
            }
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                if let Some(d) = v.get("delta").and_then(|x| x.as_str()) {
                    if !d.is_empty() {
                        evs.push(Ev::Reasoning(d.to_string()));
                    }
                }
            }
            "response.output_item.added" => {
                if let Some(item) = v.get("item") {
                    if item.get("type").and_then(|x| x.as_str()) == Some("function_call") {
                        let idx = v
                            .get("output_index")
                            .and_then(|x| x.as_u64())
                            .map(|n| n as usize)
                            .unwrap_or(0);
                        evs.push(Ev::Tool {
                            index: idx,
                            id: item
                                .get("call_id")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                            name: item
                                .get("name")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                            args: item
                                .get("arguments")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                        });
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let idx = v
                    .get("output_index")
                    .and_then(|x| x.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(0);
                if let Some(d) = v.get("delta").and_then(|x| x.as_str()) {
                    evs.push(Ev::Tool {
                        index: idx,
                        id: String::new(),
                        name: String::new(),
                        args: d.to_string(),
                    });
                }
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                if let Some(resp) = v.get("response") {
                    let u = crate::adapter::extract_usage(UpstreamKind::OpenAiResponses, resp);
                    if u.prompt_tokens > 0 || u.completion_tokens > 0 {
                        evs.push(Ev::Usage(u));
                    }
                    let status = resp.get("status").and_then(|x| x.as_str()).unwrap_or("");
                    if status == "incomplete" {
                        evs.push(Ev::Finish("length".to_string()));
                    } else {
                        evs.push(Ev::Finish("stop".to_string()));
                    }
                } else {
                    evs.push(Ev::Finish("stop".to_string()));
                }
            }
            _ => {}
        }
        evs
    }

    fn parse_anthropic(&mut self, v: &Value) -> Vec<Ev> {
        let mut evs = Vec::new();
        let typ = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        match typ {
            "message_start" => {
                if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                    let usage = Usage {
                        prompt_tokens: u.get("input_tokens").and_then(|x| x.as_i64()).unwrap_or(0),
                        completion_tokens: u
                            .get("output_tokens")
                            .and_then(|x| x.as_i64())
                            .unwrap_or(0),
                        cached_tokens: u
                            .get("cache_read_input_tokens")
                            .and_then(|x| x.as_i64())
                            .unwrap_or(0),
                        reasoning_tokens: 0,
                    };
                    if usage.prompt_tokens > 0 || usage.completion_tokens > 0 {
                        evs.push(Ev::Usage(usage));
                    }
                }
            }
            "content_block_start" => {
                let idx = v.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                if let Some(cb) = v.get("content_block") {
                    if cb.get("type").and_then(|x| x.as_str()) == Some("tool_use") {
                        evs.push(Ev::Tool {
                            index: idx,
                            id: cb
                                .get("id")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                            name: cb
                                .get("name")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                            args: String::new(),
                        });
                    }
                }
            }
            "content_block_delta" => {
                let idx = v.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                if let Some(delta) = v.get("delta") {
                    match delta.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                        "text_delta" => {
                            if let Some(t) = delta.get("text").and_then(|x| x.as_str()) {
                                if !t.is_empty() {
                                    evs.push(Ev::Text(t.to_string()));
                                }
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.get("thinking").and_then(|x| x.as_str()) {
                                if !t.is_empty() {
                                    evs.push(Ev::Reasoning(t.to_string()));
                                }
                            }
                        }
                        "input_json_delta" => {
                            if let Some(p) = delta.get("partial_json").and_then(|x| x.as_str()) {
                                evs.push(Ev::Tool {
                                    index: idx,
                                    id: String::new(),
                                    name: String::new(),
                                    args: p.to_string(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(delta) = v.get("delta") {
                    if let Some(sr) = delta.get("stop_reason").and_then(|x| x.as_str()) {
                        evs.push(Ev::Finish(normalize_finish(sr)));
                    }
                }
                if let Some(u) = v.get("usage") {
                    let out_tokens = u.get("output_tokens").and_then(|x| x.as_i64()).unwrap_or(0);
                    if out_tokens > 0 {
                        evs.push(Ev::Usage(Usage {
                            prompt_tokens: 0,
                            completion_tokens: out_tokens,
                            cached_tokens: 0,
                            reasoning_tokens: 0,
                        }));
                    }
                }
            }
            "message_stop" => evs.push(Ev::Done),
            _ => {}
        }
        evs
    }

    fn parse_gemini(&mut self, v: &Value) -> Vec<Ev> {
        let mut evs = Vec::new();
        if let Some(cands) = v.get("candidates").and_then(|c| c.as_array()) {
            for c in cands {
                if let Some(parts) = c
                    .get("content")
                    .and_then(|x| x.get("parts"))
                    .and_then(|x| x.as_array())
                {
                    for p in parts {
                        if p.get("thought").and_then(|x| x.as_bool()).unwrap_or(false) {
                            if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                                if !t.is_empty() {
                                    evs.push(Ev::Reasoning(t.to_string()));
                                }
                            }
                            continue;
                        }
                        if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                            if !t.is_empty() {
                                evs.push(Ev::Text(t.to_string()));
                            }
                        }
                        if let Some(fc) = p.get("functionCall").and_then(|x| x.as_object()) {
                            let name = fc
                                .get("name")
                                .and_then(|x| x.as_str())
                                .unwrap_or("tool_call")
                                .to_string();
                            let args = fc
                                .get("args")
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            let args_str =
                                serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
                            let id = fc
                                .get("id")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            evs.push(Ev::Tool {
                                index: 0,
                                id,
                                name,
                                args: args_str,
                            });
                        }
                    }
                }
                if let Some(fr) = c.get("finishReason").and_then(|x| x.as_str()) {
                    evs.push(Ev::Finish(normalize_finish(fr)));
                }
            }
        }
        if v.get("usageMetadata").is_some() {
            let u = crate::adapter::extract_usage(self.upstream, v);
            if u.prompt_tokens > 0 || u.completion_tokens > 0 {
                evs.push(Ev::Usage(u));
            }
        }
        evs
    }

    // -----------------------------------------------------------------
    // Inbound emission
    // -----------------------------------------------------------------

    fn apply(&mut self, ev: Ev, out: &mut String) {
        match ev {
            Ev::Text(t) => {
                self.text.push_str(&t);
                self.emit_text(out, &t);
            }
            Ev::Reasoning(r) => {
                self.reasoning.push_str(&r);
                self.emit_reasoning(out, &r);
            }
            Ev::Tool {
                index,
                id,
                name,
                args,
            } => {
                while self.tools.len() <= index {
                    self.tools.push(ToolAcc::default());
                }
                let acc = &mut self.tools[index];
                if !id.is_empty() {
                    acc.id = id;
                }
                if !name.is_empty() {
                    acc.name = name;
                }
                acc.args.push_str(&args);
            }
            Ev::Finish(f) => {
                self.finish = Some(f);
            }
            Ev::Usage(u) => {
                if u.prompt_tokens > 0 {
                    self.usage.prompt_tokens = u.prompt_tokens;
                }
                if u.completion_tokens > 0 {
                    self.usage.completion_tokens = u.completion_tokens;
                }
                if u.cached_tokens > 0 {
                    self.usage.cached_tokens = u.cached_tokens;
                }
                if u.reasoning_tokens > 0 {
                    self.usage.reasoning_tokens = u.reasoning_tokens;
                }
            }
            Ev::Done => {
                self.emit_finish(out);
            }
        }
    }

    fn ensure_started(&mut self, out: &mut String) {
        if self.started {
            return;
        }
        self.started = true;
        match self.inbound {
            Protocol::Chat => {
                let chunk = json!({
                    "id": self.msg_id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": self.model,
                    "choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": null}]
                });
                out.push_str(&format!("data: {}\n\n", chunk));
            }
            Protocol::Messages => {
                let payload = json!({
                    "type": "message_start",
                    "message": {
                        "id": self.msg_id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.model,
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": {"input_tokens": self.usage.prompt_tokens, "output_tokens": 0}
                    }
                });
                out.push_str(&format!("event: message_start\ndata: {}\n\n", payload));
            }
            Protocol::Responses => {
                let payload = json!({
                    "type": "response.created",
                    "response": {
                        "id": self.msg_id,
                        "object": "response",
                        "status": "in_progress",
                        "model": self.model,
                        "output": []
                    }
                });
                out.push_str(&format!("event: response.created\ndata: {}\n\n", payload));
            }
            Protocol::Gemini => {}
        }
    }

    fn emit_text(&mut self, out: &mut String, text: &str) {
        self.ensure_started(out);
        match self.inbound {
            Protocol::Chat => {
                let chunk = json!({
                    "id": self.msg_id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": self.model,
                    "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]
                });
                out.push_str(&format!("data: {}\n\n", chunk));
            }
            Protocol::Messages => {
                let idx = self.open_block_for(out, "text", || {
                    json!({"type": "text", "text": ""})
                });
                let payload = json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {"type": "text_delta", "text": text}
                });
                out.push_str(&format!("event: content_block_delta\ndata: {}\n\n", payload));
            }
            Protocol::Responses => {
                let payload = json!({
                    "type": "response.output_text.delta",
                    "item_id": self.msg_id,
                    "output_index": self.resp_output_index,
                    "content_index": 0,
                    "delta": text
                });
                out.push_str(&format!(
                    "event: response.output_text.delta\ndata: {}\n\n",
                    payload
                ));
            }
            Protocol::Gemini => {
                let chunk = json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": [{"text": text}]},
                        "index": 0
                    }],
                    "modelVersion": self.model
                });
                out.push_str(&format!("data: {}\n\n", chunk));
            }
        }
    }

    fn emit_reasoning(&mut self, out: &mut String, text: &str) {
        self.ensure_started(out);
        match self.inbound {
            Protocol::Chat => {
                let chunk = json!({
                    "id": self.msg_id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": self.model,
                    "choices": [{"index": 0, "delta": {"reasoning_content": text}, "finish_reason": null}]
                });
                out.push_str(&format!("data: {}\n\n", chunk));
            }
            Protocol::Messages => {
                let idx = self.open_block_for(out, "thinking", || {
                    json!({"type": "thinking", "thinking": "", "signature": ""})
                });
                let payload = json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {"type": "thinking_delta", "thinking": text}
                });
                out.push_str(&format!("event: content_block_delta\ndata: {}\n\n", payload));
            }
            Protocol::Responses => {
                let payload = json!({
                    "type": "response.reasoning_summary_text.delta",
                    "item_id": self.msg_id,
                    "output_index": self.resp_output_index,
                    "summary_index": 0,
                    "delta": text
                });
                out.push_str(&format!(
                    "event: response.reasoning_summary_text.delta\ndata: {}\n\n",
                    payload
                ));
            }
            Protocol::Gemini => {
                let chunk = json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": [{"text": text, "thought": true}]},
                        "index": 0
                    }],
                    "modelVersion": self.model
                });
                out.push_str(&format!("data: {}\n\n", chunk));
            }
        }
    }

    /// Anthropic inbound: open (or reuse) a content block of `kind`.
    fn open_block_for(&mut self, out: &mut String, kind: &'static str, block: impl FnOnce() -> Value) -> i32 {
        if let Some((open_kind, idx)) = self.open_block {
            if open_kind == kind {
                return idx;
            }
            self.close_block(out);
        }
        let idx = self.next_block;
        self.next_block += 1;
        self.open_block = Some((kind, idx));
        let payload = json!({
            "type": "content_block_start",
            "index": idx,
            "content_block": block()
        });
        out.push_str(&format!("event: content_block_start\ndata: {}\n\n", payload));
        idx
    }

    fn close_block(&mut self, out: &mut String) {
        let Some((kind, idx)) = self.open_block.take() else {
            return;
        };
        if kind == "thinking" {
            let payload = json!({
                "type": "content_block_delta",
                "index": idx,
                "delta": {"type": "signature_delta", "signature": ""}
            });
            out.push_str(&format!("event: content_block_delta\ndata: {}\n\n", payload));
        }
        let payload = json!({"type": "content_block_stop", "index": idx});
        out.push_str(&format!("event: content_block_stop\ndata: {}\n\n", payload));
    }

    fn emit_finish(&mut self, out: &mut String) {
        if self.done {
            return;
        }
        self.done = true;
        self.ensure_started(out);

        let mut finish = self
            .finish
            .clone()
            .unwrap_or_else(|| "stop".to_string());
        if !self.tools.is_empty() && finish == "stop" {
            finish = "tool_calls".to_string();
        }

        match self.inbound {
            Protocol::Chat => {
                for (i, t) in self.tools.iter().enumerate() {
                    let call = json!({
                        "index": i,
                        "id": if t.id.is_empty() { format!("call_{}", i) } else { t.id.clone() },
                        "type": "function",
                        "function": {"name": t.name, "arguments": t.args}
                    });
                    let chunk = json!({
                        "id": self.msg_id,
                        "object": "chat.completion.chunk",
                        "created": self.created,
                        "model": self.model,
                        "choices": [{"index": 0, "delta": {"tool_calls": [call]}, "finish_reason": null}]
                    });
                    out.push_str(&format!("data: {}\n\n", chunk));
                }
                let chunk = json!({
                    "id": self.msg_id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": self.model,
                    "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]
                });
                out.push_str(&format!("data: {}\n\n", chunk));
                let usage_chunk = json!({
                    "id": self.msg_id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": self.model,
                    "choices": [],
                    "usage": {
                        "prompt_tokens": self.usage.prompt_tokens,
                        "completion_tokens": self.usage.completion_tokens,
                        "total_tokens": self.usage.prompt_tokens + self.usage.completion_tokens,
                        "prompt_tokens_details": {"cached_tokens": self.usage.cached_tokens},
                        "completion_tokens_details": {"reasoning_tokens": self.usage.reasoning_tokens}
                    }
                });
                out.push_str(&format!("data: {}\n\n", usage_chunk));
                out.push_str("data: [DONE]\n\n");
            }
            Protocol::Messages => {
                self.close_block(out);
                for (i, t) in self.tools.iter().enumerate() {
                    let idx = self.next_block;
                    self.next_block += 1;
                    let start = json!({
                        "type": "content_block_start",
                        "index": idx,
                        "content_block": {
                            "type": "tool_use",
                            "id": if t.id.is_empty() { format!("toolu_{}", i) } else { t.id.clone() },
                            "name": t.name,
                            "input": {}
                        }
                    });
                    out.push_str(&format!("event: content_block_start\ndata: {}\n\n", start));
                    let args = if t.args.trim().is_empty() { "{}".to_string() } else { t.args.clone() };
                    let delta = json!({
                        "type": "content_block_delta",
                        "index": idx,
                        "delta": {"type": "input_json_delta", "partial_json": args}
                    });
                    out.push_str(&format!("event: content_block_delta\ndata: {}\n\n", delta));
                    let stop = json!({"type": "content_block_stop", "index": idx});
                    out.push_str(&format!("event: content_block_stop\ndata: {}\n\n", stop));
                }
                let stop_reason = match finish.as_str() {
                    "length" => "max_tokens",
                    "tool_calls" => "tool_use",
                    "content_filter" => "end_turn",
                    _ => "end_turn",
                };
                let delta = json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": stop_reason, "stop_sequence": null},
                    "usage": {"output_tokens": self.usage.completion_tokens}
                });
                out.push_str(&format!("event: message_delta\ndata: {}\n\n", delta));
                let stop = json!({"type": "message_stop"});
                out.push_str(&format!("event: message_stop\ndata: {}\n\n", stop));
            }
            Protocol::Responses => {
                let mut output = Vec::new();
                if !self.text.is_empty() {
                    output.push(json!({
                        "type": "message",
                        "id": self.msg_id,
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": self.text}]
                    }));
                }
                for (i, t) in self.tools.iter().enumerate() {
                    output.push(json!({
                        "type": "function_call",
                        "id": format!("fc_{}", i),
                        "call_id": if t.id.is_empty() { format!("call_{}", i) } else { t.id.clone() },
                        "name": t.name,
                        "arguments": t.args
                    }));
                }
                let payload = json!({
                    "type": "response.completed",
                    "response": {
                        "id": self.msg_id,
                        "object": "response",
                        "status": "completed",
                        "model": self.model,
                        "output": output,
                        "usage": {
                            "input_tokens": self.usage.prompt_tokens,
                            "output_tokens": self.usage.completion_tokens,
                            "total_tokens": self.usage.prompt_tokens + self.usage.completion_tokens
                        }
                    }
                });
                out.push_str(&format!("event: response.completed\ndata: {}\n\n", payload));
            }
            Protocol::Gemini => {
                let mut parts = Vec::new();
                for t in self.tools.iter() {
                    let args: Value = serde_json::from_str(&t.args).unwrap_or_else(|_| json!({}));
                    parts.push(json!({"functionCall": {"name": t.name, "args": args}}));
                }
                let finish_reason = match finish.as_str() {
                    "length" => "MAX_TOKENS",
                    "content_filter" => "SAFETY",
                    _ => "STOP",
                };
                let chunk = json!({
                    "candidates": [{
                        "content": {"role": "model", "parts": parts},
                        "finishReason": finish_reason,
                        "index": 0
                    }],
                    "usageMetadata": {
                        "promptTokenCount": self.usage.prompt_tokens,
                        "candidatesTokenCount": self.usage.completion_tokens.saturating_sub(self.usage.reasoning_tokens),
                        "totalTokenCount": self.usage.prompt_tokens + self.usage.completion_tokens,
                        "cachedContentTokenCount": self.usage.cached_tokens,
                        "thoughtsTokenCount": self.usage.reasoning_tokens
                    },
                    "modelVersion": self.model
                });
                out.push_str(&format!("data: {}\n\n", chunk));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(t: &mut Translator, lines: &[&str]) -> String {
        let mut out = String::new();
        for l in lines {
            out.push_str(&String::from_utf8_lossy(&t.push(format!("{l}\n").as_bytes())));
        }
        out.push_str(&String::from_utf8_lossy(&t.finish()));
        out
    }

    #[test]
    fn chat_upstream_to_anthropic_messages_stream() {
        let mut t = Translator::new(Protocol::Messages, UpstreamKind::OpenAiChat, "m1");
        let out = feed(
            &mut t,
            &[
                r#"data: {"choices":[{"delta":{"content":"hel"},"finish_reason":null}]}"#,
                r#"data: {"choices":[{"delta":{"content":"lo"},"finish_reason":null}]}"#,
                r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
                r#"data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#,
                "data: [DONE]",
            ],
        );
        assert!(out.contains("event: message_start"), "{out}");
        assert!(out.contains("event: content_block_start"), "{out}");
        assert!(out.contains("\"text_delta\""), "{out}");
        assert!(out.contains("hel"), "{out}");
        assert!(out.contains("lo"), "{out}");
        assert!(out.contains("event: message_delta"), "{out}");
        assert!(out.contains("event: message_stop"), "{out}");
        assert!(out.contains("\"stop_reason\":\"end_turn\""), "{out}");
    }

    #[test]
    fn chat_upstream_to_gemini_stream() {
        let mut t = Translator::new(Protocol::Gemini, UpstreamKind::OpenAiChat, "m1");
        let out = feed(
            &mut t,
            &[
                r#"data: {"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#,
                r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
                "data: [DONE]",
            ],
        );
        assert!(out.contains("\"text\":\"hi\""), "{out}");
        assert!(out.contains("\"finishReason\":\"STOP\""), "{out}");
        assert!(out.contains("promptTokenCount"), "{out}");
    }

    #[test]
    fn anthropic_upstream_to_chat_stream() {
        let mut t = Translator::new(Protocol::Chat, UpstreamKind::Anthropic, "m1");
        let out = feed(
            &mut t,
            &[
                r#"data: {"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":0}}}"#,
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"yo"}}"#,
                r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}"#,
                r#"data: {"type":"message_stop"}"#,
            ],
        );
        assert!(out.contains("\"content\":\"yo\""), "{out}");
        assert!(out.contains("\"finish_reason\":\"stop\""), "{out}");
        assert!(out.contains("data: [DONE]"), "{out}");
        assert!(out.contains("\"prompt_tokens\":12"), "{out}");
        assert!(out.contains("\"completion_tokens\":3"), "{out}");
    }

    #[test]
    fn gemini_upstream_to_chat_stream_with_tool_call() {
        let mut t = Translator::new(Protocol::Chat, UpstreamKind::GeminiStudio, "m1");
        let out = feed(
            &mut t,
            &[
                r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"calling"}]}}]}"#,
                r#"data: {"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"get_weather","args":{"city":"Tokyo"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}}"#,
            ],
        );
        assert!(out.contains("\"content\":\"calling\""), "{out}");
        assert!(out.contains("\"name\":\"get_weather\""), "{out}");
        assert!(out.contains("\"finish_reason\":\"tool_calls\""), "{out}");
        assert!(out.contains("data: [DONE]"), "{out}");
    }

    #[test]
    fn reasoning_delta_maps_to_thinking_block() {
        let mut t = Translator::new(Protocol::Messages, UpstreamKind::OpenAiChat, "m1");
        let out = feed(
            &mut t,
            &[
                r#"data: {"choices":[{"delta":{"reasoning_content":"plan"},"finish_reason":null}]}"#,
                r#"data: {"choices":[{"delta":{"content":"done"},"finish_reason":null}]}"#,
                r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            ],
        );
        assert!(out.contains("\"type\":\"thinking\""), "{out}");
        assert!(out.contains("thinking_delta"), "{out}");
        assert!(out.contains("text_delta"), "{out}");
    }
}
