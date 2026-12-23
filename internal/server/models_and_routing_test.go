package server

import (
	"bytes"
	"encoding/json"
	"io"
	"math"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"

	"github.com/openlapwing/openlapwing/internal/adapter"
	"github.com/openlapwing/openlapwing/internal/config"
	"github.com/openlapwing/openlapwing/internal/metrics"
	"github.com/openlapwing/openlapwing/internal/router"
)

func TestModelsMultiProviderAggregation(t *testing.T) {
	tmpDir, err := os.MkdirTemp("", "models_test_*")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(tmpDir)

	cfg := &config.Config{
		Port:            "8088",
		DefaultModel:    "gemini-3.8-flash",
		ActiveProviders: []string{"gcp", "aistudio"},
		Providers: []config.ProviderConfig{
			{
				Name:   "gcp",
				Type:   "gcp_vertex_ai",
				APIKey: "test-gcp-key",
				Models: []string{"gemini-3.8-flash", "gemini-4-carbon", "untested-gemini"},
				ModelStatus: map[string]config.ModelHealth{
					"gemini-3.8-flash": {Available: true, LatencyMs: 120},
					"gemini-4-carbon":  {Available: true, LatencyMs: 220},
				},
			},
			{
				Name:   "aistudio",
				Type:   "google_ai_studio",
				APIKey: "test-ai-key",
				Models: []string{"gemini-3.8-flash", "gemini-2.5-pro"},
				ModelStatus: map[string]config.ModelHealth{
					"gemini-3.8-flash": {Available: true, LatencyMs: 150},
					"gemini-2.5-pro":   {Available: true, LatencyMs: 190},
				},
			},
			{
				Name:   "inactive-prov",
				Type:   "openai_compatible",
				APIKey: "test-inactive-key",
				Models: []string{"gpt-4o"},
				ModelStatus: map[string]config.ModelHealth{
					"gpt-4o": {Available: true},
				},
			},
		},
	}

	mgr, _ := metrics.InitMetrics(filepath.Join(tmpDir, "test.db"))
	defer mgr.Close()

	r := router.NewRouter(cfg, http.DefaultClient, mgr, adapter.NewRegistry())
	srv := NewServer(cfg, r, mgr, http.DefaultClient, nil, "")
	handler := srv.Routes()

	w := httptest.NewRecorder()
	req := httptest.NewRequest("GET", "/v1/models", nil)
	handler.ServeHTTP(w, req)
	if w.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d", w.Code)
	}

	var res struct {
		Object string                   `json:"object"`
		Data   []map[string]interface{} `json:"data"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &res); err != nil {
		t.Fatal(err)
	}

	foundShared := false
	for _, m := range res.Data {
		if m["id"] == "gemini-3.8-flash" {
			foundShared = true
			provs, ok := m["providers"].([]interface{})
			if !ok {
				t.Fatalf("expected providers array, got %v", m["providers"])
			}
			if len(provs) != 2 || provs[0] != "gcp" || provs[1] != "aistudio" {
				t.Fatalf("unexpected providers list for shared model: %v", provs)
			}
		}
		if m["id"] == "gpt-4o" {
			t.Fatalf("inactive provider model should not appear in default /v1/models")
		}
		if m["id"] == "untested-gemini" {
			t.Fatalf("untested model should not appear in default /v1/models")
		}
	}
	if !foundShared {
		t.Fatalf("gemini-3.8-flash not found in models list")
	}

	wAll := httptest.NewRecorder()
	reqAll := httptest.NewRequest("GET", "/v1/models?all=true", nil)
	handler.ServeHTTP(wAll, reqAll)
	var resAll struct {
		Data []map[string]interface{} `json:"data"`
	}
	_ = json.Unmarshal(wAll.Body.Bytes(), &resAll)
	foundInactive := false
	for _, m := range resAll.Data {
		if m["id"] == "gpt-4o" {
			foundInactive = true
			break
		}
	}
	if !foundInactive {
		t.Fatalf("expected gpt-4o with all=true")
	}

	wSingle := httptest.NewRecorder()
	reqSingle := httptest.NewRequest("GET", "/v1/models/gemini-3.8-flash", nil)
	handler.ServeHTTP(wSingle, reqSingle)
	if wSingle.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d", wSingle.Code)
	}
	var singleModel map[string]interface{}
	_ = json.Unmarshal(wSingle.Body.Bytes(), &singleModel)
	provs, ok := singleModel["providers"].([]interface{})
	if !ok || len(provs) != 2 {
		t.Fatalf("single model lookup providers mismatch: %v", singleModel["providers"])
	}
}

type mockTransport struct {
	roundTripFunc func(req *http.Request) (*http.Response, error)
}

func (m *mockTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	return m.roundTripFunc(req)
}

func TestForcedRoutingWithHeader(t *testing.T) {
	tmpDir, err := os.MkdirTemp("", "routing_test_*")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(tmpDir)

	var p1Calls int32
	var p2Calls int32

	mockClient := &http.Client{
		Transport: &mockTransport{
			roundTripFunc: func(req *http.Request) (*http.Response, error) {
				urlStr := req.URL.String()
				if bytes.Contains([]byte(urlStr), []byte("mock-p1")) {
					atomic.AddInt32(&p1Calls, 1)
					respBody := `{"id":"chat-p1","choices":[{"message":{"role":"assistant","content":"from p1"}}]}`
					return &http.Response{
						StatusCode: http.StatusOK,
						Header:     make(http.Header),
						Body:       io.NopCloser(bytes.NewBufferString(respBody)),
					}, nil
				}
				if bytes.Contains([]byte(urlStr), []byte("mock-p2")) {
					atomic.AddInt32(&p2Calls, 1)
					respBody := `{"id":"chat-p2","choices":[{"message":{"role":"assistant","content":"from p2"}}]}`
					return &http.Response{
						StatusCode: http.StatusOK,
						Header:     make(http.Header),
						Body:       io.NopCloser(bytes.NewBufferString(respBody)),
					}, nil
				}
				if bytes.Contains([]byte(urlStr), []byte("mock-fail")) {
					return &http.Response{
						StatusCode: http.StatusInternalServerError,
						Header:     make(http.Header),
						Body:       io.NopCloser(bytes.NewBufferString(`{"error":"mock fail"}`)),
					}, nil
				}
				return &http.Response{
					StatusCode: http.StatusNotFound,
					Header:     make(http.Header),
					Body:       io.NopCloser(bytes.NewBufferString("not found")),
				}, nil
			},
		},
	}

	cfg := &config.Config{
		Port:            "8088",
		DefaultModel:    "m1",
		ActiveProviders: []string{"provider1", "provider2"},
		Providers: []config.ProviderConfig{
			{
				Name:    "provider1",
				Type:    "openai_compatible",
				BaseURL: "http://mock-p1",
				Models:  []string{"m1"},
			},
			{
				Name:    "provider2",
				Type:    "openai_compatible",
				BaseURL: "http://mock-p2",
				Models:  []string{"m1", "m2"},
			},
		},
	}

	mgr, _ := metrics.InitMetrics(filepath.Join(tmpDir, "test.db"))
	defer mgr.Close()

	r := router.NewRouter(cfg, mockClient, mgr, adapter.NewRegistry())
	srv := NewServer(cfg, r, mgr, mockClient, nil, "")
	handler := srv.Routes()

	// Default routing hits provider1 (first in active_providers).
	body := bytes.NewBufferString(`{"model":"m1","messages":[{"role":"user","content":"hi"}]}`)
	w := httptest.NewRecorder()
	req := httptest.NewRequest("POST", "/v1/chat/completions", body)
	handler.ServeHTTP(w, req)
	if w.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d: %s", w.Code, w.Body.String())
	}
	if atomic.LoadInt32(&p1Calls) != 1 || atomic.LoadInt32(&p2Calls) != 0 {
		t.Fatalf("expected 1 call to p1, 0 to p2, got p1=%d p2=%d", p1Calls, p2Calls)
	}

	body2 := bytes.NewBufferString(`{"model":"m1","messages":[{"role":"user","content":"hi"}]}`)
	w2 := httptest.NewRecorder()
	req2 := httptest.NewRequest("POST", "/v1/chat/completions", body2)
	req2.Header.Set("X-Target-Provider", "provider2")
	handler.ServeHTTP(w2, req2)
	if w2.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d: %s", w2.Code, w2.Body.String())
	}
	if atomic.LoadInt32(&p1Calls) != 1 || atomic.LoadInt32(&p2Calls) != 1 {
		t.Fatalf("expected 1 call to p1, 1 to p2, got p1=%d p2=%d", p1Calls, p2Calls)
	}

	body3 := bytes.NewBufferString(`{"model":"m1","input":"hi"}`)
	w3 := httptest.NewRecorder()
	req3 := httptest.NewRequest("POST", "/v1/responses", body3)
	req3.Header.Set("X-Provider", "provider2")
	handler.ServeHTTP(w3, req3)
	if w3.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d: %s", w3.Code, w3.Body.String())
	}
	if atomic.LoadInt32(&p2Calls) != 2 {
		t.Fatalf("expected 2 calls to p2, got %d", p2Calls)
	}

	body4 := bytes.NewBufferString(`{"model":"m1","messages":[{"role":"user","content":"hi"}]}`)
	w4 := httptest.NewRecorder()
	req4 := httptest.NewRequest("POST", "/v1/chat/completions", body4)
	req4.Header.Set("X-Target-Provider", "not-exist")
	handler.ServeHTTP(w4, req4)
	if w4.Code == http.StatusOK {
		t.Fatalf("expected error for non-existent target provider, got 200")
	}

	// Explicit target provider errors must not fall back.
	cfg.Providers = append(cfg.Providers, config.ProviderConfig{
		Name:    "failing-prov",
		Type:    "openai_compatible",
		BaseURL: "http://mock-fail",
		Models:  []string{"m1"},
	})
	p1Before := atomic.LoadInt32(&p1Calls)
	body5 := bytes.NewBufferString(`{"model":"m1","messages":[{"role":"user","content":"hi"}]}`)
	w5 := httptest.NewRecorder()
	req5 := httptest.NewRequest("POST", "/v1/chat/completions", body5)
	req5.Header.Set("X-Target-Provider", "failing-prov")
	handler.ServeHTTP(w5, req5)
	if w5.Code == http.StatusOK {
		t.Fatalf("expected error from failing provider, got 200")
	}
	if atomic.LoadInt32(&p1Calls) != p1Before {
		t.Fatalf("fallback was triggered even though X-Target-Provider was specified!")
	}

	// Playground must not fall back on unknown models or target provider errors.
	body6 := bytes.NewBufferString(`{"model":"non-existent-model","messages":[{"role":"user","content":"hi"}]}`)
	w6 := httptest.NewRecorder()
	req6 := httptest.NewRequest("POST", "/api/playground/chat", body6)
	req6.RemoteAddr = "127.0.0.1:54321"
	handler.ServeHTTP(w6, req6)
	if w6.Code == http.StatusOK {
		t.Fatalf("playground unexpectedly fell back for unknown model and returned 200: %s", w6.Body.String())
	}

	p1CallsBefore := atomic.LoadInt32(&p1Calls)
	body7 := bytes.NewBufferString(`{"model":"m1","messages":[{"role":"user","content":"hi"}]}`)
	w7 := httptest.NewRecorder()
	req7 := httptest.NewRequest("POST", "/api/playground/chat", body7)
	req7.RemoteAddr = "127.0.0.1:54321"
	req7.Header.Set("X-Target-Provider", "failing-prov")
	handler.ServeHTTP(w7, req7)
	if w7.Code == http.StatusOK {
		t.Fatalf("playground should not return 200 when target provider fails")
	}
	if atomic.LoadInt32(&p1Calls) != p1CallsBefore {
		t.Fatalf("playground fell back to p1 when target provider failed")
	}
}

func TestModelsEndpointAdvertisesContextAndPricing(t *testing.T) {
	tmpDir, err := os.MkdirTemp("", "models_meta_test_*")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(tmpDir)

	in1, out2 := 1.0, 2.0
	in05, out08 := 0.5, 0.8

	cfg := &config.Config{
		Port:            "8088",
		ActiveProviders: []string{"prov-a", "prov-b"},
		Providers: []config.ProviderConfig{
			{
				Name:   "prov-a",
				Type:   "openai_compatible",
				APIKey: "test-key-a",
				Models: []string{"shared-model"},
				ModelStatus: map[string]config.ModelHealth{
					"shared-model": {Available: true, LatencyMs: 120},
				},
				ModelContext: map[string]int{"shared-model": 128000},
				ModelPricing: map[string]config.ModelPrice{
					"shared-model": {InputPer1M: &in1, OutputPer1M: &out2},
				},
			},
			{
				Name:   "prov-b",
				Type:   "openai_compatible",
				APIKey: "test-key-b",
				Models: []string{"shared-model", "unknown-model"},
				ModelStatus: map[string]config.ModelHealth{
					"shared-model":  {Available: true, LatencyMs: 80},
					"unknown-model": {Available: true, LatencyMs: 90},
				},
				ModelContext: map[string]int{"shared-model": 200000},
				ModelPricing: map[string]config.ModelPrice{
					"shared-model": {InputPer1M: &in05, OutputPer1M: &out08},
				},
			},
		},
	}

	cfg.Routes = []config.RouteConfig{{
		ID:      "meta-route",
		Enabled: config.BoolPtr(true),
		Targets: []config.RouteTarget{{Provider: "prov-b", Model: "shared-model"}},
	}}

	mgr, _ := metrics.InitMetrics(filepath.Join(tmpDir, "test.db"))
	defer mgr.Close()
	r := router.NewRouter(cfg, http.DefaultClient, mgr, adapter.NewRegistry())
	srv := NewServer(cfg, r, mgr, http.DefaultClient, nil, "")
	handler := srv.Routes()

	w := httptest.NewRecorder()
	handler.ServeHTTP(w, httptest.NewRequest("GET", "/v1/models", nil))
	if w.Code != http.StatusOK {
		t.Fatalf("expected 200, got %d", w.Code)
	}
	var res struct {
		Object string                   `json:"object"`
		Data   []map[string]interface{} `json:"data"`
		Models []map[string]interface{} `json:"models"`
	}
	if err := json.Unmarshal(w.Body.Bytes(), &res); err != nil {
		t.Fatal(err)
	}

	find := func(id string) map[string]interface{} {
		for _, m := range res.Data {
			if m["id"] == id {
				return m
			}
		}
		return nil
	}

	shared := find("shared-model")
	if shared == nil {
		t.Fatal("shared-model missing from /v1/models")
	}
	// Existing fields must stay unchanged.
	if shared["object"] != "model" || shared["owned_by"] == nil {
		t.Fatalf("existing fields changed: %v", shared)
	}
	if provs, ok := shared["providers"].([]interface{}); !ok || len(provs) != 2 {
		t.Fatalf("providers field changed: %v", shared["providers"])
	}
	// Max context across providers.
	for _, k := range []string{"context_length", "context_window", "max_input_tokens"} {
		if got, ok := shared[k].(float64); !ok || int(got) != 200000 {
			t.Fatalf("%s: expected 200000, got %v", k, shared[k])
		}
	}
	// Cheapest price across providers (prov-b).
	if got := shared["input_price_per_1m"].(float64); got != 0.5 {
		t.Fatalf("input_price_per_1m: expected 0.5, got %v", got)
	}
	if got := shared["output_price_per_1m"].(float64); got != 0.8 {
		t.Fatalf("output_price_per_1m: expected 0.8, got %v", got)
	}
	pricing, ok := shared["pricing"].(map[string]interface{})
	if !ok {
		t.Fatalf("pricing object missing: %v", shared["pricing"])
	}
	if got := pricing["prompt"].(float64); math.Abs(got-0.5/1e6) > 1e-12 {
		t.Fatalf("pricing.prompt: expected %v, got %v", 0.5/1e6, got)
	}
	if got := pricing["completion"].(float64); math.Abs(got-0.8/1e6) > 1e-12 {
		t.Fatalf("pricing.completion: expected %v, got %v", 0.8/1e6, got)
	}

	// Unknown metadata is omitted entirely.
	unknown := find("unknown-model")
	if unknown == nil {
		t.Fatal("unknown-model missing from /v1/models")
	}
	for _, k := range []string{"context_length", "context_window", "max_input_tokens", "pricing", "input_price_per_1m", "output_price_per_1m"} {
		if _, present := unknown[k]; present {
			t.Fatalf("unknown-model should omit %s, got %v", k, unknown[k])
		}
	}

	// Route entries resolve their targets' metadata too.
	routeEntry := find("meta-route")
	if routeEntry == nil {
		t.Fatal("meta-route missing from /v1/models")
	}
	if got, ok := routeEntry["context_length"].(float64); !ok || int(got) != 200000 {
		t.Fatalf("route context_length: expected 200000, got %v", routeEntry["context_length"])
	}
	if got, ok := routeEntry["input_price_per_1m"].(float64); !ok || got != 0.5 {
		t.Fatalf("route input_price_per_1m: expected 0.5, got %v", routeEntry["input_price_per_1m"])
	}

	// Gemini-style listing advertises inputTokenLimit from the same aggregation.
	var geminiShared map[string]interface{}
	for _, m := range res.Models {
		if m["baseModelId"] == "shared-model" {
			geminiShared = m
		}
	}
	if geminiShared == nil {
		t.Fatal("shared-model missing from gemini-style models list")
	}
	if got, ok := geminiShared["inputTokenLimit"].(float64); !ok || int(got) != 200000 {
		t.Fatalf("inputTokenLimit: expected 200000, got %v", geminiShared["inputTokenLimit"])
	}
}

func TestRouteContextUsesMinimumKnownTarget(t *testing.T) {
	cfg := &config.Config{
		ActiveProviders: []string{"p-1m", "p-128k", "p-64k", "p-unknown"},
		Providers: []config.ProviderConfig{
			{Name: "p-1m", Type: "openai_compatible", Models: []string{"m-1m"}, ModelContext: map[string]int{"m-1m": 1048576}},
			{Name: "p-128k", Type: "openai_compatible", Models: []string{"m-128k"}, ModelContext: map[string]int{"m-128k": 128000}},
			{Name: "p-64k", Type: "openai_compatible", Models: []string{"m-64k"}, ModelContext: map[string]int{"m-64k": 64000}},
			{Name: "p-unknown", Type: "openai_compatible", Models: []string{"m-unknown"}},
		},
		Routes: []config.RouteConfig{
			{
				ID:      "mixed",
				Enabled: config.BoolPtr(true),
				Targets: []config.RouteTarget{
					{Provider: "p-1m", Model: "m-1m"},
					{Provider: "p-128k", Model: "m-128k"},
					{Provider: "p-unknown", Model: "m-unknown"},
					// Disabled targets must not influence the aggregate.
					{Provider: "p-64k", Model: "m-64k", Enabled: config.BoolPtr(false)},
				},
			},
			{
				ID:      "all-unknown",
				Enabled: config.BoolPtr(true),
				Targets: []config.RouteTarget{{Provider: "p-unknown", Model: "m-unknown"}},
			},
			{
				ID:      "single",
				Enabled: config.BoolPtr(true),
				Targets: []config.RouteTarget{{Provider: "p-64k", Model: "m-64k"}},
			},
			{
				ID:      "nested",
				Enabled: config.BoolPtr(true),
				Targets: []config.RouteTarget{{Route: "mixed"}},
			},
		},
	}

	items := evaluateRoutesStatus(cfg)
	byID := make(map[string]RouteStatusItem, len(items))
	for _, it := range items {
		byID[it.ID] = it
	}

	contextKeys := []string{"context_length", "context_window", "max_input_tokens"}
	cases := []struct {
		route string
		want  int // 0 means the context fields must be absent
	}{
		{"mixed", 128000},
		{"all-unknown", 0},
		{"single", 64000},
		{"nested", 128000},
	}
	for _, tc := range cases {
		item, ok := byID[tc.route]
		if !ok {
			t.Fatalf("route %q missing from status", tc.route)
		}
		if item.ContextLength != tc.want {
			t.Fatalf("route %q: expected status context_length %d, got %d", tc.route, tc.want, item.ContextLength)
		}
		raw, err := json.Marshal(item)
		if err != nil {
			t.Fatalf("route %q: marshal status: %v", tc.route, err)
		}
		var statusJSON map[string]interface{}
		if err := json.Unmarshal(raw, &statusJSON); err != nil {
			t.Fatalf("route %q: unmarshal status: %v", tc.route, err)
		}
		if got, present := statusJSON["context_length"]; present != (tc.want > 0) {
			t.Fatalf("route %q: context_length presence = %v (value %v), want present=%v", tc.route, present, got, tc.want > 0)
		}
		entry := buildRouteModelEntry(item, 0, cfg)
		if tc.want == 0 {
			for _, k := range contextKeys {
				if v, present := entry[k]; present {
					t.Fatalf("route %q: expected %s to be absent, got %v", tc.route, k, v)
				}
			}
			continue
		}
		for _, k := range contextKeys {
			if got, ok := entry[k].(int); !ok || got != tc.want {
				t.Fatalf("route %q: expected %s %d, got %v", tc.route, k, tc.want, entry[k])
			}
		}
	}
}
