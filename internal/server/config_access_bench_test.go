package server

import (
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/openlapwing/openlapwing/internal/config"
)

// newBenchServer builds a server with a synthetic large config shaped like a
// real install: 16 providers x 230 models, each carrying pricing, context,
// quota, status and free maps, plus several routes. It is used to price the
// per-request deep clone that GetConfig used to do.
func newBenchServer() *Server {
	const providerCount = 16
	const modelsPerProvider = 230
	providers := make([]config.ProviderConfig, 0, providerCount)
	for pi := 0; pi < providerCount; pi++ {
		models := make([]string, 0, modelsPerProvider)
		pricing := make(map[string]config.ModelPrice, modelsPerProvider)
		contexts := make(map[string]int, modelsPerProvider)
		quotas := make(map[string]config.QuotaSpec, modelsPerProvider)
		status := make(map[string]config.ModelHealth, modelsPerProvider)
		free := make(map[string]bool, modelsPerProvider)
		for mi := 0; mi < modelsPerProvider; mi++ {
			m := fmt.Sprintf("provider-%d/model-%d", pi, mi)
			models = append(models, m)
			in, out := 0.15, 0.6
			pricing[m] = config.ModelPrice{InputPer1M: &in, OutputPer1M: &out, Currency: "USD"}
			contexts[m] = 128000
			quotas[m] = config.QuotaSpec{QuotaType: "tokens", RPM: 60, RPD: 1000, TPM: 100000, TPD: 1000000}
			status[m] = config.ModelHealth{Available: true, LatencyMs: 120, UpdatedAt: 1700000000}
			free[m] = mi%7 == 0
		}
		providers = append(providers, config.ProviderConfig{
			Name:          fmt.Sprintf("provider-%d", pi),
			Type:          "openai_compatible",
			BaseURL:       "https://example.invalid/v1",
			APIKey:        "sk-bench",
			Models:        models,
			ModelPricing:  pricing,
			ModelContext:  contexts,
			ModelQuotas:   quotas,
			ModelStatus:   status,
			ModelFree:     free,
			QuotaSpec:     &config.QuotaSpec{QuotaType: "tokens", RPM: 60},
			CustomHeaders: map[string]string{"X-Test": "1"},
		})
	}
	routes := make([]config.RouteConfig, 0, 6)
	for ri := 0; ri < 6; ri++ {
		enabled := true
		routes = append(routes, config.RouteConfig{
			ID:       fmt.Sprintf("route-%d", ri),
			Strategy: config.RouteStrategyPriority,
			Enabled:  &enabled,
			Targets: []config.RouteTarget{
				{Provider: "provider-0", Model: "provider-0/model-0"},
				{Provider: "provider-1", Enabled: &enabled},
			},
		})
	}
	cfg := &config.Config{
		Host:            "127.0.0.1",
		Port:            "8399",
		DefaultModel:    "auto",
		ActiveProviders: []string{"provider-0", "provider-1"},
		Providers:       providers,
		Routes:          routes,
	}
	return NewServer(cfg, nil, nil, nil, nil, "")
}

// BenchmarkConfigSnapshot prices the new read-only accessor: one RLock and a
// pointer return.
func BenchmarkConfigSnapshot(b *testing.B) {
	s := newBenchServer()
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		if cfg := s.ConfigSnapshot(); cfg == nil {
			b.Fatal("nil config")
		}
	}
}

// BenchmarkMutableConfigClone prices the explicit mutable copy accessor.
func BenchmarkMutableConfigClone(b *testing.B) {
	s := newBenchServer()
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		if cfg := s.MutableConfig(); cfg == nil {
			b.Fatal("nil config")
		}
	}
}

// BenchmarkLegacyGetConfigDeepClone reproduces the previous GetConfig behavior
// (snapshot + unconditional deep clone) for a before/after comparison.
func BenchmarkLegacyGetConfigDeepClone(b *testing.B) {
	s := newBenchServer()
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		if cfg := s.ConfigSnapshot().Clone(); cfg == nil {
			b.Fatal("nil config")
		}
	}
}

// BenchmarkRepresentativeReadPath simulates a hot read handler (models
// aggregation): snapshot + iterate every provider/model.
func BenchmarkRepresentativeReadPath(b *testing.B) {
	s := newBenchServer()
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		cfg := s.ConfigSnapshot()
		n := 0
		for _, p := range cfg.Providers {
			if cfg.IsProviderNameActive(p.Name) {
				n += len(p.Models)
			}
		}
		_ = n
	}
}

// BenchmarkRepresentativeReadPathLegacy is the same read path under the old
// clone-per-call accessor.
func BenchmarkRepresentativeReadPathLegacy(b *testing.B) {
	s := newBenchServer()
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		cfg := s.ConfigSnapshot().Clone()
		n := 0
		for _, p := range cfg.Providers {
			if cfg.IsProviderNameActive(p.Name) {
				n += len(p.Models)
			}
		}
		_ = n
	}
}

// BenchmarkHandleModels prices the /api/models aggregation over every provider
// and model (the shape the dashboard and OpenAI-compatible clients hit).
func BenchmarkHandleModels(b *testing.B) {
	s := newBenchServer()
	req := httptest.NewRequest(http.MethodGet, "/api/models?all=true", nil)
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		w := httptest.NewRecorder()
		s.handleModels(w, req)
	}
}
