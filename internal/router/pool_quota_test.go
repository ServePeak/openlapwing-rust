package router

import (
	"net/http"
	"testing"
	"time"

	"github.com/openlapwing/openlapwing/internal/adapter"
	"github.com/openlapwing/openlapwing/internal/config"
)

func TestTokenCountersAndQuotaSnapshotProviderMode(t *testing.T) {
	prov := config.ProviderConfig{
		Name:      "p1",
		Type:      "openai_chat",
		APIKey:    "k",
		Models:    []string{"m1", "m2"},
		QuotaSpec: &config.QuotaSpec{RPM: 60, RPD: 1000, TPM: 10000, TPD: 100000},
	}
	ps := newPoolState()
	now := time.Now()
	// Yesterday's tokens must not count toward today's TPD.
	ps.recordTokensAt(prov, "m1", 9999, 0, now.Add(-25*time.Hour))
	ps.recordTokensAt(prov, "m1", 100, 50, now)
	ps.recordTokensAt(prov, "m2", 200, 25, now)

	cfg := &config.Config{Providers: []config.ProviderConfig{prov}}
	usage := ps.quotaUsageSnapshot(cfg)
	if len(usage) != 1 {
		t.Fatalf("expected 1 provider usage entry, got %+v", usage)
	}
	u := usage[0]
	if u.Provider != "p1" || u.Mode != "provider" || u.Model != "" {
		t.Fatalf("unexpected usage identity: %+v", u)
	}
	if u.TPMUsed != 375 || u.TPDUsed != 375 {
		t.Fatalf("expected TPM/TPD used 375, got tpm=%d tpd=%d", u.TPMUsed, u.TPDUsed)
	}
	if u.RPMLimit != 60 || u.RPDLimit != 1000 || u.TPMLimit != 10000 || u.TPDLimit != 100000 {
		t.Fatalf("unexpected limits: %+v", u)
	}
	if u.DailyResetMs <= 0 {
		t.Fatal("expected a daily reset hint")
	}
}

func TestTokenCountersAndQuotaSnapshotModelMode(t *testing.T) {
	prov := config.ProviderConfig{
		Name:      "p1",
		Type:      "openai_chat",
		APIKey:    "k",
		Models:    []string{"m1", "m2"},
		QuotaMode: "model",
		ModelQuotas: map[string]config.QuotaSpec{
			"m1": {TPM: 1000, TPD: 5000},
		},
	}
	ps := newPoolState()
	now := time.Now()
	ps.recordTokensAt(prov, "m1", 100, 50, now)
	ps.recordTokensAt(prov, "m2", 7, 3, now)

	cfg := &config.Config{Providers: []config.ProviderConfig{prov}}
	usage := ps.quotaUsageSnapshot(cfg)
	if len(usage) != 2 {
		t.Fatalf("expected per-model entries, got %+v", usage)
	}
	if usage[0].Model != "m1" || usage[0].Mode != "model" || usage[0].TPMUsed != 150 || usage[0].TPMLimit != 1000 {
		t.Fatalf("unexpected m1 usage: %+v", usage[0])
	}
	if usage[1].Model != "m2" || usage[1].TPMUsed != 10 || usage[1].TPMLimit != 0 {
		t.Fatalf("unexpected m2 usage: %+v", usage[1])
	}
}

func autoRecoveryCfg() (*config.Config, map[string]config.ProviderConfig, []string) {
	cfg := &config.Config{
		DefaultModel:    "leader/llama-3.3-70b",
		ActiveProviders: []string{"leader", "other"},
		Providers: []config.ProviderConfig{
			{Name: "leader", Type: "openai_chat", APIKey: "k1", Models: []string{"llama-3.3-70b"},
				ModelStatus: map[string]config.ModelHealth{"llama-3.3-70b": {Available: true}}},
			{Name: "other", Type: "openai_chat", APIKey: "k2", Models: []string{"llama-3.3-70b"},
				ModelStatus: map[string]config.ModelHealth{"llama-3.3-70b": {Available: true}}},
		},
	}
	byName := make(map[string]config.ProviderConfig, len(cfg.Providers))
	for _, p := range cfg.Providers {
		byName[p.Name] = p
	}
	return cfg, byName, cfg.ActiveProviders
}

// Feature 7: after a freeze expires, the leader must rank first again.
func TestAutoFallbackLeaderReturnsAfterFreezeExpiry(t *testing.T) {
	cfg, byName, active := autoRecoveryCfg()
	r := NewRouter(cfg, &http.Client{}, nil, adapter.NewRegistry())
	t0 := time.Date(2026, 1, 1, 12, 0, 0, 0, time.UTC)

	r.pool.mu.Lock()
	r.pool.frozenUntil["leader"] = freezeEntry{Until: t0.Add(5 * time.Minute), Reason: FreezeReasonRateLimit, Level: 1}
	r.pool.mu.Unlock()

	frozen := r.rankAllPoolChoicesAt(cfg, active, byName, "", t0)
	if len(frozen) == 0 || frozen[0].Provider.Name != "other" {
		t.Fatalf("expected other first while leader frozen, got %+v", frozen)
	}

	recovered := r.rankAllPoolChoicesAt(cfg, active, byName, "", t0.Add(6*time.Minute))
	if len(recovered) == 0 || recovered[0].Provider.Name != "leader" {
		t.Fatalf("expected leader first again after freeze expiry, got %+v", recovered)
	}
	if recovered[0].Cooldown != 0 || recovered[0].Frozen {
		t.Fatalf("leader should be unfrozen after expiry: %+v", recovered[0])
	}
}

// Feature 7 (cont.): after the RPM window rolls over, headroom is restored.
func TestAutoFallbackLeaderReturnsAfterRPMWindowRollover(t *testing.T) {
	cfg, byName, active := autoRecoveryCfg()
	leader := cfg.Providers[0]
	leader.QuotaSpec = &config.QuotaSpec{RPM: 1}
	cfg.Providers[0] = leader
	byName["leader"] = leader

	r := NewRouter(cfg, &http.Client{}, nil, adapter.NewRegistry())
	t0 := time.Date(2026, 1, 1, 12, 0, 0, 0, time.UTC)
	key := poolMemberKey("leader", "llama-3.3-70b")
	r.pool.mu.Lock()
	r.pool.rpmWindow[key] = []time.Time{t0}
	r.pool.mu.Unlock()

	saturated := r.rankAllPoolChoicesAt(cfg, active, byName, "", t0)
	if len(saturated) < 2 || saturated[0].Provider.Name != "other" {
		t.Fatalf("expected other first while leader RPM-saturated, got %+v", saturated)
	}
	rolled := r.rankAllPoolChoicesAt(cfg, active, byName, "", t0.Add(61*time.Second))
	if len(rolled) < 2 || rolled[0].Provider.Name != "leader" {
		t.Fatalf("expected leader first again after RPM window rollover, got %+v", rolled)
	}
}
