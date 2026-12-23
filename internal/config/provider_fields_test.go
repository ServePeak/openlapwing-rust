package config

import (
	"database/sql"
	"encoding/json"
	"path/filepath"
	"testing"

	_ "modernc.org/sqlite"
)

func sampleProviderWithNewFields() ProviderConfig {
	payg := 12.50
	monthly := 20.00
	in := 0.15
	out := 0.60
	return ProviderConfig{
		Name:            "p1",
		Type:            "openai_chat",
		APIKey:          "sk-test",
		Models:          []string{"m1"},
		QuotaMode:       "model",
		APIKeyExpiresAt: "2020-01-01", // long expired
		PaygAmount:      &payg,
		MonthlyAmount:   &monthly,
		ModelPricing: map[string]ModelPrice{
			"m1": {InputPer1M: &in, OutputPer1M: &out, Currency: "USD"},
		},
		ModelContext: map[string]int{"m1": 128000},
		ModelFree:    map[string]bool{"m1": true},
		Free:         BoolPtr(true),
		ModelQuotas: map[string]QuotaSpec{
			"m1": {RPM: 10, RPD: 100, TPM: 1000, TPD: 10000},
		},
		CustomHeaders: map[string]string{"X-Test": "yes"},
		CustomBody:    map[string]json.RawMessage{"temperature": json.RawMessage("0.2")},
	}
}

func TestProviderNewFieldsCloneDeepCopy(t *testing.T) {
	cfg := &Config{Providers: []ProviderConfig{sampleProviderWithNewFields()}}
	cp := cfg.Clone()
	got := cp.Providers[0]
	if got.APIKeyExpiresAt != "2020-01-01" || got.QuotaMode != "model" {
		t.Fatalf("clone lost expiry/mode: %+v", got)
	}
	if got.PaygAmount == nil || *got.PaygAmount != 12.50 || got.MonthlyAmount == nil || *got.MonthlyAmount != 20.00 {
		t.Fatalf("clone lost amounts: %+v", got)
	}
	if got.ModelPricing["m1"].InputPer1M == nil || *got.ModelPricing["m1"].InputPer1M != 0.15 {
		t.Fatalf("clone lost pricing: %+v", got.ModelPricing)
	}
	if got.ModelContext["m1"] != 128000 {
		t.Fatalf("clone lost model context: %+v", got.ModelContext)
	}
	if !got.ModelFree["m1"] || got.Free == nil || !*got.Free || got.CustomHeaders["X-Test"] != "yes" || string(got.CustomBody["temperature"]) != "0.2" {
		t.Fatalf("clone lost model_free/free/custom request: %+v %+v %+v %+v", got.ModelFree, got.Free, got.CustomHeaders, got.CustomBody)
	}
	// Mutating the clone must not affect the original.
	*cp.Providers[0].PaygAmount = 999
	*cp.Providers[0].ModelPricing["m1"].InputPer1M = 999
	cp.Providers[0].ModelContext["m1"] = 1
	cp.Providers[0].ModelFree["m1"] = false
	*cp.Providers[0].Free = false
	cp.Providers[0].CustomHeaders["X-Test"] = "no"
	cp.Providers[0].CustomBody["temperature"][0] = '9'
	if *cfg.Providers[0].PaygAmount != 12.50 || *cfg.Providers[0].ModelPricing["m1"].InputPer1M != 0.15 ||
		cfg.Providers[0].ModelContext["m1"] != 128000 ||
		!cfg.Providers[0].ModelFree["m1"] || cfg.Providers[0].Free == nil || !*cfg.Providers[0].Free ||
		cfg.Providers[0].CustomHeaders["X-Test"] != "yes" ||
		string(cfg.Providers[0].CustomBody["temperature"]) != "0.2" {
		t.Fatal("clone shares pointers/slices with original")
	}
}

func TestProviderNewFieldsBackupRoundTrip(t *testing.T) {
	cfg := &Config{
		Host:      "127.0.0.1",
		Port:      "8399",
		Providers: []ProviderConfig{sampleProviderWithNewFields()},
	}
	raw, _, err := ExportEncryptedBackup(cfg, "", false)
	if err != nil {
		t.Fatalf("export: %v", err)
	}
	_, payload, err := ParseAndDecryptBackup(raw, "")
	if err != nil {
		t.Fatalf("parse: %v", err)
	}
	if len(payload.Providers) != 1 {
		t.Fatalf("expected 1 provider, got %d", len(payload.Providers))
	}
	got := payload.Providers[0]
	if got.APIKeyExpiresAt != "2020-01-01" || got.QuotaMode != "model" {
		t.Fatalf("backup lost expiry/mode: %+v", got)
	}
	if got.PaygAmount == nil || *got.PaygAmount != 12.50 || got.MonthlyAmount == nil || *got.MonthlyAmount != 20.00 {
		t.Fatalf("backup lost amounts: %+v", got)
	}
	if got.ModelPricing["m1"].OutputPer1M == nil || *got.ModelPricing["m1"].OutputPer1M != 0.60 {
		t.Fatalf("backup lost pricing: %+v", got.ModelPricing)
	}
	if got.ModelContext["m1"] != 128000 {
		t.Fatalf("backup lost model context: %+v", got.ModelContext)
	}
	if got.ModelQuotas["m1"].TPM != 1000 {
		t.Fatalf("backup lost model quotas: %+v", got.ModelQuotas)
	}
	if !got.ModelFree["m1"] || got.Free == nil || !*got.Free || got.CustomHeaders["X-Test"] != "yes" || string(got.CustomBody["temperature"]) != "0.2" {
		t.Fatalf("backup lost model_free/free/custom request: %+v %+v %+v %+v", got.ModelFree, got.Free, got.CustomHeaders, got.CustomBody)
	}

	merged, err := MergeImportedConfig(&Config{}, payload, "replace", false)
	if err != nil {
		t.Fatalf("merge: %v", err)
	}
	if merged.Providers[0].APIKeyExpiresAt != "2020-01-01" || merged.Providers[0].PaygAmount == nil {
		t.Fatalf("merge lost new fields: %+v", merged.Providers[0])
	}
	if merged.Providers[0].ModelContext["m1"] != 128000 {
		t.Fatalf("merge lost model context: %+v", merged.Providers[0].ModelContext)
	}
	if !merged.Providers[0].ModelFree["m1"] || merged.Providers[0].Free == nil || !*merged.Providers[0].Free ||
		merged.Providers[0].CustomHeaders["X-Test"] != "yes" ||
		string(merged.Providers[0].CustomBody["temperature"]) != "0.2" {
		t.Fatalf("merge lost model_free/free/custom request: %+v", merged.Providers[0])
	}
}

func TestProviderNewFieldsStoreRoundTrip(t *testing.T) {
	tmpDir := t.TempDir()
	dbPath := filepath.Join(tmpDir, "gateway.db")
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()

	orig := &Config{
		Port:            "8399",
		ActiveProviders: []string{"p1"},
		Providers:       []ProviderConfig{sampleProviderWithNewFields()},
	}
	if err := SaveSecretsAndProvidersToDB(db, dbPath, orig, false); err != nil {
		t.Fatalf("save: %v", err)
	}
	loaded := &Config{}
	if err := LoadSecretsAndProvidersFromDB(db, loaded); err != nil {
		t.Fatalf("load: %v", err)
	}
	if len(loaded.Providers) != 1 {
		t.Fatalf("expected 1 provider, got %d", len(loaded.Providers))
	}
	got := loaded.Providers[0]
	if got.APIKeyExpiresAt != "2020-01-01" || got.QuotaMode != "model" {
		t.Fatalf("store lost expiry/mode: %+v", got)
	}
	if got.PaygAmount == nil || *got.PaygAmount != 12.50 || got.MonthlyAmount == nil || *got.MonthlyAmount != 20.00 {
		t.Fatalf("store lost amounts: %+v", got)
	}
	if got.ModelPricing["m1"].InputPer1M == nil || *got.ModelPricing["m1"].InputPer1M != 0.15 {
		t.Fatalf("store lost pricing: %+v", got.ModelPricing)
	}
	if got.ModelContext["m1"] != 128000 {
		t.Fatalf("store lost model context: %+v", got.ModelContext)
	}
	if got.ModelQuotas["m1"].TPM != 1000 || got.QuotaSpec != nil {
		t.Fatalf("store lost model quotas: %+v", got.ModelQuotas)
	}
	if !got.ModelFree["m1"] || got.Free == nil || !*got.Free || got.CustomHeaders["X-Test"] != "yes" || string(got.CustomBody["temperature"]) != "0.2" {
		t.Fatalf("store lost model_free/free/custom request: %+v %+v %+v %+v", got.ModelFree, got.Free, got.CustomHeaders, got.CustomBody)
	}
}

func TestExpiredAPIKeyDateDoesNotAffectUsability(t *testing.T) {
	p := sampleProviderWithNewFields()
	// Expiry is notice-only: credentials/resolution must be unaffected.
	if !p.HasRequiredCredentials() {
		t.Fatal("expired API key date must not affect HasRequiredCredentials")
	}
	cfg := &Config{ActiveProviders: []string{"p1"}, Providers: []ProviderConfig{p}}
	if !cfg.IsProviderNameActive("p1") {
		t.Fatal("expired API key date must not deactivate provider")
	}
	if _, ok := p.APIKeyExpiryDate(); !ok {
		t.Fatal("expected valid YYYY-MM-DD expiry to parse")
	}
	other := p
	other.APIKeyExpiresAt = "not-a-date"
	if _, ok := other.APIKeyExpiryDate(); ok {
		t.Fatal("malformed expiry must not parse")
	}
	other.APIKeyExpiresAt = ""
	if _, ok := other.APIKeyExpiryDate(); ok {
		t.Fatal("empty expiry must not parse")
	}
}

func TestProviderWithoutAPIKeyStoreRoundTrip(t *testing.T) {
	tmpDir := t.TempDir()
	dbPath := filepath.Join(tmpDir, "gateway.db")
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()

	orig := &Config{
		Port:            "8399",
		ActiveProviders: []string{"keyless"},
		Providers: []ProviderConfig{
			{Name: "keyless", Type: "openai_chat", BaseURL: "https://keyless.example/v1", Models: []string{"m1"}},
		},
	}
	if err := SaveSecretsAndProvidersToDB(db, dbPath, orig, false); err != nil {
		t.Fatalf("save: %v", err)
	}
	loaded := &Config{}
	if err := LoadSecretsAndProvidersFromDB(db, loaded); err != nil {
		t.Fatalf("load: %v", err)
	}
	if len(loaded.Providers) != 1 {
		t.Fatalf("expected 1 provider, got %d", len(loaded.Providers))
	}
	got := loaded.Providers[0]
	if got.APIKey != "" || got.CredentialsJSON != "" {
		t.Fatalf("expected empty credentials to round-trip, got %+v", got)
	}
	if !loaded.IsProviderNameActive("keyless") {
		t.Fatalf("keyless provider should stay active, got %v", loaded.ActiveProviders)
	}
	if !got.HasRequiredCredentials() {
		t.Fatal("empty API key must be acceptable for non-Vertex providers")
	}
}

func TestEffectiveModelFreePrecedence(t *testing.T) {
	yes := true
	no := false
	tests := []struct {
		name  string
		p     ProviderConfig
		model string
		free  bool
		known bool
	}{
		{"model true over provider false", ProviderConfig{Free: &no, ModelFree: map[string]bool{"m": true}}, "m", true, true},
		{"model false over provider true", ProviderConfig{Free: &yes, ModelFree: map[string]bool{"m": false}}, "m", false, true},
		{"provider true with no model entry", ProviderConfig{Free: &yes, ModelFree: map[string]bool{"other": false}}, "m", true, true},
		{"provider unset with model entry", ProviderConfig{ModelFree: map[string]bool{"m": false}}, "m", false, true},
		{"provider unset and no model entry", ProviderConfig{}, "m", false, false},
		{"provider false only", ProviderConfig{Free: &no}, "m", false, true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			free, known := tt.p.EffectiveModelFree(tt.model)
			if free != tt.free || known != tt.known {
				t.Fatalf("EffectiveModelFree(%q) = (%v,%v), want (%v,%v)", tt.model, free, known, tt.free, tt.known)
			}
		})
	}
}

func TestEffectiveQuotaMode(t *testing.T) {
	if (ProviderConfig{}).EffectiveQuotaMode() != "provider" {
		t.Fatal("default quota mode must be provider")
	}
	if (ProviderConfig{QuotaMode: "model"}).EffectiveQuotaMode() != "model" {
		t.Fatal("model quota mode not honored")
	}
	if (ProviderConfig{QuotaMode: "MODEL"}).EffectiveQuotaMode() != "model" {
		t.Fatal("quota mode must be case-insensitive")
	}
	if (ProviderConfig{QuotaMode: "bogus"}).EffectiveQuotaMode() != "provider" {
		t.Fatal("unknown quota mode must fall back to provider")
	}
}
