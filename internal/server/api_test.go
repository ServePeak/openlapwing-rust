package server

import (
	"bytes"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"

	"github.com/openlapwing/openlapwing/internal/adapter"
	"github.com/openlapwing/openlapwing/internal/config"
	"github.com/openlapwing/openlapwing/internal/metrics"
	"github.com/openlapwing/openlapwing/internal/router"
)

func TestAPILogsConfigAndAgents(t *testing.T) {
	tmpDir, err := os.MkdirTemp("", "server_api_test_*")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(tmpDir)

	t.Setenv("HOME", tmpDir)

	cfgPath := filepath.Join(tmpDir, "config.toml")
	_ = os.WriteFile(cfgPath, []byte(`
port = "8088"
default_model = "gemini-4-carbon"
active_providers = ["test"]
[[providers]]
name = "test"
type = "openai_compatible"
api_key = "sk-secret12345678"
models = ["test-model"]
`), 0644)

	cfg, _ := config.LoadConfig(cfgPath)
	dbPath := filepath.Join(tmpDir, "gateway.db")
	mgr, _ := metrics.InitMetrics(dbPath)
	defer mgr.Close()

	r := router.NewRouter(cfg, http.DefaultClient, mgr, adapter.NewRegistry())
	srv := NewServer(cfg, r, mgr, http.DefaultClient, nil, "")
	handler := srv.Routes()

	// 1. GET /api/logs
	w1 := httptest.NewRecorder()
	req1 := httptest.NewRequest("GET", "/api/logs?page=1&page_size=10", nil)
	req1.RemoteAddr = "127.0.0.1:54321"
	handler.ServeHTTP(w1, req1)
	if w1.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d", w1.Code)
	}
	var logsRes map[string]interface{}
	if err := json.Unmarshal(w1.Body.Bytes(), &logsRes); err != nil {
		t.Fatal(err)
	}
	if _, ok := logsRes["items"]; !ok {
		t.Fatal("expected items field in logs response")
	}

	// 2. GET /api/config
	w2 := httptest.NewRecorder()
	req2 := httptest.NewRequest("GET", "/api/config", nil)
	req2.RemoteAddr = "127.0.0.1:54321"
	handler.ServeHTTP(w2, req2)
	if w2.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d", w2.Code)
	}
	var cfgRes map[string]interface{}
	if err := json.Unmarshal(w2.Body.Bytes(), &cfgRes); err != nil {
		t.Fatal(err)
	}
	realCfg := cfgRes["config"].(map[string]interface{})
	provs := realCfg["providers"].([]interface{})
	p0 := provs[0].(map[string]interface{})
	if p0["api_key"] == "sk-secret12345678" {
		t.Fatal("api_key must be masked in GET /api/config")
	}
	lanInfo := cfgRes["lan"].(map[string]interface{})
	if _, ok := lanInfo["allow_lan"]; !ok {
		t.Fatal("expected allow_lan in lan info")
	}

	// 3. GET /api/agents
	w3 := httptest.NewRecorder()
	req3 := httptest.NewRequest("GET", "/api/agents", nil)
	req3.RemoteAddr = "127.0.0.1:54321"
	handler.ServeHTTP(w3, req3)
	if w3.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d", w3.Code)
	}

	// 4. POST /api/agents/apply
	applyBody := []byte(`{"agent":"codex","model":"gemini-4-carbon"}`)
	w4 := httptest.NewRecorder()
	req4 := httptest.NewRequest("POST", "/api/agents/apply", bytes.NewReader(applyBody))
	req4.RemoteAddr = "127.0.0.1:54321"
	req4.Header.Set("Content-Type", "application/json")
	handler.ServeHTTP(w4, req4)
	if w4.Code != http.StatusOK {
		t.Fatalf("apply failed: %s", w4.Body.String())
	}

	// 5. POST /api/agents/test
	testBody := []byte(`{"agent":"codex"}`)
	w5 := httptest.NewRecorder()
	req5 := httptest.NewRequest("POST", "/api/agents/test", bytes.NewReader(testBody))
	req5.RemoteAddr = "127.0.0.1:54321"
	req5.Header.Set("Content-Type", "application/json")
	handler.ServeHTTP(w5, req5)
	if w5.Code != http.StatusOK {
		t.Fatalf("test failed: %s", w5.Body.String())
	}

	// 6. POST /api/agents/restore
	restoreBody := []byte(`{"agent":"codex"}`)
	w6 := httptest.NewRecorder()
	req6 := httptest.NewRequest("POST", "/api/agents/restore", bytes.NewReader(restoreBody))
	req6.RemoteAddr = "127.0.0.1:54321"
	req6.Header.Set("Content-Type", "application/json")
	handler.ServeHTTP(w6, req6)
	if w6.Code != http.StatusOK {
		t.Fatalf("restore failed: %s", w6.Body.String())
	}

	// 7. GET /api/logs/analytics
	_, _ = mgr.DB().Exec(`
		INSERT INTO requests (timestamp, date, hour, client, requested_model, provider, model, prompt_tokens, completion_tokens, total_tokens, duration_ms, success, source)
		VALUES (CURRENT_TIMESTAMP, CURRENT_DATE, '00:00', 'Codex', 'test-model', 'test', 'test-model', 10, 5, 15, 100, 1, 'gateway')
	`)

	wAnalytics := httptest.NewRecorder()
	reqAnalytics := httptest.NewRequest("GET", "/api/logs/analytics?range=all", nil)
	reqAnalytics.RemoteAddr = "127.0.0.1:54321"
	handler.ServeHTTP(wAnalytics, reqAnalytics)
	if wAnalytics.Code != http.StatusOK {
		t.Fatalf("expected 200 for GET /api/logs/analytics, got %d: %s", wAnalytics.Code, wAnalytics.Body.String())
	}
	var anRes map[string]interface{}
	if err := json.Unmarshal(wAnalytics.Body.Bytes(), &anRes); err != nil {
		t.Fatal(err)
	}
	summary := anRes["summary"].(map[string]interface{})
	if int(summary["total_requests"].(float64)) < 1 {
		t.Fatalf("expected summary.total_requests >= 1, got %v", summary)
	}
	if _, ok := anRes["filters"]; !ok {
		t.Fatal("expected filters in analytics response")
	}
}
