package server

import (
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"

	"github.com/openlapwing/openlapwing/internal/adapter"
	"github.com/openlapwing/openlapwing/internal/config"
	"github.com/openlapwing/openlapwing/internal/metrics"
	"github.com/openlapwing/openlapwing/internal/router"
)

func newPricingTestServer(t *testing.T, cfg *config.Config, metricsMgr *metrics.Manager, client *http.Client) *Server {
	t.Helper()
	registry := adapter.NewRegistry()
	s := NewServer(cfg, router.NewRouter(cfg, client, metricsMgr, registry), metricsMgr, client, registry, "")
	s.AttachMetrics(metricsMgr)
	return s
}

func TestFetchModelsPricingPersistsAndExposesInConfig(t *testing.T) {
	tmpDir := t.TempDir()
	t.Setenv("GATEWAY_DATA_DIR", tmpDir)
	t.Setenv("HOME", tmpDir)
	t.Setenv("XDG_CONFIG_HOME", filepath.Join(tmpDir, "xdg"))
	dbPath := filepath.Join(tmpDir, "gateway.db")

	metricsMgr, err := metrics.InitMetrics(dbPath)
	if err != nil {
		t.Fatalf("metrics: %v", err)
	}
	defer metricsMgr.Close()

	client := &http.Client{Transport: responseTransport(func(req *http.Request) (*http.Response, error) {
		body := ""
		switch req.URL.Host {
		case "priced.example":
			body = `{"data":[` +
				`{"id":"paid-model","pricing":{"prompt":"0.000001","completion":"0.000002"}},` +
				`{"id":"free-model","pricing":{"prompt":"0","completion":"0"}}` +
				`]}`
		case "plain.example":
			body = `{"data":[{"id":"plain-model","object":"model"}]}`
		default:
			return &http.Response{
				StatusCode: http.StatusNotFound,
				Header:     make(http.Header),
				Body:       io.NopCloser(strings.NewReader("unexpected host " + req.URL.Host)),
			}, nil
		}
		return &http.Response{
			StatusCode: http.StatusOK,
			Header:     http.Header{"Content-Type": []string{"application/json"}},
			Body:       io.NopCloser(strings.NewReader(body)),
		}, nil
	})}

	cfg := &config.Config{
		DBPath:          dbPath,
		Port:            "8399",
		ActiveProviders: []string{"priced", "plain"},
		Providers: []config.ProviderConfig{
			{Name: "priced", Type: "openai_chat", BaseURL: "https://priced.example/v1", APIKey: "sk-test", Models: []string{"paid-model", "free-model"}},
			{Name: "plain", Type: "openai_chat", BaseURL: "https://plain.example/v1", APIKey: "sk-test", Models: []string{"plain-model"}},
		},
	}
	s := newPricingTestServer(t, cfg, metricsMgr, client)

	fetch := func(name, baseURL string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		payload := `{"name":"` + name + `","type":"openai_chat","base_url":"` + baseURL + `"}`
		s.handleAPIFetchModels(w, httptest.NewRequest(http.MethodPost, "/api/providers/fetch-models", strings.NewReader(payload)))
		return w
	}

	w := fetch("priced", "https://priced.example/v1")
	if w.Code != http.StatusOK {
		t.Fatalf("priced fetch failed: %d %s", w.Code, w.Body.String())
	}
	if !strings.Contains(w.Body.String(), `"model_pricing"`) {
		t.Fatalf("fetch response should include model_pricing: %s", w.Body.String())
	}

	// In-memory config was updated.
	cfgNow := s.ConfigSnapshot()
	var priced *config.ProviderConfig
	for i := range cfgNow.Providers {
		if cfgNow.Providers[i].Name == "priced" {
			priced = &cfgNow.Providers[i]
		}
	}
	if priced == nil {
		t.Fatal("priced provider missing")
	}
	if got := priced.ModelPricing["paid-model"]; got.InputPer1M == nil || *got.InputPer1M != 1 || got.OutputPer1M == nil || *got.OutputPer1M != 2 {
		t.Fatalf("unexpected paid-model pricing: %+v", got)
	}
	if !priced.ModelPricing["free-model"].IsFreeKnown() {
		t.Fatalf("expected free-model known-free, got %+v", priced.ModelPricing["free-model"])
	}

	// GET /api/config exposes the persisted pricing to the web UI.
	wc := httptest.NewRecorder()
	s.handleAPIConfig(wc, newLocalReq(http.MethodGet, "/api/config", nil))
	if wc.Code != http.StatusOK {
		t.Fatalf("config GET failed: %d %s", wc.Code, wc.Body.String())
	}
	var res struct {
		Config struct {
			Providers []config.ProviderConfig `json:"providers"`
		} `json:"config"`
	}
	if err := json.Unmarshal(wc.Body.Bytes(), &res); err != nil {
		t.Fatalf("decode config: %v", err)
	}
	found := false
	for _, p := range res.Config.Providers {
		if p.Name == "priced" {
			found = true
			if p.ModelPricing["paid-model"].InputPer1M == nil || *p.ModelPricing["paid-model"].InputPer1M != 1 {
				t.Fatalf("GET /api/config lost pricing: %+v", p.ModelPricing)
			}
		}
	}
	if !found {
		t.Fatal("priced provider missing from /api/config")
	}

	// Provider without pricing: no crash, no pricing entries.
	w = fetch("plain", "https://plain.example/v1")
	if w.Code != http.StatusOK {
		t.Fatalf("plain fetch failed: %d %s", w.Code, w.Body.String())
	}
	if strings.Contains(w.Body.String(), `"model_pricing"`) {
		t.Fatalf("plain fetch should not include model_pricing: %s", w.Body.String())
	}
	for _, p := range s.ConfigSnapshot().Providers {
		if p.Name == "plain" && len(p.ModelPricing) != 0 {
			t.Fatalf("plain provider should have no pricing, got %+v", p.ModelPricing)
		}
	}
}

func TestFetchModelsContextPersistsAndExposesInConfig(t *testing.T) {
	tmpDir := t.TempDir()
	t.Setenv("GATEWAY_DATA_DIR", tmpDir)
	t.Setenv("HOME", tmpDir)
	t.Setenv("XDG_CONFIG_HOME", filepath.Join(tmpDir, "xdg"))
	dbPath := filepath.Join(tmpDir, "gateway.db")

	metricsMgr, err := metrics.InitMetrics(dbPath)
	if err != nil {
		t.Fatalf("metrics: %v", err)
	}
	defer metricsMgr.Close()

	client := &http.Client{Transport: responseTransport(func(req *http.Request) (*http.Response, error) {
		body := `{"data":[` +
			`{"id":"ctx-model","context_length":128000},` +
			`{"id":"str-model","context_window":"32768"},` +
			`{"id":"nested-model","top_provider":{"context_length":64000}},` +
			`{"id":"no-ctx","object":"model"}` +
			`]}`
		return &http.Response{
			StatusCode: http.StatusOK,
			Header:     http.Header{"Content-Type": []string{"application/json"}},
			Body:       io.NopCloser(strings.NewReader(body)),
		}, nil
	})}

	cfg := &config.Config{
		DBPath:          dbPath,
		Port:            "8399",
		ActiveProviders: []string{"ctx"},
		Providers: []config.ProviderConfig{
			{Name: "ctx", Type: "openai_chat", BaseURL: "https://ctx.example/v1", APIKey: "sk-test", Models: []string{"ctx-model"}},
		},
	}
	s := newPricingTestServer(t, cfg, metricsMgr, client)

	w := httptest.NewRecorder()
	payload := `{"name":"ctx","type":"openai_chat","base_url":"https://ctx.example/v1"}`
	s.handleAPIFetchModels(w, httptest.NewRequest(http.MethodPost, "/api/providers/fetch-models", strings.NewReader(payload)))
	if w.Code != http.StatusOK {
		t.Fatalf("fetch failed: %d %s", w.Code, w.Body.String())
	}
	if !strings.Contains(w.Body.String(), `"model_context"`) {
		t.Fatalf("fetch response should include model_context: %s", w.Body.String())
	}

	ctxs := s.ConfigSnapshot().Providers[0].ModelContext
	if ctxs["ctx-model"] != 128000 || ctxs["str-model"] != 32768 || ctxs["nested-model"] != 64000 {
		t.Fatalf("unexpected provider model_context: %+v", ctxs)
	}
	if _, ok := ctxs["no-ctx"]; ok {
		t.Fatalf("unknown context must not be stored: %+v", ctxs)
	}

	// GET /api/config exposes the persisted context to the web UI.
	wc := httptest.NewRecorder()
	s.handleAPIConfig(wc, newLocalReq(http.MethodGet, "/api/config", nil))
	if wc.Code != http.StatusOK {
		t.Fatalf("config GET failed: %d %s", wc.Code, wc.Body.String())
	}
	var res struct {
		Config struct {
			Providers []config.ProviderConfig `json:"providers"`
		} `json:"config"`
	}
	if err := json.Unmarshal(wc.Body.Bytes(), &res); err != nil {
		t.Fatalf("decode config: %v", err)
	}
	found := false
	for _, p := range res.Config.Providers {
		if p.Name == "ctx" {
			found = true
			if p.ModelContext["ctx-model"] != 128000 {
				t.Fatalf("GET /api/config lost context: %+v", p.ModelContext)
			}
		}
	}
	if !found {
		t.Fatal("ctx provider missing from /api/config")
	}

	// Persisted in SQLite too.
	loaded := &config.Config{}
	if err := config.LoadSecretsAndProvidersFromDB(metricsMgr.DB(), loaded); err != nil {
		t.Fatalf("reload: %v", err)
	}
	if loaded.Providers[0].ModelContext["nested-model"] != 64000 {
		t.Fatalf("model_context not persisted: %+v", loaded.Providers[0].ModelContext)
	}
}

func TestProviderModelsStatusModelFreeRoundTrip(t *testing.T) {
	tmpDir := t.TempDir()
	t.Setenv("GATEWAY_DATA_DIR", tmpDir)
	t.Setenv("HOME", tmpDir)
	t.Setenv("XDG_CONFIG_HOME", filepath.Join(tmpDir, "xdg"))
	dbPath := filepath.Join(tmpDir, "gateway.db")

	metricsMgr, err := metrics.InitMetrics(dbPath)
	if err != nil {
		t.Fatalf("metrics: %v", err)
	}
	defer metricsMgr.Close()

	cfg := &config.Config{
		DBPath:          dbPath,
		Port:            "8399",
		ActiveProviders: []string{"p"},
		Providers: []config.ProviderConfig{
			{
				Name:      "p",
				Type:      "openai_chat",
				BaseURL:   "https://p.example/v1",
				APIKey:    "sk-test",
				Models:    []string{"m1", "m2"},
				ModelFree: map[string]bool{"m1": true, "gone": true},
			},
		},
	}
	s := newPricingTestServer(t, cfg, metricsMgr, http.DefaultClient)

	post := func(payload string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		s.handleAPIProviderModelsStatus(w, httptest.NewRequest(http.MethodPost, "/api/providers/models/status", strings.NewReader(payload)))
		return w
	}

	w := post(`{"provider":"p","models":["m1","m2"],"model_status":{"m1":{"available":true},"m2":{"available":true}},"model_free":{"m1":false,"m2":true},"model_context":{"m1":128000,"m2":200000}}`)
	if w.Code != http.StatusOK {
		t.Fatalf("save failed: %d %s", w.Code, w.Body.String())
	}
	got := s.ConfigSnapshot().Providers[0].ModelFree
	if got["m1"] != false || got["m2"] != true {
		t.Fatalf("unexpected model_free after save: %+v", got)
	}
	if _, ok := got["gone"]; ok {
		t.Fatalf("stale model_free entry was not pruned: %+v", got)
	}
	if ctxs := s.ConfigSnapshot().Providers[0].ModelContext; ctxs["m1"] != 128000 || ctxs["m2"] != 200000 {
		t.Fatalf("unexpected model_context after save: %+v", ctxs)
	}

	// Persisted in SQLite.
	loaded := &config.Config{}
	if err := config.LoadSecretsAndProvidersFromDB(metricsMgr.DB(), loaded); err != nil {
		t.Fatalf("reload: %v", err)
	}
	if loaded.Providers[0].ModelFree["m2"] != true {
		t.Fatalf("model_free not persisted: %+v", loaded.Providers[0].ModelFree)
	}
	if loaded.Providers[0].ModelContext["m1"] != 128000 {
		t.Fatalf("model_context not persisted: %+v", loaded.Providers[0].ModelContext)
	}

	// Dropping a model prunes its override even when model_free is omitted.
	w = post(`{"provider":"p","models":["m1"],"model_status":{"m1":{"available":true}}}`)
	if w.Code != http.StatusOK {
		t.Fatalf("prune save failed: %d %s", w.Code, w.Body.String())
	}
	got = s.ConfigSnapshot().Providers[0].ModelFree
	if len(got) != 1 || got["m1"] != false {
		t.Fatalf("expected only m1 override after prune, got %+v", got)
	}
}

func TestConfigSavePreservesProviderFreeWhenOmitted(t *testing.T) {
	tmpDir := t.TempDir()
	t.Setenv("GATEWAY_DATA_DIR", tmpDir)
	t.Setenv("HOME", tmpDir)
	t.Setenv("XDG_CONFIG_HOME", filepath.Join(tmpDir, "xdg"))
	dbPath := filepath.Join(tmpDir, "gateway.db")

	metricsMgr, err := metrics.InitMetrics(dbPath)
	if err != nil {
		t.Fatalf("metrics: %v", err)
	}
	defer metricsMgr.Close()

	cfg := &config.Config{
		DBPath:          dbPath,
		Host:            "127.0.0.1",
		Port:            "8399",
		ActiveProviders: []string{"p"},
		Providers: []config.ProviderConfig{
			{
				Name:    "p",
				Type:    "openai_chat",
				BaseURL: "https://p.example/v1",
				APIKey:  "sk-test",
				Models:  []string{"m1"},
				Free:    config.BoolPtr(true),
			},
		},
	}
	s := newPricingTestServer(t, cfg, metricsMgr, http.DefaultClient)

	post := func(payload string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		s.handleAPIConfig(w, newLocalReq(http.MethodPost, "/api/config", strings.NewReader(payload)))
		return w
	}

	// The provider object omits free: the stored value must survive.
	w := post(`{"providers":[{"name":"p","type":"openai_chat","base_url":"https://p.example/v1","api_key":"sk-test","models":["m1"]}]}`)
	if w.Code != http.StatusOK {
		t.Fatalf("config save failed: %d %s", w.Code, w.Body.String())
	}
	if got := s.ConfigSnapshot().Providers[0].Free; got == nil || !*got {
		t.Fatalf("omitted provider free was not preserved: %+v", got)
	}

	// An explicit value replaces it.
	w = post(`{"providers":[{"name":"p","type":"openai_chat","base_url":"https://p.example/v1","api_key":"sk-test","models":["m1"],"free":false}]}`)
	if w.Code != http.StatusOK {
		t.Fatalf("config save failed: %d %s", w.Code, w.Body.String())
	}
	if got := s.ConfigSnapshot().Providers[0].Free; got == nil || *got {
		t.Fatalf("explicit provider free=false was not applied: %+v", got)
	}

	loaded := &config.Config{}
	if err := config.LoadSecretsAndProvidersFromDB(metricsMgr.DB(), loaded); err != nil {
		t.Fatalf("reload: %v", err)
	}
	if loaded.Providers[0].Free == nil || *loaded.Providers[0].Free {
		t.Fatalf("provider free not persisted: %+v", loaded.Providers[0].Free)
	}
}

func TestProviderModelsStatusProviderFreeRoundTrip(t *testing.T) {
	tmpDir := t.TempDir()
	t.Setenv("GATEWAY_DATA_DIR", tmpDir)
	t.Setenv("HOME", tmpDir)
	t.Setenv("XDG_CONFIG_HOME", filepath.Join(tmpDir, "xdg"))
	dbPath := filepath.Join(tmpDir, "gateway.db")

	metricsMgr, err := metrics.InitMetrics(dbPath)
	if err != nil {
		t.Fatalf("metrics: %v", err)
	}
	defer metricsMgr.Close()

	cfg := &config.Config{
		DBPath:          dbPath,
		Port:            "8399",
		ActiveProviders: []string{"p"},
		Providers: []config.ProviderConfig{
			{
				Name:    "p",
				Type:    "openai_chat",
				BaseURL: "https://p.example/v1",
				APIKey:  "sk-test",
				Models:  []string{"m1", "m2"},
				Free:    config.BoolPtr(true),
			},
		},
	}
	s := newPricingTestServer(t, cfg, metricsMgr, http.DefaultClient)

	post := func(payload string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		s.handleAPIProviderModelsStatus(w, httptest.NewRequest(http.MethodPost, "/api/providers/models/status", strings.NewReader(payload)))
		return w
	}

	w := post(`{"provider":"p","models":["m1","m2"],"model_status":{"m1":{"available":true}},"free":false}`)
	if w.Code != http.StatusOK {
		t.Fatalf("save failed: %d %s", w.Code, w.Body.String())
	}
	if got := s.ConfigSnapshot().Providers[0].Free; got == nil || *got {
		t.Fatalf("expected provider free=false, got %+v", got)
	}

	// Omitted free leaves the value unchanged.
	w = post(`{"provider":"p","models":["m1","m2"],"model_status":{"m1":{"available":true}}}`)
	if w.Code != http.StatusOK {
		t.Fatalf("save failed: %d %s", w.Code, w.Body.String())
	}
	if got := s.ConfigSnapshot().Providers[0].Free; got == nil || *got {
		t.Fatalf("omitted free should keep false, got %+v", got)
	}

	// Explicit null clears back to auto.
	w = post(`{"provider":"p","models":["m1","m2"],"model_status":{"m1":{"available":true}},"free":null}`)
	if w.Code != http.StatusOK {
		t.Fatalf("save failed: %d %s", w.Code, w.Body.String())
	}
	if got := s.ConfigSnapshot().Providers[0].Free; got != nil {
		t.Fatalf("expected provider free cleared, got %+v", got)
	}

	// Persisted in SQLite.
	w = post(`{"provider":"p","models":["m1","m2"],"model_status":{"m1":{"available":true}},"free":true}`)
	if w.Code != http.StatusOK {
		t.Fatalf("save failed: %d %s", w.Code, w.Body.String())
	}
	loaded := &config.Config{}
	if err := config.LoadSecretsAndProvidersFromDB(metricsMgr.DB(), loaded); err != nil {
		t.Fatalf("reload: %v", err)
	}
	if loaded.Providers[0].Free == nil || !*loaded.Providers[0].Free {
		t.Fatalf("provider free not persisted: %+v", loaded.Providers[0].Free)
	}
}
