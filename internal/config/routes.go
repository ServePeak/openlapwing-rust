package config

import (
	"fmt"
	"strings"
	"unicode"
)

const (
	RouteStrategyPriority   = "priority"
	RouteStrategyRoundRobin = "round_robin"
	RouteStrategyAutoPool   = "auto_pool"
)

type RouteTarget struct {
	Provider string `json:"provider,omitempty" toml:"provider,omitempty"`
	Model    string `json:"model,omitempty" toml:"model,omitempty"`
	// Route, when set, references another route by ID instead of a concrete
	// provider/model target. Mutually exclusive with Model.
	Route   string `json:"route,omitempty" toml:"route,omitempty"`
	Enabled *bool  `json:"enabled,omitempty" toml:"enabled,omitempty"`
}

func (rt RouteTarget) IsEnabled() bool {
	if rt.Enabled == nil {
		return true
	}
	return *rt.Enabled
}

type RouteConfig struct {
	ID          string        `json:"id" toml:"id"`
	Description string        `json:"description,omitempty" toml:"description,omitempty"`
	Strategy    string        `json:"strategy,omitempty" toml:"strategy,omitempty"`
	Enabled     *bool         `json:"enabled,omitempty" toml:"enabled,omitempty"`
	Targets     []RouteTarget `json:"targets,omitempty" toml:"targets,omitempty"`
}

func DefaultAutoRoute() RouteConfig {
	return RouteConfig{
		ID:       "auto",
		Strategy: RouteStrategyAutoPool,
		Enabled:  BoolPtr(true),
		Targets:  []RouteTarget{},
	}
}

func (rc RouteConfig) IsAuto() bool {
	return strings.EqualFold(strings.TrimSpace(rc.ID), "auto")
}

func (rc RouteConfig) IsEnabled() bool {
	if rc.IsAuto() {
		return true
	}
	if rc.Enabled == nil {
		return true
	}
	return *rc.Enabled
}

func (rc RouteConfig) EffectiveStrategy() string {
	s := strings.ToLower(strings.TrimSpace(rc.Strategy))
	if rc.IsAuto() {
		switch s {
		case RouteStrategyPriority:
			return RouteStrategyPriority
		case RouteStrategyRoundRobin:
			return RouteStrategyRoundRobin
		default:
			return RouteStrategyAutoPool
		}
	}
	switch s {
	case RouteStrategyRoundRobin:
		return RouteStrategyRoundRobin
	default:
		return RouteStrategyPriority
	}
}

func (rc RouteConfig) Clone() RouteConfig {
	cp := rc
	if rc.Enabled != nil {
		v := *rc.Enabled
		cp.Enabled = &v
	}
	if rc.Targets != nil {
		cp.Targets = make([]RouteTarget, len(rc.Targets))
		for i, t := range rc.Targets {
			tCopy := t
			if t.Enabled != nil {
				v := *t.Enabled
				tCopy.Enabled = &v
			}
			cp.Targets[i] = tCopy
		}
	}
	return cp
}

func NormalizeRoute(rc RouteConfig) RouteConfig {
	out := rc.Clone()
	out.ID = strings.TrimSpace(out.ID)
	if strings.EqualFold(out.ID, "auto") {
		out.ID = "auto"
		out.Enabled = BoolPtr(true)
	} else if out.Enabled == nil {
		out.Enabled = BoolPtr(true)
	}
	out.Description = strings.TrimSpace(out.Description)
	out.Strategy = strings.ToLower(strings.TrimSpace(out.Strategy))
	if out.Strategy == "" {
		out.Strategy = out.EffectiveStrategy()
	}

	cleaned := make([]RouteTarget, 0, len(out.Targets))
	for _, t := range out.Targets {
		m := strings.TrimSpace(t.Model)
		r := strings.TrimSpace(t.Route)
		if m == "" && r == "" {
			continue
		}
		enabled := true
		if t.Enabled != nil {
			enabled = *t.Enabled
		}
		cleaned = append(cleaned, RouteTarget{
			Provider: strings.TrimSpace(t.Provider),
			Model:    m,
			Route:    r,
			Enabled:  BoolPtr(enabled),
		})
	}
	out.Targets = cleaned
	return out
}

func ValidateRouteID(id string) error {
	trimmed := strings.TrimSpace(id)
	if trimmed == "" {
		return fmt.Errorf("route id is required")
	}
	if len(trimmed) > 128 {
		return fmt.Errorf("route id %q exceeds 128 characters", trimmed)
	}
	for _, r := range trimmed {
		if unicode.IsSpace(r) || r < 33 || r > 126 {
			return fmt.Errorf("route id %q must contain only printable non-whitespace ASCII characters", trimmed)
		}
	}
	return nil
}

func ValidateRoute(rc RouteConfig) error {
	norm := NormalizeRoute(rc)
	if err := ValidateRouteID(norm.ID); err != nil {
		return err
	}

	if norm.IsAuto() {
		switch norm.Strategy {
		case RouteStrategyAutoPool, RouteStrategyPriority, RouteStrategyRoundRobin:
		default:
			return fmt.Errorf("invalid strategy %q for route %q", norm.Strategy, norm.ID)
		}
	} else {
		switch norm.Strategy {
		case RouteStrategyPriority, RouteStrategyRoundRobin:
		default:
			return fmt.Errorf("invalid strategy %q for route %q (allowed: priority, round_robin)", norm.Strategy, norm.ID)
		}
		if len(norm.Targets) == 0 {
			return fmt.Errorf("route %q must specify at least one target model", norm.ID)
		}
	}

	for _, t := range norm.Targets {
		if strings.TrimSpace(t.Route) != "" && strings.TrimSpace(t.Model) != "" {
			return fmt.Errorf("route %q target cannot set both route %q and model %q", norm.ID, strings.TrimSpace(t.Route), strings.TrimSpace(t.Model))
		}
		if strings.TrimSpace(t.Route) != "" {
			ref := strings.TrimSpace(t.Route)
			if strings.EqualFold(ref, "auto") {
				return fmt.Errorf("route %q target route cannot reference \"auto\"", norm.ID)
			}
			if strings.EqualFold(ref, norm.ID) {
				return fmt.Errorf("route %q references itself (route cycle: %s -> %s)", norm.ID, norm.ID, ref)
			}
			continue
		}
		if strings.EqualFold(t.Model, "auto") {
			return fmt.Errorf("route %q target model cannot reference \"auto\"", norm.ID)
		}
	}
	return nil
}

func ValidateRoutes(routes []RouteConfig) error {
	seen := make(map[string]bool, len(routes))
	for _, rc := range routes {
		if err := ValidateRoute(rc); err != nil {
			return err
		}
		key := strings.ToLower(strings.TrimSpace(rc.ID))
		if seen[key] {
			return fmt.Errorf("duplicate route id %q", strings.TrimSpace(rc.ID))
		}
		seen[key] = true
	}

	// Resolve nested-route references against the full list (case-insensitive)
	// and reject cycles (self, indirect) with the cycle named.
	normByLower := make(map[string]RouteConfig, len(routes))
	for _, rc := range routes {
		norm := NormalizeRoute(rc)
		normByLower[strings.ToLower(norm.ID)] = norm
	}
	graph := make(map[string][]string, len(routes))
	for _, rc := range routes {
		norm := NormalizeRoute(rc)
		from := strings.ToLower(norm.ID)
		for _, t := range norm.Targets {
			ref := strings.TrimSpace(t.Route)
			if ref == "" {
				continue
			}
			if strings.TrimSpace(t.Model) != "" {
				return fmt.Errorf("route %q target cannot set both route %q and model %q", norm.ID, ref, strings.TrimSpace(t.Model))
			}
			if strings.EqualFold(ref, "auto") {
				return fmt.Errorf("route %q target route cannot reference \"auto\"", norm.ID)
			}
			to := strings.ToLower(ref)
			if _, ok := normByLower[to]; !ok {
				return fmt.Errorf("route %q target references unknown route %q", norm.ID, ref)
			}
			graph[from] = append(graph[from], to)
		}
	}
	if cycle := findRouteCycle(graph); len(cycle) > 0 {
		// Present the cycle using canonical route IDs where available.
		names := make([]string, len(cycle))
		for i, key := range cycle {
			if rc, ok := normByLower[key]; ok {
				names[i] = rc.ID
			} else {
				names[i] = key
			}
		}
		return fmt.Errorf("route reference cycle detected: %s", strings.Join(names, " -> "))
	}
	return nil
}

// findRouteCycle returns one cycle (with the start repeated at the end) from
// the route-reference graph, or nil when acyclic.
func findRouteCycle(graph map[string][]string) []string {
	const (
		white = 0 // unvisited
		gray  = 1 // on stack
		black = 2 // done
	)
	state := make(map[string]int, len(graph))
	var stack []string
	var cycle []string
	var visit func(node string) bool
	visit = func(node string) bool {
		state[node] = gray
		stack = append(stack, node)
		for _, next := range graph[node] {
			switch state[next] {
			case gray:
				// Extract the cycle from the stack.
				idx := 0
				for i, s := range stack {
					if s == next {
						idx = i
						break
					}
				}
				cycle = append(append([]string(nil), stack[idx:]...), next)
				return true
			case white:
				if visit(next) {
					return true
				}
			}
		}
		stack = stack[:len(stack)-1]
		state[node] = black
		return false
	}
	for node := range graph {
		if state[node] == white {
			if visit(node) {
				return cycle
			}
		}
	}
	return nil
}

func NormalizeRoutes(routes []RouteConfig) []RouteConfig {
	out := make([]RouteConfig, 0, len(routes))
	seen := make(map[string]bool, len(routes))
	for _, rc := range routes {
		norm := NormalizeRoute(rc)
		if norm.ID == "" {
			continue
		}
		key := strings.ToLower(norm.ID)
		if seen[key] {
			continue
		}
		seen[key] = true
		out = append(out, norm)
	}
	return out
}

func (c *Config) FindRoute(id string) (RouteConfig, bool) {
	if c == nil {
		return RouteConfig{}, false
	}
	needle := strings.TrimSpace(id)
	if needle == "" {
		return RouteConfig{}, false
	}
	for _, rc := range c.Routes {
		if strings.EqualFold(strings.TrimSpace(rc.ID), needle) {
			return NormalizeRoute(rc), true
		}
	}
	return RouteConfig{}, false
}

// EffectiveRoutes returns all configured routes with the built-in "auto" route always first.
func (c *Config) EffectiveRoutes() []RouteConfig {
	autoRoute := DefaultAutoRoute()
	custom := make([]RouteConfig, 0)
	if c != nil {
		for _, rc := range c.Routes {
			norm := NormalizeRoute(rc)
			if norm.ID == "" {
				continue
			}
			if norm.IsAuto() {
				autoRoute = norm
				continue
			}
			custom = append(custom, norm)
		}
	}
	out := make([]RouteConfig, 0, 1+len(custom))
	out = append(out, autoRoute)
	out = append(out, custom...)
	return out
}
