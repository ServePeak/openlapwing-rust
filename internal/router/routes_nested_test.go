package router

import (
	"net/http"
	"strings"
	"testing"

	"github.com/openlapwing/openlapwing/internal/adapter"
	"github.com/openlapwing/openlapwing/internal/config"
)

func nestedTestRouter(routes []config.RouteConfig) (*Router, *config.Config) {
	cfg := &config.Config{
		ActiveProviders: []string{"p1", "p2", "p3"},
		Providers: []config.ProviderConfig{
			{Name: "p1", Type: "mock", APIKey: "k1", Models: []string{"m1"}},
			{Name: "p2", Type: "mock", APIKey: "k2", Models: []string{"m2"}},
			{Name: "p3", Type: "mock", APIKey: "k3", Models: []string{"m3"}},
		},
		Routes: routes,
	}
	r := NewRouter(cfg, &http.Client{}, nil, map[string]adapter.UpstreamAdapter{})
	return r, cfg
}

func expandNamed(t *testing.T, r *Router, cfg *config.Config, id string) []resolvedCandidate {
	t.Helper()
	route, ok := cfg.FindRoute(id)
	if !ok {
		t.Fatalf("route %q not found", id)
	}
	cands, err := r.expandRouteTargets(cfg, route, false, "")
	if err != nil {
		t.Fatalf("expand %q: %v", id, err)
	}
	return cands
}

func candNames(cands []resolvedCandidate) string {
	parts := make([]string, 0, len(cands))
	for _, c := range cands {
		parts = append(parts, c.Provider.Name+"/"+c.Model)
	}
	return strings.Join(parts, ",")
}

func TestExpandRouteTargetsNestedResolvesAndDedupes(t *testing.T) {
	en := config.BoolPtr(true)
	r, cfg := nestedTestRouter([]config.RouteConfig{
		{ID: "inner", Strategy: config.RouteStrategyPriority, Enabled: en, Targets: []config.RouteTarget{
			{Provider: "p1", Model: "m1", Enabled: en},
		}},
		{ID: "inner2", Strategy: config.RouteStrategyPriority, Enabled: en, Targets: []config.RouteTarget{
			{Provider: "p1", Model: "m1", Enabled: en},
			{Provider: "p2", Model: "m2", Enabled: en},
		}},
		{ID: "outer", Strategy: config.RouteStrategyPriority, Enabled: en, Targets: []config.RouteTarget{
			{Route: "inner", Enabled: en},
			{Provider: "p1", Model: "m1", Enabled: en},
			{Route: "inner2", Enabled: en},
		}},
	})
	cands := expandNamed(t, r, cfg, "outer")
	if got := candNames(cands); got != "p1/m1,p2/m2" {
		t.Fatalf("expected deduped nested expansion p1/m1,p2/m2, got %s", got)
	}
}

func TestExpandRouteTargetsRespectsDisabledNestedRoute(t *testing.T) {
	en := config.BoolPtr(true)
	r, cfg := nestedTestRouter([]config.RouteConfig{
		{ID: "inner", Strategy: config.RouteStrategyPriority, Enabled: config.BoolPtr(false), Targets: []config.RouteTarget{
			{Provider: "p1", Model: "m1", Enabled: en},
		}},
		{ID: "outer", Strategy: config.RouteStrategyPriority, Enabled: en, Targets: []config.RouteTarget{
			{Route: "inner", Enabled: en},
			{Provider: "p3", Model: "m3", Enabled: en},
		}},
	})
	cands := expandNamed(t, r, cfg, "outer")
	if got := candNames(cands); got != "p3/m3" {
		t.Fatalf("expected only p3/m3 (disabled nested skipped), got %s", got)
	}
}

func TestExpandRouteTargetsCycleGuardTerminates(t *testing.T) {
	en := config.BoolPtr(true)
	// Invalid cyclic config that bypasses validation: a -> b -> a, plus leaf.
	r, cfg := nestedTestRouter([]config.RouteConfig{
		{ID: "a", Strategy: config.RouteStrategyPriority, Enabled: en, Targets: []config.RouteTarget{
			{Route: "b", Enabled: en},
		}},
		{ID: "b", Strategy: config.RouteStrategyPriority, Enabled: en, Targets: []config.RouteTarget{
			{Route: "a", Enabled: en},
			{Provider: "p2", Model: "m2", Enabled: en},
		}},
	})
	cands := expandNamed(t, r, cfg, "a")
	if got := candNames(cands); got != "p2/m2" {
		t.Fatalf("expected cycle-guarded expansion to terminate at p2/m2, got %s", got)
	}
}

func TestExpandRouteTargetsSelfReferenceGuard(t *testing.T) {
	en := config.BoolPtr(true)
	r, cfg := nestedTestRouter([]config.RouteConfig{
		{ID: "self", Strategy: config.RouteStrategyPriority, Enabled: en, Targets: []config.RouteTarget{
			{Route: "self", Enabled: en},
			{Provider: "p1", Model: "m1", Enabled: en},
		}},
	})
	cands := expandNamed(t, r, cfg, "self")
	if got := candNames(cands); got != "p1/m1" {
		t.Fatalf("expected self-reference skipped, got %s", got)
	}
}
