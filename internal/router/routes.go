package router

import (
	"fmt"
	"log"
	"strings"
	"time"

	"github.com/openlapwing/openlapwing/internal/adapter"
	"github.com/openlapwing/openlapwing/internal/config"
)

type AutoPoolCandidate struct {
	Provider   string `json:"provider"`
	Model      string `json:"model"`
	CooldownMs int64  `json:"cooldown_ms,omitempty"`
	LatencyMs  int64  `json:"latency_ms,omitempty"`
	Frozen     bool   `json:"frozen,omitempty"`
}

// PreviewAutoPool returns the full live ranked (provider, model) list that the
// built-in auto route can select from when running in auto_pool mode.
func (r *Router) PreviewAutoPool() []AutoPoolCandidate {
	if r == nil {
		return nil
	}
	cfg := r.getConfig()
	if cfg == nil {
		return nil
	}
	activeNames := effectiveActiveNames(cfg)
	providerByName := make(map[string]config.ProviderConfig, len(cfg.Providers))
	for _, p := range cfg.Providers {
		providerByName[p.Name] = p
	}
	autoTarget := strings.TrimSpace(cfg.DefaultModel)
	if strings.EqualFold(autoTarget, "auto") {
		autoTarget = ""
	}
	ranked := r.rankAllPoolChoices(cfg, activeNames, providerByName, autoTarget)
	out := make([]AutoPoolCandidate, 0, len(ranked))
	for _, pc := range ranked {
		out = append(out, AutoPoolCandidate{
			Provider:   pc.Provider.Name,
			Model:      pc.Model,
			CooldownMs: pc.Cooldown.Milliseconds(),
			LatencyMs:  pc.LatencyMs,
			Frozen:     pc.Frozen,
		})
	}
	return out
}

type resolvedCandidate struct {
	Provider  config.ProviderConfig
	Model     string
	FromRoute bool
}

func (r *Router) nextRouteRR(routeID string) uint64 {
	key := strings.ToLower(strings.TrimSpace(routeID))
	r.routeRRMu.Lock()
	defer r.routeRRMu.Unlock()
	if r.routeRR == nil {
		r.routeRR = make(map[string]uint64)
	}
	v := r.routeRR[key]
	r.routeRR[key] = v + 1
	return v
}

func matchModelOnProvider(p config.ProviderConfig, targetModel string) string {
	cleanTarget := adapter.NormalizeModel(targetModel)
	for _, m := range p.Models {
		if m == targetModel || strings.EqualFold(m, targetModel) {
			return m
		}
	}
	for _, m := range p.Models {
		if adapter.NormalizeModel(m) == cleanTarget {
			return m
		}
	}
	return targetModel
}

const maxRouteNestingDepth = 10

func (r *Router) expandRouteTargets(cfg *config.Config, route config.RouteConfig, noFallback bool, affinityKey string) ([]resolvedCandidate, error) {
	activeNames := effectiveActiveNames(cfg)
	activeSet := make(map[string]bool, len(activeNames))
	for _, name := range activeNames {
		activeSet[strings.ToLower(name)] = true
	}

	providerByLower := make(map[string]config.ProviderConfig, len(cfg.Providers))
	for _, p := range cfg.Providers {
		providerByLower[strings.ToLower(p.Name)] = p
	}

	routeByLower := make(map[string]config.RouteConfig, len(cfg.Routes))
	for _, rc := range cfg.Routes {
		norm := config.NormalizeRoute(rc)
		routeByLower[strings.ToLower(norm.ID)] = norm
	}

	candidateKey := func(p config.ProviderConfig, modelName string) string {
		return strings.ToLower(p.Name) + "\x00" + strings.ToLower(modelName)
	}
	enabledTargets := 0

	// collect expands one route's targets into an ordered, deduped candidate
	// segment. Route targets recurse (depth-capped, path-visited guarded), so
	// this is loop-safe even if an invalid cyclic config bypasses validation.
	var collect func(rt config.RouteConfig, visited map[string]bool, depth int) []resolvedCandidate
	collect = func(rt config.RouteConfig, visited map[string]bool, depth int) []resolvedCandidate {
		var seg []resolvedCandidate
		segSeen := make(map[string]bool)
		appendUnique := func(p config.ProviderConfig, modelName string) {
			key := candidateKey(p, modelName)
			if segSeen[key] {
				return
			}
			segSeen[key] = true
			seg = append(seg, resolvedCandidate{
				Provider:  p,
				Model:     modelName,
				FromRoute: true,
			})
		}
		appendCand := func(c resolvedCandidate) {
			key := candidateKey(c.Provider, c.Model)
			if segSeen[key] {
				return
			}
			segSeen[key] = true
			seg = append(seg, c)
		}

		for _, t := range rt.Targets {
			if !t.IsEnabled() {
				continue
			}
			// Nested route target: route takes precedence over model.
			if ref := strings.TrimSpace(t.Route); ref != "" {
				enabledTargets++
				if depth >= maxRouteNestingDepth || strings.EqualFold(ref, "auto") {
					continue
				}
				lower := strings.ToLower(ref)
				if visited[lower] {
					continue
				}
				nested, ok := routeByLower[lower]
				if !ok || !nested.IsEnabled() {
					continue
				}
				visited[lower] = true
				sub := collect(nested, visited, depth+1)
				delete(visited, lower)
				if nested.EffectiveStrategy() == config.RouteStrategyRoundRobin && len(sub) > 1 {
					offset := int(r.nextRouteRR(nested.ID) % uint64(len(sub)))
					rotated := make([]resolvedCandidate, 0, len(sub))
					rotated = append(rotated, sub[offset:]...)
					rotated = append(rotated, sub[:offset]...)
					sub = rotated
				}
				for _, c := range sub {
					appendCand(c)
				}
				continue
			}
			targetModel := strings.TrimSpace(t.Model)
			if targetModel == "" {
				continue
			}
			enabledTargets++
			cleanModel := adapter.NormalizeModel(targetModel)

			if provName := strings.TrimSpace(t.Provider); provName != "" {
				p, exists := providerByLower[strings.ToLower(provName)]
				if !exists {
					continue
				}
				if !activeSet[strings.ToLower(p.Name)] {
					continue
				}
				exactModel := matchModelOnProvider(p, targetModel)
				if !noFallback && isModelDisabledOnProvider(p, exactModel, targetModel, cleanModel) {
					continue
				}
				appendUnique(p, exactModel)
				continue
			}

			cands := r.findCandidatesForModel(cfg, targetModel, cleanModel, noFallback)
			if len(cands) > 0 {
				cands = r.applyPolicyToCandidates(cfg, cands, targetModel, affinityKey)
				cands = r.deprioritizeCooledDown(cands, targetModel)
				for _, p := range cands {
					exactModel := matchModelOnProvider(p, targetModel)
					appendUnique(p, exactModel)
				}
			}
		}
		return seg
	}

	visited := map[string]bool{strings.ToLower(strings.TrimSpace(route.ID)): true}
	out := collect(config.NormalizeRoute(route), visited, 0)

	if enabledTargets == 0 {
		return nil, fmt.Errorf("route [%s] has no enabled target models", route.ID)
	}
	if len(out) == 0 {
		return nil, fmt.Errorf("route [%s] has no available active targets", route.ID)
	}

	now := time.Now()
	healthy := make([]resolvedCandidate, 0, len(out))
	cooled := make([]resolvedCandidate, 0)
	for _, c := range out {
		if r.pool != nil && r.pool.cooldownRemaining(c.Provider.Name, c.Model, now) > 0 {
			cooled = append(cooled, c)
		} else {
			healthy = append(healthy, c)
		}
	}

	if route.EffectiveStrategy() == config.RouteStrategyRoundRobin {
		if len(healthy) > 1 {
			offset := int(r.nextRouteRR(route.ID) % uint64(len(healthy)))
			rotated := make([]resolvedCandidate, 0, len(healthy))
			rotated = append(rotated, healthy[offset:]...)
			rotated = append(rotated, healthy[:offset]...)
			healthy = rotated
		} else if len(healthy) == 0 && len(cooled) > 1 {
			offset := int(r.nextRouteRR(route.ID) % uint64(len(cooled)))
			rotated := make([]resolvedCandidate, 0, len(cooled))
			rotated = append(rotated, cooled[offset:]...)
			rotated = append(rotated, cooled[:offset]...)
			cooled = rotated
		}
	}

	final := append(healthy, cooled...)
	if cfg.VerboseLogging && len(final) > 0 {
		log.Printf("[Router] route matched id=%s strategy=%s candidates=%d primary=%s/%s",
			route.ID, route.EffectiveStrategy(), len(final), final[0].Provider.Name, final[0].Model)
	}
	return final, nil
}

func (r *Router) resolveExecutionCandidates(cfg *config.Config, targetModel string, noFallback bool, affinityKey string) ([]resolvedCandidate, bool, error) {
	return r.resolveExecutionCandidatesForOptions(cfg, targetModel, noFallback, affinityKey, routeOptions{})
}

func (r *Router) resolveExecutionCandidatesForOptions(cfg *config.Config, targetModel string, noFallback bool, affinityKey string, opts routeOptions) ([]resolvedCandidate, bool, error) {
	if route, ok := cfg.FindRoute(targetModel); ok && route.IsEnabled() {
		if !route.IsAuto() || route.EffectiveStrategy() != config.RouteStrategyAutoPool {
			cands, err := r.expandRouteTargets(cfg, route, noFallback, affinityKey)
			return cands, true, err
		}
	}

	providers, resolvedModel, err := r.resolveRouteWithOptions(targetModel, noFallback, affinityKey, opts)
	if err != nil {
		return nil, false, err
	}
	out := make([]resolvedCandidate, 0, len(providers))
	for _, p := range providers {
		out = append(out, resolvedCandidate{
			Provider:  p,
			Model:     resolvedModel,
			FromRoute: false,
		})
	}
	return out, false, nil
}
