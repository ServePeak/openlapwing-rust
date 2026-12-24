// Command stubupstream is a deterministic fake LLM upstream for the M0
// golden contract oracle. It echoes OpenAI Chat, OpenAI Responses, Anthropic
// Messages, and Gemini/Vertex generateContent payloads with usage, returns
// 429 for the dedicated failover credential/model, and records every request
// (method, path, query, host, headers, body) for oracle assertions via the
// /__oracle__/* control endpoints. It binds loopback only and uses no secrets.
package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"log"
	"net/http"
	"strings"
	"sync"
	"time"
)

type recordedRequest struct {
	Seq     int                 `json:"seq"`
	Time    string              `json:"time"`
	Method  string              `json:"method"`
	Path    string              `json:"path"`
	Query   string              `json:"query,omitempty"`
	Host    string              `json:"host,omitempty"`
	Headers map[string][]string `json:"headers"`
	Body    string              `json:"body"`
}

type stubServer struct {
	mu       sync.Mutex
	requests []recordedRequest
	seq      int
}

func (s *stubServer) record(r *http.Request, body []byte) recordedRequest {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.seq++
	hdr := make(map[string][]string, len(r.Header))
	for k, vs := range r.Header {
		hdr[k] = append([]string(nil), vs...)
	}
	rec := recordedRequest{
		Seq:     s.seq,
		Time:    time.Now().UTC().Format(time.RFC3339Nano),
		Method:  r.Method,
		Path:    r.URL.Path,
		Query:   r.URL.RawQuery,
		Host:    r.Host,
		Headers: hdr,
		Body:    string(body),
	}
	s.requests = append(s.requests, rec)
	return rec
}

func (s *stubServer) snapshot(clear bool) []recordedRequest {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := append([]recordedRequest(nil), s.requests...)
	if clear {
		s.requests = nil
	}
	return out
}

func writeJSON(w http.ResponseWriter, status int, v interface{}) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}

// is429Trigger reports whether this request belongs to the failover provider
// (dedicated fake key in any auth position, or the oracle-429 model name).
func is429Trigger(r *http.Request, body []byte) bool {
	candidates := []string{
		r.Header.Get("Authorization"),
		r.Header.Get("x-api-key"),
		r.URL.Query().Get("key"),
	}
	for _, c := range candidates {
		if strings.Contains(c, "sk-test-429") {
			return true
		}
	}
	var probe struct {
		Model string `json:"model"`
	}
	if json.Unmarshal(body, &probe) == nil && strings.Contains(probe.Model, "oracle-429") {
		return true
	}
	return false
}

func requestModel(body []byte) string {
	var probe struct {
		Model string `json:"model"`
	}
	if json.Unmarshal(body, &probe) == nil {
		return probe.Model
	}
	return ""
}

func writeChatStream(w http.ResponseWriter, model string) {
	w.Header().Set("Content-Type", "text/event-stream")
	chunks := []map[string]interface{}{
		{
			"id": "chatcmpl-oracle", "object": "chat.completion.chunk", "model": model,
			"choices": []map[string]interface{}{{"index": 0, "delta": map[string]interface{}{"role": "assistant", "content": "oracle-chat-ok"}, "finish_reason": nil}},
		},
		{
			"id": "chatcmpl-oracle", "object": "chat.completion.chunk", "model": model,
			"choices": []map[string]interface{}{{"index": 0, "delta": map[string]interface{}{}, "finish_reason": "stop"}},
			"usage":   map[string]interface{}{"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18, "prompt_tokens_details": map[string]interface{}{"cached_tokens": 3}, "completion_tokens_details": map[string]interface{}{"reasoning_tokens": 2}},
		},
	}
	for _, c := range chunks {
		b, _ := json.Marshal(c)
		fmt.Fprintf(w, "data: %s\n\n", b)
	}
	fmt.Fprint(w, "data: [DONE]\n\n")
	if f, ok := w.(http.Flusher); ok {
		f.Flush()
	}
}

func (s *stubServer) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	body, _ := io.ReadAll(io.LimitReader(r.Body, 8<<20))
	path := r.URL.Path

	// Control plane (never recorded as inference traffic).
	switch {
	case path == "/__oracle__/health":
		writeJSON(w, http.StatusOK, map[string]interface{}{"status": "ok"})
		return
	case path == "/__oracle__/reset":
		s.snapshot(true)
		writeJSON(w, http.StatusOK, map[string]interface{}{"status": "reset"})
		return
	case path == "/__oracle__/requests":
		reqs := s.snapshot(r.URL.Query().Get("clear") == "1")
		if reqs == nil {
			reqs = []recordedRequest{}
		}
		writeJSON(w, http.StatusOK, map[string]interface{}{"count": len(reqs), "requests": reqs})
		return
	}

	s.record(r, body)
	model := requestModel(body)

	if is429Trigger(r, body) {
		writeJSON(w, http.StatusTooManyRequests, map[string]interface{}{
			"error": map[string]interface{}{"message": "Rate limit exceeded: HTTP 429 Too Many Requests", "type": "rate_limit_error", "code": "rate_limit_exceeded"},
		})
		return
	}

	switch {
	case strings.Contains(path, ":generateContent") || strings.Contains(path, ":streamGenerateContent"):
		s.handleGemini(w, r, body, strings.Contains(path, ":streamGenerateContent"))
	case strings.HasSuffix(path, "/chat/completions"):
		if strings.Contains(string(body), `"stream":true`) || strings.Contains(string(body), `"stream": true`) {
			writeChatStream(w, model)
			return
		}
		writeJSON(w, http.StatusOK, map[string]interface{}{
			"id": "chatcmpl-oracle", "object": "chat.completion", "model": model,
			"choices": []map[string]interface{}{{
				"index":         0,
				"message":       map[string]interface{}{"role": "assistant", "content": "oracle-chat-ok"},
				"finish_reason": "stop",
			}},
			"usage": map[string]interface{}{"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18,
				"prompt_tokens_details":     map[string]interface{}{"cached_tokens": 3},
				"completion_tokens_details": map[string]interface{}{"reasoning_tokens": 2}},
		})
	case strings.HasSuffix(path, "/responses"):
		writeJSON(w, http.StatusOK, map[string]interface{}{
			"id": "resp-oracle", "object": "response", "status": "completed", "model": model,
			"output": []map[string]interface{}{{
				"type": "message", "role": "assistant", "status": "completed",
				"content": []map[string]interface{}{{"type": "output_text", "text": "oracle-responses-ok", "annotations": []interface{}{}}},
			}},
			"usage": map[string]interface{}{"input_tokens": 13, "output_tokens": 8, "total_tokens": 21,
				"input_tokens_details":  map[string]interface{}{"cached_tokens": 4},
				"output_tokens_details": map[string]interface{}{"reasoning_tokens": 1}},
		})
	case strings.HasSuffix(path, "/messages"):
		writeJSON(w, http.StatusOK, map[string]interface{}{
			"id": "msg-oracle", "type": "message", "role": "assistant", "model": model,
			"content":       []map[string]interface{}{{"type": "text", "text": "oracle-anthropic-ok"}},
			"stop_reason":   "end_turn",
			"stop_sequence": nil,
			"usage":         map[string]interface{}{"input_tokens": 17, "output_tokens": 9, "cache_read_input_tokens": 4, "cache_creation_input_tokens": 0},
		})
	default:
		writeJSON(w, http.StatusNotFound, map[string]interface{}{
			"error": map[string]interface{}{"message": fmt.Sprintf("stubupstream: unknown path %s", path), "type": "not_found"},
		})
	}
}

func (s *stubServer) handleGemini(w http.ResponseWriter, r *http.Request, body []byte, stream bool) {
	var parts []map[string]interface{}
	if strings.Contains(string(body), "oracle-tool") {
		parts = []map[string]interface{}{{
			"thoughtSignature": "oracle-thought-sig-001",
			"functionCall":     map[string]interface{}{"name": "oracle_lookup", "args": map[string]interface{}{"symbol": "ORCL"}},
		}}
	} else {
		parts = []map[string]interface{}{{"text": "oracle-gemini-ok"}}
	}
	resp := map[string]interface{}{
		"candidates": []map[string]interface{}{{
			"content":      map[string]interface{}{"role": "model", "parts": parts},
			"finishReason": "STOP",
			"index":        0,
		}},
		"usageMetadata": map[string]interface{}{"promptTokenCount": 19, "candidatesTokenCount": 6, "totalTokenCount": 27, "cachedContentTokenCount": 5, "thoughtsTokenCount": 2},
	}
	if stream {
		w.Header().Set("Content-Type", "text/event-stream")
		b, _ := json.Marshal(resp)
		fmt.Fprintf(w, "data: %s\n\n", b)
		if f, ok := w.(http.Flusher); ok {
			f.Flush()
		}
		return
	}
	writeJSON(w, http.StatusOK, resp)
}

func main() {
	addr := flag.String("addr", "127.0.0.1:18500", "listen address (loopback only)")
	flag.Parse()
	srv := &http.Server{
		Addr:              *addr,
		Handler:           &stubServer{},
		ReadHeaderTimeout: 10 * time.Second,
		IdleTimeout:       120 * time.Second,
	}
	log.Printf("[stubupstream] listening on %s", *addr)
	log.Fatal(srv.ListenAndServe())
}
