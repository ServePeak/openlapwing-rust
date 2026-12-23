package adapter

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/openlapwing/openlapwing/internal/config"
	"github.com/openlapwing/openlapwing/internal/model"
)

func TestApplyCustomHeadersAndBody(t *testing.T) {
	req, _ := http.NewRequest(http.MethodPost, "https://up.example/v1/chat/completions", nil)
	prov := config.ProviderConfig{
		CustomHeaders: map[string]string{
			"X-Custom":      "yes",
			"Authorization": "Bearer user-override",
			"Host":          "evil.example",
			"X-Inject":      "a\r\nX-Evil: 1",
		},
	}
	ApplyCustomHeaders(req, prov)
	if req.Header.Get("X-Custom") != "yes" {
		t.Fatalf("custom header not applied: %v", req.Header)
	}
	if req.Header.Get("Authorization") != "Bearer user-override" {
		t.Fatalf("Authorization override not applied: %v", req.Header)
	}
	if req.Header.Get("Host") != "" || req.Header.Get("X-Inject") != "" || req.Header.Get("X-Evil") != "" {
		t.Fatalf("forbidden/injected headers must be skipped: %v", req.Header)
	}

	body := []byte(`{"model":"orig","temperature":0.1}`)
	merged, err := ApplyCustomBody(body, map[string]json.RawMessage{
		"temperature": json.RawMessage("0.2"),
		"extra":       json.RawMessage(`{"a":1}`),
	})
	if err != nil {
		t.Fatalf("merge: %v", err)
	}
	var got map[string]any
	if err := json.Unmarshal(merged, &got); err != nil {
		t.Fatalf("merged body is not valid JSON: %v (%s)", err, merged)
	}
	if got["temperature"] != 0.2 || got["model"] != "orig" {
		t.Fatalf("unexpected merged body: %v", got)
	}
	if extra, ok := got["extra"].(map[string]any); !ok || extra["a"] != float64(1) {
		t.Fatalf("nested custom body lost: %v", got["extra"])
	}

	// Empty customization must not alter the request at all.
	same, err := ApplyCustomBody(body, nil)
	if err != nil || string(same) != string(body) {
		t.Fatalf("empty custom body changed payload: %s (err %v)", same, err)
	}
	if _, err := ApplyCustomBody([]byte(`not-json`), map[string]json.RawMessage{"a": json.RawMessage("1")}); err == nil {
		t.Fatal("expected error merging into a non-JSON body")
	}
	if _, err := ApplyCustomBody(body, map[string]json.RawMessage{"a": json.RawMessage("nope")}); err == nil {
		t.Fatal("expected error for invalid custom JSON")
	}
}

func TestOpenAICompatibleCustomRequestAndEmptyAPIKey(t *testing.T) {
	var gotAuth, gotCustom string
	var gotBody map[string]any
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotAuth = r.Header.Get("Authorization")
		gotCustom = r.Header.Get("X-Custom")
		_ = json.NewDecoder(r.Body).Decode(&gotBody)
		w.Header().Set("Content-Type", "application/json")
		_, _ = io.WriteString(w, `{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}`)
	}))
	defer upstream.Close()

	prov := config.ProviderConfig{
		Name:    "keyless",
		Type:    "openai_chat",
		BaseURL: upstream.URL + "/v1",
		CustomHeaders: map[string]string{
			"X-Custom": "yes",
		},
		CustomBody: map[string]json.RawMessage{
			"temperature": json.RawMessage("0.2"),
			"model":       json.RawMessage(`"override-model"`),
		},
	}
	res, err := (&OpenAICompatibleAdapter{}).Execute(context.Background(), upstream.Client(), prov, "orig-model", model.CodexRequest{
		Messages: []model.ChatMessage{{Role: "user", Content: "hi"}},
	})
	if err != nil {
		t.Fatalf("execute: %v", err)
	}
	if res == nil {
		t.Fatal("expected a result")
	}
	if gotAuth != "" {
		t.Fatalf("empty API key must not send an Authorization header, got %q", gotAuth)
	}
	if gotCustom != "yes" {
		t.Fatalf("custom header did not reach upstream: %q", gotCustom)
	}
	if gotBody["temperature"] != 0.2 {
		t.Fatalf("custom body field missing/overridden wrong: %v", gotBody)
	}
	if gotBody["model"] != "override-model" {
		t.Fatalf("custom body should override adapter defaults: %v", gotBody["model"])
	}
}
