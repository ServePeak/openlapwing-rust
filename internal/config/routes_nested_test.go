package config

import (
	"strings"
	"testing"
)

func nestedRoute(id string, refs ...string) RouteConfig {
	targets := make([]RouteTarget, 0, len(refs))
	for _, r := range refs {
		targets = append(targets, RouteTarget{Route: r, Enabled: BoolPtr(true)})
	}
	return RouteConfig{ID: id, Strategy: RouteStrategyPriority, Enabled: BoolPtr(true), Targets: targets}
}

func leafRoute(id, model string) RouteConfig {
	return RouteConfig{
		ID:       id,
		Strategy: RouteStrategyPriority,
		Enabled:  BoolPtr(true),
		Targets:  []RouteTarget{{Provider: "p1", Model: model, Enabled: BoolPtr(true)}},
	}
}

func TestValidateRoutesValidNesting(t *testing.T) {
	routes := []RouteConfig{
		nestedRoute("outer", "inner"),
		leafRoute("inner", "m1"),
	}
	if err := ValidateRoutes(routes); err != nil {
		t.Fatalf("valid nesting rejected: %v", err)
	}
	// Case-insensitive reference.
	routes[0].Targets[0].Route = "INNER"
	if err := ValidateRoutes(routes); err != nil {
		t.Fatalf("case-insensitive nesting rejected: %v", err)
	}
}

func TestValidateRoutesSelfCycle(t *testing.T) {
	err := ValidateRoutes([]RouteConfig{nestedRoute("loop", "loop")})
	if err == nil || !strings.Contains(err.Error(), "cycle") {
		t.Fatalf("expected self-cycle error, got %v", err)
	}
}

func TestValidateRoutesTwoRouteCycle(t *testing.T) {
	err := ValidateRoutes([]RouteConfig{nestedRoute("a", "b"), nestedRoute("b", "a")})
	if err == nil || !strings.Contains(err.Error(), "cycle") {
		t.Fatalf("expected 2-route cycle error, got %v", err)
	}
	if !strings.Contains(err.Error(), "a") || !strings.Contains(err.Error(), "b") {
		t.Fatalf("cycle error should name the cycle, got %v", err)
	}
}

func TestValidateRoutesThreeRouteCycle(t *testing.T) {
	err := ValidateRoutes([]RouteConfig{
		nestedRoute("a", "b"),
		nestedRoute("b", "c"),
		nestedRoute("c", "a"),
	})
	if err == nil || !strings.Contains(err.Error(), "cycle") {
		t.Fatalf("expected 3-route cycle error, got %v", err)
	}
}

func TestValidateRoutesDanglingAndAutoRefs(t *testing.T) {
	if err := ValidateRoutes([]RouteConfig{nestedRoute("outer", "ghost")}); err == nil || !strings.Contains(err.Error(), "unknown route") {
		t.Fatalf("expected dangling-ref error, got %v", err)
	}
	if err := ValidateRoutes([]RouteConfig{nestedRoute("outer", "auto")}); err == nil || !strings.Contains(err.Error(), "auto") {
		t.Fatalf("expected auto-ref error, got %v", err)
	}
	if err := ValidateRoutes([]RouteConfig{nestedRoute("outer", "Auto")}); err == nil {
		t.Fatal("expected case-insensitive auto-ref error")
	}
}

func TestValidateRoutesBothRouteAndModelRejected(t *testing.T) {
	r := nestedRoute("outer", "inner")
	r.Targets[0].Model = "m1"
	err := ValidateRoutes([]RouteConfig{r, leafRoute("inner", "m1")})
	if err == nil || !strings.Contains(err.Error(), "both") {
		t.Fatalf("expected both-set error, got %v", err)
	}
}

func TestNormalizeRouteKeepsNestedTargets(t *testing.T) {
	norm := NormalizeRoute(RouteConfig{
		ID:      "outer",
		Targets: []RouteTarget{{Route: " inner "}, {Model: " m1 "}, {}},
	})
	if len(norm.Targets) != 2 {
		t.Fatalf("expected 2 normalized targets, got %+v", norm.Targets)
	}
	if norm.Targets[0].Route != "inner" || norm.Targets[0].Model != "" {
		t.Fatalf("route target not normalized: %+v", norm.Targets[0])
	}
	if norm.Targets[1].Model != "m1" {
		t.Fatalf("model target not normalized: %+v", norm.Targets[1])
	}
}
