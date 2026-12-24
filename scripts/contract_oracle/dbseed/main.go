// dbseed creates an isolated Go-schema gateway.db + config.toml fixture
// for the M1 Rust parity tests: 17 providers / 3,652 models / 25 custom
// routes / 2,500 requests / 1,000 thought_signatures, mirroring the M0
// oracle fixture generation (scripts/contract_oracle/oracle) but writing
// directly through the real Go internal/config store code so the Rust
// pool provably opens a Go-created WAL database in place.
//
// All secrets are fake sk-test-* values. It refuses any db/config path
// under a real ~/.lapwing. Callers (Rust tests) always pass mktemp paths
// and set GATEWAY_DATA_DIR/HOME/XDG_CONFIG_HOME under the same temp dir.
package main

import (
	"database/sql"
	"encoding/json"
	"flag"
	"fmt"
	"math/rand"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/openlapwing/openlapwing/internal/config"
	_ "modernc.org/sqlite"
)

func fatalf(format string, args ...interface{}) {
	fmt.Printf("DBSEED FAIL: "+format+"\n", args...)
	os.Exit(1)
}

func refuseRealLapwing(path string) {
	abs, err := filepath.Abs(path)
	if err != nil {
		return
	}
	home, err := os.UserHomeDir()
	if err == nil && home != "" {
		real := filepath.Join(home, ".lapwing")
		if abs == real || strings.HasPrefix(abs, real+string(filepath.Separator)) {
			fatalf("refusing to touch real ~/.lapwing path %s", abs)
		}
	}
}

type provSpec struct {
	name      string
	label     string
	typ       string
	baseURL   string
	apiKey    string
	projectID string
	location  string
	special   []string
}

func buildProviders(stubBase string) ([]config.ProviderConfig, []string, map[string]string) {
	v1 := stubBase + "/v1"
	specs := []provSpec{
		{name: "oracle-openai", label: "Oracle OpenAI", typ: "openai_compatible", baseURL: v1, apiKey: "sk-test-openai-001", special: []string{"oracle-chat-model"}},
		{name: "oracle-openai-429", label: "Oracle 429", typ: "openai_compatible", baseURL: v1, apiKey: "sk-test-429", special: []string{"oracle-429-model"}},
		{name: "oracle-openai-backup", label: "Oracle Backup", typ: "openai_compatible", baseURL: v1, apiKey: "sk-test-openai-backup", special: []string{"oracle-backup-model"}},
		{name: "oracle-responses", label: "Oracle Responses", typ: "openai_responses", baseURL: v1, apiKey: "sk-test-responses", special: []string{"oracle-responses-model"}},
		{name: "oracle-anthropic", label: "Oracle Anthropic", typ: "anthropic", baseURL: stubBase, apiKey: "sk-test-anthropic", special: []string{"oracle-anthropic-model"}},
		{name: "oracle-gemini", label: "Oracle Gemini", typ: "google_ai_studio", baseURL: stubBase, apiKey: "sk-test-gemini", special: []string{"gemini-oracle-flash"}},
		{name: "oracle-vertex", label: "Oracle Vertex", typ: "gcp_vertex_ai", baseURL: stubBase, apiKey: "sk-test-vertex", projectID: "oracle-test-project", location: "global", special: []string{"gemini-oracle-vertex"}},
		{name: "oracle-metadata", label: "Oracle Metadata Probe", typ: "openai_compatible", baseURL: "http://169.254.169.254/v1", apiKey: "sk-test-metadata", special: []string{"oracle-metadata-model"}},
	}
	for i := 1; i <= 9; i++ {
		specs = append(specs, provSpec{
			name: fmt.Sprintf("oracle-fill-%02d", i), label: fmt.Sprintf("Oracle Fill %02d", i),
			typ: "openai_compatible", baseURL: v1, apiKey: fmt.Sprintf("sk-test-fill-%02d", i),
		})
	}
	const totalModels = 3652
	specialCount := 0
	for _, sp := range specs {
		specialCount += len(sp.special)
	}
	bulkTotal := totalModels - specialCount
	bulkProviders := []string{"oracle-openai"}
	for i := 1; i <= 9; i++ {
		bulkProviders = append(bulkProviders, fmt.Sprintf("oracle-fill-%02d", i))
	}
	bulkByProv := map[string][]string{}
	for i := 0; i < bulkTotal; i++ {
		name := fmt.Sprintf("oracle-bulk-model-%06d", i)
		p := bulkProviders[i%len(bulkProviders)]
		bulkByProv[p] = append(bulkByProv[p], name)
	}

	providers := make([]config.ProviderConfig, 0, len(specs))
	names := []string{}
	firstModel := map[string]string{}
	for _, sp := range specs {
		models := append([]string{}, sp.special...)
		models = append(models, bulkByProv[sp.name]...)
		if len(models) > 0 {
			firstModel[sp.name] = models[0]
		}
		status := map[string]config.ModelHealth{}
		for _, m := range models {
			status[m] = config.ModelHealth{Available: true, LatencyMs: 10, UpdatedAt: 1700000000}
		}
		p := config.ProviderConfig{
			Name: sp.name, Label: sp.label, Type: sp.typ, BaseURL: sp.baseURL,
			APIKey: sp.apiKey, ProjectID: sp.projectID, Location: sp.location,
			Models: models, ModelStatus: status,
		}
		switch sp.name {
		case "oracle-openai":
			inP, outP := 1.5, 3.0
			p.CustomHeaders = map[string]string{"X-Oracle-Custom": "oracle-custom-value-123"}
			p.CustomBody = map[string]json.RawMessage{"oracle_custom_body_field": json.RawMessage(`"oracle-body-marker"`)}
			p.ModelContext = map[string]int{"oracle-chat-model": 128000}
			p.ModelPricing = map[string]config.ModelPrice{"oracle-chat-model": {InputPer1M: &inP, OutputPer1M: &outP}}
		case "oracle-gemini":
			p.ModelContext = map[string]int{"gemini-oracle-flash": 1048576}
		}
		providers = append(providers, p)
		names = append(names, sp.name)
	}
	return providers, names, firstModel
}

func buildRoutes(firstModel map[string]string) []config.RouteConfig {
	routes := []config.RouteConfig{}
	add := func(id, strategy string, targets ...config.RouteTarget) {
		routes = append(routes, config.RouteConfig{ID: id, Strategy: strategy, Enabled: config.BoolPtr(true), Targets: targets})
	}
	add("oracle-failover", "priority",
		config.RouteTarget{Provider: "oracle-openai-429", Model: "oracle-429-model", Enabled: config.BoolPtr(true)},
		config.RouteTarget{Provider: "oracle-openai-backup", Model: "oracle-backup-model", Enabled: config.BoolPtr(true)})
	add("oracle-nest-leaf", "priority", config.RouteTarget{Provider: "oracle-openai", Model: "oracle-chat-model", Enabled: config.BoolPtr(true)})
	add("oracle-nest-mid", "priority", config.RouteTarget{Route: "oracle-nest-leaf", Enabled: config.BoolPtr(true)})
	add("oracle-nest-top", "priority", config.RouteTarget{Route: "oracle-nest-mid", Enabled: config.BoolPtr(true)})
	add("oracle-chat-route", "priority", config.RouteTarget{Provider: "oracle-openai", Model: "oracle-chat-model", Enabled: config.BoolPtr(true)})
	fillNames := []string{}
	for i := 1; i <= 9; i++ {
		fillNames = append(fillNames, fmt.Sprintf("oracle-fill-%02d", i))
	}
	for i := 1; i <= 20; i++ {
		p := fillNames[(i-1)%len(fillNames)]
		add(fmt.Sprintf("route-%02d", i), "priority", config.RouteTarget{Provider: p, Model: firstModel[p], Enabled: config.BoolPtr(true)})
	}
	return routes
}

func main() {
	dbPath := flag.String("db", "", "isolated gateway.db path (required)")
	configPath := flag.String("config", "", "isolated config.toml path (required)")
	flag.Parse()
	if *dbPath == "" || *configPath == "" {
		fatalf("-db and -config are required")
	}
	refuseRealLapwing(*dbPath)
	refuseRealLapwing(*configPath)
	// Keep Go config helpers pointed at the isolated dir even if the caller
	// forgot GATEWAY_DATA_DIR (GetDefaultDataDir is consulted by SaveConfig).
	if os.Getenv("GATEWAY_DATA_DIR") == "" {
		_ = os.Setenv("GATEWAY_DATA_DIR", filepath.Dir(*dbPath))
	}
	if err := os.MkdirAll(filepath.Dir(*dbPath), 0700); err != nil {
		fatalf("mkdir db dir: %v", err)
	}
	if err := os.MkdirAll(filepath.Dir(*configPath), 0700); err != nil {
		fatalf("mkdir config dir: %v", err)
	}

	dsn := "file:" + *dbPath + "?_pragma=journal_mode(WAL)&_pragma=synchronous(NORMAL)&_pragma=busy_timeout(5000)"
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		fatalf("open db: %v", err)
	}
	defer db.Close()

	providers, names, firstModel := buildProviders("http://127.0.0.1:18500")
	routes := buildRoutes(firstModel)
	retention := 365
	cfg := &config.Config{
		Host: "127.0.0.1", Port: "18499",
		DefaultModel: "auto", ActiveProviders: names, AffinityPolicy: "sticky",
		AutoFallback: config.BoolPtr(true), LogRetentionDays: &retention,
		Providers: providers, Routes: routes, SetupCompleted: true,
	}
	if err := config.SaveSecretsAndProvidersToDB(db, *dbPath, cfg, false); err != nil {
		fatalf("save providers via Go store: %v", err)
	}
	if err := config.SaveConfig(*configPath, cfg); err != nil {
		fatalf("save config via Go: %v", err)
	}

	// requests schema: base DDL + ALTER backfills mirror internal/metrics.
	if _, err := db.Exec(`CREATE TABLE IF NOT EXISTS requests (
		id INTEGER PRIMARY KEY AUTOINCREMENT,
		timestamp DATETIME NOT NULL, date TEXT NOT NULL, hour TEXT NOT NULL,
		provider TEXT NOT NULL, model TEXT NOT NULL,
		prompt_tokens INTEGER DEFAULT 0, completion_tokens INTEGER DEFAULT 0,
		cached_tokens INTEGER DEFAULT 0, cache_hit INTEGER DEFAULT 0,
		reasoning_tokens INTEGER DEFAULT 0, total_tokens INTEGER DEFAULT 0,
		duration_ms INTEGER DEFAULT 0, success INTEGER NOT NULL, error_msg TEXT)`); err != nil {
		fatalf("requests ddl: %v", err)
	}
	for _, col := range []string{
		"cached_tokens INTEGER DEFAULT 0", "cache_hit INTEGER DEFAULT 0",
		"reasoning_tokens INTEGER DEFAULT 0", "client TEXT DEFAULT 'Unknown'",
		"requested_model TEXT DEFAULT ''", "ttft_ms INTEGER DEFAULT 0",
		"status_code INTEGER DEFAULT 0", "source TEXT DEFAULT 'gateway'",
		"attempts_json TEXT DEFAULT ''", "modality TEXT DEFAULT 'chat'",
		"media_count INTEGER DEFAULT 0", "task_id TEXT DEFAULT ''",
	} {
		_, _ = db.Exec("ALTER TABLE requests ADD COLUMN " + col)
	}

	rng := rand.New(rand.NewSource(42))
	now := time.Now().UTC()
	modelNames := []string{}
	for _, p := range providers {
		modelNames = append(modelNames, p.Models...)
	}
	tx, err := db.Begin()
	if err != nil {
		fatalf("begin requests tx: %v", err)
	}
	stmt, err := tx.Prepare(`INSERT INTO requests
		(timestamp, date, hour, client, requested_model, provider, model, prompt_tokens, completion_tokens, cached_tokens, cache_hit, reasoning_tokens, total_tokens, duration_ms, success, error_msg, ttft_ms, status_code, source, attempts_json, modality, media_count, task_id)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`)
	if err != nil {
		fatalf("prepare requests: %v", err)
	}
	for i := 0; i < 2500; i++ {
		ts := now.Add(-time.Duration(rng.Intn(7*24*60)) * time.Minute)
		tsStr := ts.Format("2006-01-02 15:04:05")
		prov := names[rng.Intn(len(names))]
		model := modelNames[rng.Intn(len(modelNames))]
		prompt := 100 + rng.Intn(4000)
		completion := 20 + rng.Intn(800)
		success, status, errMsg := 1, 200, ""
		if rng.Intn(10) == 0 {
			success, status, errMsg = 0, 502, "oracle seeded failure"
		}
		if _, err := stmt.Exec(tsStr, ts.Format("2006-01-02"), ts.Format("15:00"), "contract-oracle-seed", model,
			prov, model, prompt, completion, 0, 0, rng.Intn(50), prompt+completion,
			50+rng.Intn(2000), success, errMsg, rng.Intn(200), status, "gateway", "", "chat", 0, ""); err != nil {
			_ = stmt.Close()
			_ = tx.Rollback()
			fatalf("insert request %d: %v", i, err)
		}
	}
	_ = stmt.Close()
	if err := tx.Commit(); err != nil {
		fatalf("commit requests: %v", err)
	}

	// thought_signatures + tool_call_reasoning: DDL mirrors internal/adapter/signatures.go.
	if _, err := db.Exec(`CREATE TABLE IF NOT EXISTS thought_signatures (
		call_id TEXT PRIMARY KEY, signature TEXT NOT NULL DEFAULT '', fn_name TEXT NOT NULL DEFAULT '',
		fn_id TEXT NOT NULL DEFAULT '', provider TEXT NOT NULL DEFAULT '', model TEXT NOT NULL DEFAULT '',
		created_at DATETIME DEFAULT CURRENT_TIMESTAMP)`); err != nil {
		fatalf("signatures ddl: %v", err)
	}
	_, _ = db.Exec(`ALTER TABLE thought_signatures ADD COLUMN prefix_parts TEXT NOT NULL DEFAULT ''`)
	if _, err := db.Exec(`CREATE TABLE IF NOT EXISTS tool_call_reasoning (
		call_id TEXT PRIMARY KEY, reasoning TEXT NOT NULL DEFAULT '', provider TEXT NOT NULL DEFAULT '',
		model TEXT NOT NULL DEFAULT '', created_at DATETIME DEFAULT CURRENT_TIMESTAMP)`); err != nil {
		fatalf("reasoning ddl: %v", err)
	}
	nowStr := now.Format("2006-01-02 15:04:05")
	tx2, err := db.Begin()
	if err != nil {
		fatalf("begin sig tx: %v", err)
	}
	sigStmt, err := tx2.Prepare(`INSERT OR REPLACE INTO thought_signatures (call_id, signature, fn_name, fn_id, provider, model, prefix_parts, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)`)
	if err != nil {
		fatalf("prepare signatures: %v", err)
	}
	for i := 0; i < 1000; i++ {
		callID := fmt.Sprintf("oracle-seed-sig-%04d", i)
		sig := fmt.Sprintf("oracle-seeded-signature-%04d", i)
		if i == 0 {
			callID = "oracle-seeded-call-001"
			sig = "oracle-seeded-thought-signature-001"
		}
		if _, err := sigStmt.Exec(callID, sig, "oracle_lookup", callID, "oracle-gemini", "gemini-oracle-flash", "", nowStr); err != nil {
			fatalf("insert signature %d: %v", i, err)
		}
	}
	_ = sigStmt.Close()
	rStmt, err := tx2.Prepare(`INSERT OR REPLACE INTO tool_call_reasoning (call_id, reasoning, provider, model, created_at) VALUES (?, ?, ?, ?, ?)`)
	if err != nil {
		fatalf("prepare reasoning: %v", err)
	}
	for i := 0; i < 100; i++ {
		if _, err := rStmt.Exec(fmt.Sprintf("oracle-seed-reason-%04d", i), "oracle seeded reasoning", "oracle-openai", "oracle-chat-model", nowStr); err != nil {
			fatalf("insert reasoning %d: %v", i, err)
		}
	}
	_ = rStmt.Close()
	if err := tx2.Commit(); err != nil {
		fatalf("commit signatures: %v", err)
	}
	_ = db.Close()
	_ = os.Chmod(*dbPath, 0600)

	totalModels := 0
	for _, p := range providers {
		totalModels += len(p.Models)
	}
	fmt.Printf("DBSEED OK providers=%d models=%d routes=%d requests=2500 signatures=1000 db=%s\n",
		len(providers), totalModels, len(routes), *dbPath)
}
