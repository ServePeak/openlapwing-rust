package server

import (
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/openlapwing/openlapwing/internal/adapter"
	"github.com/openlapwing/openlapwing/internal/config"
	"github.com/openlapwing/openlapwing/internal/metrics"
	"github.com/openlapwing/openlapwing/internal/router"
)

type capturedUpstreamRequest struct {
	header string
	body   map[string]interface{}
}

// TestE2ECustomRequestFieldsReachUpstream is the end-to-end regression for
// providers whose custom request fields (e.g. Kado's safety_identifier) were
// configured in the UI but never reached the upstream. It boots the real HTTP
// server with an isolated HOME/GATEWAY_DATA_DIR, saves the provider through
// POST /api/config (the same path the provider drawer uses), then sends real
// streaming and non-streaming chat completions through the gateway and asserts
// the mock upstream received both the custom header and the custom body field.
func TestE2ECustomRequestFieldsReachUpstream(t *testing.T) {
	tmp := t.TempDir()
	homeDir := filepath.Join(tmp, "home")
	dataDir := filepath.Join(tmp, "data")
	xdgDir := filepath.Join(homeDir, ".config")
	for _, d := range []string{homeDir, dataDir, xdgDir} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	t.Setenv("HOME", homeDir)
	t.Setenv("XDG_CONFIG_HOME", xdgDir)
	t.Setenv("GATEWAY_DATA_DIR", dataDir)

	var mu sync.Mutex
	var captured []capturedUpstreamRequest

	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		raw, _ := io.ReadAll(r.Body)
		var body map[string]interface{}
		_ = json.Unmarshal(raw, &body)
		mu.Lock()
		captured = append(captured, capturedUpstreamRequest{
			header: r.Header.Get("X-Kado-Test"),
			body:   body,
		})
		mu.Unlock()

		w.Header().Set("Content-Type", "application/json")
		if stream, _ := body["stream"].(bool); stream {
			w.Header().Set("Content-Type", "text/event-stream")
			_, _ = io.WriteString(w, strings.Join([]string{
				`data: {"id":"chatcmpl-1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"pong"}}]}`,
				`data: {"id":"chatcmpl-1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}`,
				`data: [DONE]`,
				"",
			}, "\n\n"))
			return
		}
		_, _ = io.WriteString(w, `{"id":"chatcmpl-1","object":"chat.completion","model":"kado","choices":[{"index":0,"message":{"role":"assistant","content":"pong"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}`)
	}))
	defer upstream.Close()

	dbPath := filepath.Join(dataDir, "gateway.db")
	cfgPath := filepath.Join(dataDir, "config.toml")
	mm, err := metrics.InitMetrics(dbPath)
	if err != nil {
		t.Fatalf("InitMetrics: %v", err)
	}
	defer mm.Close()

	seedCfg := &config.Config{
		Host:            "127.0.0.1",
		Port:            "8399",
		DBPath:          dbPath,
		ActiveProviders: []string{"kado"},
		Providers:       []config.ProviderConfig{},
	}
	if err := config.SaveSecretsAndProvidersToDB(mm.DB(), dbPath, seedCfg, false); err != nil {
		t.Fatalf("seed db: %v", err)
	}
	if err := config.SaveConfig(cfgPath, seedCfg); err != nil {
		t.Fatalf("seed config.toml: %v", err)
	}

	client := upstream.Client()
	reg := adapter.NewRegistry()
	rt := router.NewRouter(seedCfg, client, mm, reg)
	srv := NewServer(seedCfg, rt, mm, client, reg, cfgPath)
	live := httptest.NewServer(srv.Routes())
	defer live.Close()

	do := func(path, body string) (*http.Response, []byte) {
		t.Helper()
		req, err := http.NewRequest(http.MethodPost, live.URL+path, strings.NewReader(body))
		if err != nil {
			t.Fatal(err)
		}
		req.RemoteAddr = "127.0.0.1:54321"
		req.Header.Set("Content-Type", "application/json")
		resp, err := live.Client().Do(req)
		if err != nil {
			t.Fatalf("POST %s: %v", path, err)
		}
		defer resp.Body.Close()
		raw, _ := io.ReadAll(resp.Body)
		return resp, raw
	}

	// Save the provider exactly like the provider drawer: full config through
	// POST /api/config, with custom headers and custom body fields.
	providerJSON := `{
		"name": "kado",
		"type": "openai_chat",
		"base_url": "` + upstream.URL + `",
		"api_key": "kado-secret-key",
		"models": ["kado"],
		"custom_headers": {"X-Kado-Test": "present"},
		"custom_body": {"safety_identifier": "usr_abc123"}
	}`
	cfgJSON := `{"host":"127.0.0.1","port":"8399","db_path":` + quoteJSON(dbPath) + `,
		"active_providers":["kado"],"providers":[` + providerJSON + `]}`
	resp, raw := do("/api/config", cfgJSON)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("POST /api/config failed: %d %s", resp.StatusCode, string(raw))
	}

	// The saved provider must survive the SQLite round-trip.
	reloaded := &config.Config{}
	if err := config.LoadSecretsAndProvidersFromDB(mm.DB(), reloaded); err != nil {
		t.Fatalf("reload from db: %v", err)
	}
	if len(reloaded.Providers) != 1 {
		t.Fatalf("expected 1 persisted provider, got %+v", reloaded.Providers)
	}
	saved := reloaded.Providers[0]
	if saved.CustomHeaders["X-Kado-Test"] != "present" || string(saved.CustomBody["safety_identifier"]) != `"usr_abc123"` {
		t.Fatalf("custom request fields lost in SQLite persistence: headers=%v body=%v", saved.CustomHeaders, saved.CustomBody)
	}

	checkCaptured := func(label string, wantStream bool) {
		t.Helper()
		mu.Lock()
		defer mu.Unlock()
		if len(captured) == 0 {
			t.Fatalf("%s: upstream received no request", label)
		}
		last := captured[len(captured)-1]
		if last.header != "present" {
			t.Fatalf("%s: custom header missing at upstream (got %q)", label, last.header)
		}
		if got := last.body["safety_identifier"]; got != "usr_abc123" {
			t.Fatalf("%s: custom body field missing at upstream (got %v, body=%v)", label, got, last.body)
		}
		if stream, _ := last.body["stream"].(bool); stream != wantStream {
			t.Fatalf("%s: expected stream=%v at upstream, got body=%v", label, wantStream, last.body)
		}
	}

	resp, raw = do("/v1/chat/completions", `{"model":"kado","messages":[{"role":"user","content":"ping"}],"stream":false}`)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("non-streaming chat failed: %d %s", resp.StatusCode, string(raw))
	}
	checkCaptured("non-streaming", false)

	resp, raw = do("/v1/chat/completions", `{"model":"kado","messages":[{"role":"user","content":"ping"}],"stream":true}`)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("streaming chat failed: %d %s", resp.StatusCode, string(raw))
	}
	checkCaptured("streaming", true)

	// The per-model Test button in the drawer must also carry the provider's
	// custom request fields; otherwise providers that require them fail only
	// when tested.
	before := len(captured)
	resp, raw = do("/api/models/test", `{"provider":"kado","type":"openai_chat","base_url":`+quoteJSON(upstream.URL)+`,"model":"kado"}`)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("model test failed: %d %s", resp.StatusCode, string(raw))
	}
	mu.Lock()
	if len(captured) != before+1 {
		mu.Unlock()
		t.Fatalf("model test did not reach upstream (captured %d -> %d)", before, len(captured))
	}
	mu.Unlock()
	checkCaptured("model test", false)

	// Unsaved Add-form values are sent explicitly and must override stored ones.
	resp, raw = do("/api/models/test", `{"provider":"kado","type":"openai_chat","base_url":`+quoteJSON(upstream.URL)+`,"model":"kado","custom_headers":{"X-Kado-Test":"from-request"},"custom_body":{"safety_identifier":"usr_from_request"}}`)
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("model test with explicit custom fields failed: %d %s", resp.StatusCode, string(raw))
	}
	mu.Lock()
	last := captured[len(captured)-1]
	mu.Unlock()
	if last.header != "from-request" || last.body["safety_identifier"] != "usr_from_request" {
		t.Fatalf("explicit custom request fields were not forwarded: header=%q body=%v", last.header, last.body)
	}
}

func quoteJSON(s string) string {
	b, _ := json.Marshal(s)
	return string(b)
}
