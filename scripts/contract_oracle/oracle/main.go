// Command oracle drives the M0 golden contract checks against a live Go
// gateway (cmd/server) plus the stubupstream fake upstream. It seeds an
// isolated fixture (17 providers / 3,652 models / 25 custom routes incl. a
// 3-level nested route / 2,500 request rows / 1,000 thought-signature rows),
// exercises all four inference protocols, routing/failover, security guards,
// header sanitization, thoughtSignature recall, and .lapwing-backup export.
// Every check prints one PASS/FAIL line; the final line is
// "CONTRACTS GO: <pass>/<total> PASS|FAIL" and the exit code is non-zero when
// any check fails. All secrets are fake sk-test-* values; the database it
// writes to is the isolated gateway.db selected by the caller (the script
// refuses paths under a real ~/.lapwing).
package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"math/rand"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"

	_ "modernc.org/sqlite"
)

const (
	goldenPassphrase = "oracle-golden-passphrase"
	stubChatText     = "oracle-chat-ok"
)

type harness struct {
	pass     int
	fail     int
	failFast bool
}

func (h *harness) check(name string, ok bool, detail string) bool {
	if ok {
		h.pass++
		fmt.Printf("PASS %s: %s\n", name, detail)
	} else {
		h.fail++
		fmt.Printf("FAIL %s: %s\n", name, detail)
		if h.failFast {
			h.summaryAndExit()
		}
	}
	return ok
}

var contractLabel = "GO"

func (h *harness) summaryAndExit() {
	total := h.pass + h.fail
	if h.fail == 0 {
		fmt.Printf("CONTRACTS %s: %d/%d PASS\n", contractLabel, h.pass, total)
		os.Exit(0)
	}
	fmt.Printf("CONTRACTS %s: %d/%d FAIL\n", contractLabel, h.pass, total)
	os.Exit(1)
}

func (h *harness) fatal(name, detail string) {
	h.check(name, false, detail)
	fmt.Printf("CONTRACTS %s: %d/%d FAIL (aborted)\n", contractLabel, h.pass, h.pass+h.fail)
	os.Exit(1)
}

// --- small JSON navigation helpers (black-box; no internal packages) ---

func asMap(v interface{}) map[string]interface{} {
	if m, ok := v.(map[string]interface{}); ok {
		return m
	}
	return nil
}

func asList(v interface{}) []interface{} {
	if l, ok := v.([]interface{}); ok {
		return l
	}
	return nil
}

func asStr(v interface{}) string {
	if s, ok := v.(string); ok {
		return s
	}
	return ""
}

func asInt(v interface{}) int {
	if f, ok := v.(float64); ok {
		return int(f)
	}
	return 0
}

func findByID(list []interface{}, id string) map[string]interface{} {
	for _, item := range list {
		m := asMap(item)
		if m != nil && asStr(m["id"]) == id {
			return m
		}
	}
	return nil
}

// --- HTTP helpers ---

type httpResult struct {
	Status int
	Header http.Header
	Body   []byte
	Err    error
}

func directClient(timeout time.Duration) *http.Client {
	return &http.Client{
		Timeout:   timeout,
		Transport: &http.Transport{Proxy: nil},
	}
}

func doReq(client *http.Client, method, url string, body []byte, headers map[string]string, hostOverride string) httpResult {
	var rdr io.Reader
	if body != nil {
		rdr = bytes.NewReader(body)
	}
	req, err := http.NewRequestWithContext(context.Background(), method, url, rdr)
	if err != nil {
		return httpResult{Err: err}
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	for k, v := range headers {
		req.Header.Set(k, v)
	}
	if hostOverride != "" {
		req.Host = hostOverride
	}
	resp, err := client.Do(req)
	if err != nil {
		return httpResult{Err: err}
	}
	defer resp.Body.Close()
	b, _ := io.ReadAll(io.LimitReader(resp.Body, 32<<20))
	return httpResult{Status: resp.StatusCode, Header: resp.Header, Body: b}
}

func decodeJSON(b []byte) interface{} {
	var v interface{}
	if err := json.Unmarshal(b, &v); err != nil {
		return nil
	}
	return v
}

func snippet(b []byte, n int) string {
	s := string(b)
	if len(s) > n {
		return s[:n] + "..."
	}
	return s
}

// --- fixture builder ---

type fixture struct {
	config           map[string]interface{} // POST /api/config body
	providerNames    []string
	modelNames       []string
	modelsPerProv    map[string]int
	firstModelByProv map[string]string
}

func buildFixture(stubBase string) *fixture {
	fx := &fixture{modelsPerProv: map[string]int{}, firstModelByProv: map[string]string{}}
	health := func() configHealth { return configHealth{Available: true, LatencyMs: 10, UpdatedAt: 1700000000} }
	_ = health

	type provSpec struct {
		name      string
		label     string
		typ       string
		baseURL   string
		apiKey    string
		projectID string
		location  string
		special   []string
		bulk      bool
		extra     func(m map[string]interface{})
	}
	v1 := stubBase + "/v1"
	specs := []provSpec{
		{name: "oracle-openai", label: "Oracle OpenAI", typ: "openai_compatible", baseURL: v1, apiKey: "sk-test-openai-001", special: []string{"oracle-chat-model"}, bulk: true,
			extra: func(m map[string]interface{}) {
				m["custom_headers"] = map[string]string{"X-Oracle-Custom": "oracle-custom-value-123"}
				m["custom_body"] = map[string]json.RawMessage{"oracle_custom_body_field": json.RawMessage(`"oracle-body-marker"`)}
				m["model_context"] = map[string]int{"oracle-chat-model": 128000}
				inP, outP := 1.5, 3.0
				m["model_pricing"] = map[string]interface{}{"oracle-chat-model": map[string]interface{}{"input_per_1m": &inP, "output_per_1m": &outP}}
			}},
		{name: "oracle-openai-429", label: "Oracle 429", typ: "openai_compatible", baseURL: v1, apiKey: "sk-test-429", special: []string{"oracle-429-model"}},
		{name: "oracle-openai-backup", label: "Oracle Backup", typ: "openai_compatible", baseURL: v1, apiKey: "sk-test-openai-backup", special: []string{"oracle-backup-model"}},
		{name: "oracle-responses", label: "Oracle Responses", typ: "openai_responses", baseURL: v1, apiKey: "sk-test-responses", special: []string{"oracle-responses-model"}},
		{name: "oracle-anthropic", label: "Oracle Anthropic", typ: "anthropic", baseURL: stubBase, apiKey: "sk-test-anthropic", special: []string{"oracle-anthropic-model"}},
		{name: "oracle-gemini", label: "Oracle Gemini", typ: "google_ai_studio", baseURL: stubBase, apiKey: "sk-test-gemini", special: []string{"gemini-oracle-flash"},
			extra: func(m map[string]interface{}) {
				m["model_context"] = map[string]int{"gemini-oracle-flash": 1048576}
			}},
		{name: "oracle-vertex", label: "Oracle Vertex", typ: "gcp_vertex_ai", baseURL: stubBase, apiKey: "sk-test-vertex", projectID: "oracle-test-project", location: "global", special: []string{"gemini-oracle-vertex"}},
		{name: "oracle-metadata", label: "Oracle Metadata Probe", typ: "openai_compatible", baseURL: "http://169.254.169.254/v1", apiKey: "sk-test-metadata", special: []string{"oracle-metadata-model"}},
	}
	for i := 1; i <= 9; i++ {
		specs = append(specs, provSpec{
			name: fmt.Sprintf("oracle-fill-%02d", i), label: fmt.Sprintf("Oracle Fill %02d", i),
			typ: "openai_compatible", baseURL: v1, apiKey: fmt.Sprintf("sk-test-fill-%02d", i), bulk: true,
		})
	}
	// 17 providers: 8 specials + 9 fills. Bulk models go to oracle-openai + the
	// 9 fill providers (10-way round-robin) so every bulk model is unique.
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
	allModels := []string{}
	for _, sp := range specs {
		allModels = append(allModels, sp.special...)
	}
	for i := 0; i < bulkTotal; i++ {
		name := fmt.Sprintf("oracle-bulk-model-%06d", i)
		p := bulkProviders[i%len(bulkProviders)]
		bulkByProv[p] = append(bulkByProv[p], name)
		allModels = append(allModels, name)
	}
	fx.modelNames = allModels

	providers := make([]interface{}, 0, len(specs))
	for _, sp := range specs {
		models := append([]string{}, sp.special...)
		models = append(models, bulkByProv[sp.name]...)
		fx.providerNames = append(fx.providerNames, sp.name)
		fx.modelsPerProv[sp.name] = len(models)
		if len(models) > 0 {
			fx.firstModelByProv[sp.name] = models[0]
		}
		status := map[string]interface{}{}
		for _, m := range models {
			status[m] = map[string]interface{}{"available": true, "latency_ms": 10, "updated_at": 1700000000}
		}
		pm := map[string]interface{}{
			"name": sp.name, "label": sp.label, "type": sp.typ,
			"base_url": sp.baseURL, "api_key": sp.apiKey,
			"models": models, "model_status": status,
		}
		if sp.projectID != "" {
			pm["project_id"] = sp.projectID
		}
		if sp.location != "" {
			pm["location"] = sp.location
		}
		if sp.extra != nil {
			sp.extra(pm)
		}
		providers = append(providers, pm)
	}

	routes := []interface{}{}
	addRoute := func(id, strategy string, targets ...map[string]interface{}) {
		tgts := make([]interface{}, 0, len(targets))
		for _, t := range targets {
			tgts = append(tgts, t)
		}
		routes = append(routes, map[string]interface{}{
			"id": id, "strategy": strategy, "enabled": true, "targets": tgts,
		})
	}
	addRoute("oracle-failover", "priority",
		map[string]interface{}{"provider": "oracle-openai-429", "model": "oracle-429-model", "enabled": true},
		map[string]interface{}{"provider": "oracle-openai-backup", "model": "oracle-backup-model", "enabled": true})
	addRoute("oracle-nest-leaf", "priority",
		map[string]interface{}{"provider": "oracle-openai", "model": "oracle-chat-model", "enabled": true})
	addRoute("oracle-nest-mid", "priority",
		map[string]interface{}{"route": "oracle-nest-leaf", "enabled": true})
	addRoute("oracle-nest-top", "priority",
		map[string]interface{}{"route": "oracle-nest-mid", "enabled": true})
	addRoute("oracle-chat-route", "priority",
		map[string]interface{}{"provider": "oracle-openai", "model": "oracle-chat-model", "enabled": true})
	fillNames := []string{}
	for i := 1; i <= 9; i++ {
		fillNames = append(fillNames, fmt.Sprintf("oracle-fill-%02d", i))
	}
	for i := 1; i <= 20; i++ {
		p := fillNames[(i-1)%len(fillNames)]
		addRoute(fmt.Sprintf("route-%02d", i), "priority",
			map[string]interface{}{"provider": p, "model": fx.firstModelByProv[p], "enabled": true})
	}

	fx.config = map[string]interface{}{
		"host": "127.0.0.1", "port": "18499",
		"default_model": "auto", "active_providers": fx.providerNames,
		"affinity_policy": "sticky", "allow_lan": false,
		"auto_fallback": true, "log_retention_days": 365,
		"verbose_logging": false, "launch_at_login": true, "minimize_to_tray": true,
		"setup_completed": true,
		"providers":       providers, "routes": routes,
	}
	return fx
}

type configHealth struct {
	Available bool  `json:"available"`
	LatencyMs int64 `json:"latency_ms"`
	UpdatedAt int64 `json:"updated_at"`
}

func deepCopyMap(m map[string]interface{}) map[string]interface{} {
	b, _ := json.Marshal(m)
	var out map[string]interface{}
	_ = json.Unmarshal(b, &out)
	return out
}

// --- stub inspection ---

type stubReq struct {
	Seq     int                 `json:"seq"`
	Method  string              `json:"method"`
	Path    string              `json:"path"`
	Query   string              `json:"query"`
	Host    string              `json:"host"`
	Headers map[string][]string `json:"headers"`
	Body    string              `json:"body"`
}

func (s *stubClient) reset() {
	_ = doReq(s.client, http.MethodPost, s.base+"/__oracle__/reset", nil, nil, "")
}

type stubClient struct {
	client *http.Client
	base   string
}

func (s *stubClient) requests() []stubReq {
	res := doReq(s.client, http.MethodGet, s.base+"/__oracle__/requests", nil, nil, "")
	m := asMap(decodeJSON(res.Body))
	out := []stubReq{}
	b, _ := json.Marshal(asList(m["requests"]))
	_ = json.Unmarshal(b, &out)
	return out
}

func (s *stubClient) lastWhere(substr string) *stubReq {
	reqs := s.requests()
	for i := len(reqs) - 1; i >= 0; i-- {
		if strings.Contains(reqs[i].Path, substr) {
			return &reqs[i]
		}
	}
	return nil
}

func headerHas(req *stubReq, name, substr string) bool {
	if req == nil {
		return false
	}
	for k, vs := range req.Headers {
		if strings.EqualFold(k, name) {
			for _, v := range vs {
				if strings.Contains(v, substr) {
					return true
				}
			}
		}
	}
	return false
}

// --- logs helpers ---

type logItem struct {
	ID           int64  `json:"id"`
	Provider     string `json:"provider"`
	Model        string `json:"model"`
	PromptTokens int    `json:"prompt_tokens"`
	Success      bool   `json:"success"`
	Attempts     []struct {
		Provider   string `json:"provider"`
		Model      string `json:"model"`
		Outcome    string `json:"outcome"`
		StatusCode int    `json:"status_code"`
	} `json:"attempts"`
}

type logsResult struct {
	Total int       `json:"total"`
	Items []logItem `json:"items"`
}

func queryLogs(client *http.Client, gateway, query string) logsResult {
	res := doReq(client, http.MethodGet, gateway+"/api/logs?"+query, nil, nil, "")
	var out logsResult
	_ = json.Unmarshal(res.Body, &out)
	return out
}

func pollLogsTotal(client *http.Client, gateway, provider, model string, wantAtLeast int, timeout time.Duration) logsResult {
	q := fmt.Sprintf("provider=%s&model=%s&page=1&page_size=5", provider, model)
	deadline := time.Now().Add(timeout)
	var last logsResult
	for {
		last = queryLogs(client, gateway, q)
		if last.Total >= wantAtLeast {
			return last
		}
		if time.Now().After(deadline) {
			return last
		}
		time.Sleep(150 * time.Millisecond)
	}
}

// --- DB seeding (isolated gateway.db only) ---

func openDB(dbPath string) (*sql.DB, error) {
	dsn := "file:" + dbPath + "?_pragma=busy_timeout(5000)&_pragma=journal_mode(WAL)"
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, err
	}
	if err := db.Ping(); err != nil {
		_ = db.Close()
		return nil, err
	}
	return db, nil
}

func seedDB(dbPath string, fx *fixture) error {
	db, err := openDB(dbPath)
	if err != nil {
		return err
	}
	defer db.Close()

	// Verify the requests schema the server created at boot.
	rows, err := db.Query(`PRAGMA table_info(requests)`)
	if err != nil {
		return fmt.Errorf("requests table_info: %w", err)
	}
	cols := map[string]bool{}
	for rows.Next() {
		var cid int
		var name, typ string
		var notnull int
		var dflt interface{}
		var pk int
		if err := rows.Scan(&cid, &name, &typ, &notnull, &dflt, &pk); err == nil {
			cols[name] = true
		}
	}
	_ = rows.Close()
	for _, want := range []string{"attempts_json", "modality", "task_id", "client", "requested_model", "status_code"} {
		if !cols[want] {
			return fmt.Errorf("requests schema missing column %s (server ALTERs not applied?)", want)
		}
	}

	rng := rand.New(rand.NewSource(42))
	now := time.Now().UTC()
	tx, err := db.Begin()
	if err != nil {
		return err
	}
	stmt, err := tx.Prepare(`INSERT INTO requests
		(timestamp, date, hour, client, requested_model, provider, model, prompt_tokens, completion_tokens, cached_tokens, cache_hit, reasoning_tokens, total_tokens, duration_ms, success, error_msg, ttft_ms, status_code, source, attempts_json, modality, media_count, task_id)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`)
	if err != nil {
		_ = tx.Rollback()
		return err
	}
	attemptsSample := `[{"ordinal":1,"provider":"oracle-openai-429","model":"oracle-429-model","outcome":"rate_limit","status_code":429,"duration_ms":12},{"ordinal":2,"provider":"oracle-openai-backup","model":"oracle-backup-model","outcome":"ok","status_code":200,"duration_ms":30}]`
	for i := 0; i < 2500; i++ {
		ts := now.Add(-time.Duration(rng.Intn(7*24*60)) * time.Minute)
		tsStr := ts.Format("2006-01-02 15:04:05")
		prov := fx.providerNames[rng.Intn(len(fx.providerNames))]
		model := fx.modelNames[rng.Intn(len(fx.modelNames))]
		prompt := 100 + rng.Intn(4000)
		completion := 20 + rng.Intn(800)
		cached := 0
		cacheHit := 0
		if rng.Intn(5) == 0 {
			cached = prompt / 4
			cacheHit = 1
		}
		success := 1
		status := 200
		errMsg := ""
		if rng.Intn(10) == 0 {
			success = 0
			status = 502
			errMsg = "oracle seeded failure"
		}
		attempts := ""
		if i%100 == 0 {
			attempts = attemptsSample
		}
		if _, err := stmt.Exec(tsStr, ts.Format("2006-01-02"), ts.Format("15:00"), "contract-oracle-seed", model,
			prov, model, prompt, completion, cached, cacheHit, rng.Intn(50), prompt+completion,
			50+rng.Intn(2000), success, errMsg, rng.Intn(200), status, "gateway", attempts, "chat", 0, ""); err != nil {
			_ = stmt.Close()
			_ = tx.Rollback()
			return fmt.Errorf("insert request %d: %w", i, err)
		}
	}
	_ = stmt.Close()
	if err := tx.Commit(); err != nil {
		return fmt.Errorf("seed requests commit: %w", err)
	}

	// thought_signatures + tool_call_reasoning (DDL mirrors internal/adapter/signatures.go).
	if _, err := db.Exec(`CREATE TABLE IF NOT EXISTS thought_signatures (
		call_id TEXT PRIMARY KEY, signature TEXT NOT NULL DEFAULT '', fn_name TEXT NOT NULL DEFAULT '',
		fn_id TEXT NOT NULL DEFAULT '', provider TEXT NOT NULL DEFAULT '', model TEXT NOT NULL DEFAULT '',
		created_at DATETIME DEFAULT CURRENT_TIMESTAMP)`); err != nil {
		return err
	}
	_, _ = db.Exec(`ALTER TABLE thought_signatures ADD COLUMN prefix_parts TEXT NOT NULL DEFAULT ''`)
	if _, err := db.Exec(`CREATE TABLE IF NOT EXISTS tool_call_reasoning (
		call_id TEXT PRIMARY KEY, reasoning TEXT NOT NULL DEFAULT '', provider TEXT NOT NULL DEFAULT '',
		model TEXT NOT NULL DEFAULT '', created_at DATETIME DEFAULT CURRENT_TIMESTAMP)`); err != nil {
		return err
	}
	tx2, err := db.Begin()
	if err != nil {
		return err
	}
	sigStmt, err := tx2.Prepare(`INSERT OR REPLACE INTO thought_signatures (call_id, signature, fn_name, fn_id, provider, model, prefix_parts, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)`)
	if err != nil {
		_ = tx2.Rollback()
		return err
	}
	nowStr := now.Format("2006-01-02 15:04:05")
	for i := 0; i < 1000; i++ {
		callID := fmt.Sprintf("oracle-seed-sig-%04d", i)
		sig := fmt.Sprintf("oracle-seeded-signature-%04d", i)
		if i == 0 {
			callID = "oracle-seeded-call-001"
			sig = "oracle-seeded-thought-signature-001"
		}
		prefix := ""
		if i%10 == 0 && i != 0 {
			prefix = `[{"text":"oracle-prefix-part"}]`
		}
		if _, err := sigStmt.Exec(callID, sig, "oracle_lookup", callID, "oracle-gemini", "gemini-oracle-flash", prefix, nowStr); err != nil {
			_ = sigStmt.Close()
			_ = tx2.Rollback()
			return fmt.Errorf("insert signature %d: %w", i, err)
		}
	}
	_ = sigStmt.Close()
	rStmt, err := tx2.Prepare(`INSERT OR REPLACE INTO tool_call_reasoning (call_id, reasoning, provider, model, created_at) VALUES (?, ?, ?, ?, ?)`)
	if err != nil {
		_ = tx2.Rollback()
		return err
	}
	for i := 0; i < 100; i++ {
		if _, err := rStmt.Exec(fmt.Sprintf("oracle-seed-reason-%04d", i), "oracle seeded reasoning", "oracle-openai", "oracle-chat-model", nowStr); err != nil {
			_ = rStmt.Close()
			_ = tx2.Rollback()
			return fmt.Errorf("insert reasoning %d: %w", i, err)
		}
	}
	_ = rStmt.Close()
	if err := tx2.Commit(); err != nil {
		return fmt.Errorf("seed signatures commit: %w", err)
	}
	return nil
}

func countRows(dbPath, table string) (int, error) {
	db, err := openDB(dbPath)
	if err != nil {
		return 0, err
	}
	defer db.Close()
	var n int
	err = db.QueryRow(fmt.Sprintf("SELECT COUNT(*) FROM %s", table)).Scan(&n)
	return n, err
}

func querySignature(dbPath, callID string) (string, error) {
	db, err := openDB(dbPath)
	if err != nil {
		return "", err
	}
	defer db.Close()
	var sig string
	err = db.QueryRow(`SELECT signature FROM thought_signatures WHERE call_id = ?`, callID).Scan(&sig)
	return sig, err
}

// --- main ---

func main() {
	gateway := flag.String("gateway", "http://127.0.0.1:18499", "gateway base URL")
	stubBase := flag.String("stub", "http://127.0.0.1:18500", "stub upstream base URL")
	dbPath := flag.String("db", "", "isolated gateway.db path (required)")
	configPath := flag.String("config", "", "isolated config.toml path (secret scan)")
	fixtureDir := flag.String("fixture-dir", "", "directory for generated backup fixture")
	goldenFixture := flag.String("golden-fixture", "", "repo golden .lapwing-backup path")
	updateGolden := flag.Bool("update-golden", false, "overwrite repo golden fixture with fresh export")
	passphrase := flag.String("passphrase", goldenPassphrase, "backup passphrase (test-only)")
	failFast := flag.Bool("fail-fast", false, "exit on first failure")
	label := flag.String("label", "GO", "summary label (GO or RUST)")
	flag.Parse()
	contractLabel = *label

	h := &harness{failFast: *failFast}
	if *dbPath == "" {
		h.check("infra-db-path", false, "-db is required")
		h.summaryAndExit()
	}
	if strings.Contains(*dbPath, ".lapwing") {
		h.check("infra-isolation", false, "refusing db path under ~/.lapwing: "+*dbPath)
		h.summaryAndExit()
	}
	client := directClient(30 * time.Second)
	stub := &stubClient{client: client, base: *stubBase}
	gw := *gateway

	// Seed fixture config via the real admin API.
	fx := buildFixture(*stubBase)
	cfgBytes, _ := json.Marshal(fx.config)
	res := doReq(client, http.MethodPost, gw+"/api/config", cfgBytes, nil, "")
	if res.Err != nil || res.Status != http.StatusOK {
		h.fatal("seed-config", fmt.Sprintf("POST /api/config status=%d err=%v body=%s", res.Status, res.Err, snippet(res.Body, 300)))
	}
	h.check("seed-config-accepted", true, "POST /api/config 200 with 17 providers / 3652 models / 25 routes")

	// Counts via GET /api/config.
	res = doReq(client, http.MethodGet, gw+"/api/config", nil, nil, "")
	root := asMap(decodeJSON(res.Body))
	cfgOut := asMap(root["config"])
	provs := asList(cfgOut["providers"])
	routesOut := asList(cfgOut["routes"])
	h.check("config-providers-17", res.Status == 200 && len(provs) == 17, fmt.Sprintf("GET /api/config providers=%d routes=%d", len(provs), len(routesOut)))
	h.check("config-routes-25", len(routesOut) == 25, fmt.Sprintf("custom routes=%d (plus built-in auto)", len(routesOut)))
	// Masked keys in API output.
	leaked := false
	masked := false
	for _, p := range provs {
		k := asStr(asMap(p)["api_key"])
		if strings.HasPrefix(k, "sk-test-") && !strings.Contains(k, "\u2022") {
			leaked = true
		}
		if strings.Contains(k, "\u2022") {
			masked = true
		}
	}
	h.check("config-api-keys-masked", !leaked && masked, "GET /api/config masks provider keys (no plaintext sk-test-*)")
	// No secrets in config.toml on disk.
	if *configPath != "" {
		if b, err := os.ReadFile(*configPath); err == nil {
			h.check("config-toml-no-secrets", !strings.Contains(string(b), "sk-test-"), "config.toml contains no sk-test-* secrets")
		} else {
			h.check("config-toml-no-secrets", false, "cannot read config.toml: "+err.Error())
		}
	}

	// Seed request + signature rows directly into the isolated DB.
	if err := seedDB(*dbPath, fx); err != nil {
		h.fatal("seed-db", err.Error())
	}
	h.check("seed-db-rows", true, "inserted 2500 requests + 1000 thought_signatures + 100 tool_call_reasoning")

	// 1. Health.
	res = doReq(client, http.MethodGet, gw+"/api/health", nil, nil, "")
	health := asMap(decodeJSON(res.Body))
	h.check("health-200", res.Status == 200 && asStr(health["status"]) == "ok" && asStr(health["port"]) == "18499",
		fmt.Sprintf("status=%d body_port=%v", res.Status, health["port"]))

	// 2. OpenAI model catalog.
	res = doReq(client, http.MethodGet, gw+"/v1/models", nil, nil, "")
	catalog := asMap(decodeJSON(res.Body))
	data := asList(catalog["data"])
	h.check("models-openai-shape", res.Status == 200 && asStr(catalog["object"]) == "list" && len(data) >= 3652,
		fmt.Sprintf("status=%d entries=%d (3652 models + 26 route entries expected)", res.Status, len(data)))
	h.check("models-openai-seeded-present", findByID(data, "oracle-chat-model") != nil && findByID(data, "gemini-oracle-flash") != nil && findByID(data, "oracle-metadata-model") != nil,
		"contains oracle-chat-model, gemini-oracle-flash, oracle-metadata-model")
	h.check("models-openai-routes-present", findByID(data, "oracle-nest-top") != nil && findByID(data, "oracle-failover") != nil && findByID(data, "auto") != nil,
		"contains route entries oracle-nest-top, oracle-failover, auto")
	chatEntry := findByID(data, "oracle-chat-model")
	h.check("models-context-metadata", chatEntry != nil && asInt(chatEntry["context_length"]) == 128000,
		fmt.Sprintf("oracle-chat-model context_length=%v (seeded 128000)", chatEntry["context_length"]))

	// 3. Gemini model catalog shape (same handler, models[] view).
	res = doReq(client, http.MethodGet, gw+"/v1beta/models", nil, nil, "")
	gemCat := asMap(decodeJSON(res.Body))
	gModels := asList(gemCat["models"])
	gFound := false
	gHasMethods := false
	for _, item := range gModels {
		m := asMap(item)
		if asStr(m["name"]) == "models/gemini-oracle-flash" {
			gFound = true
			for _, meth := range asList(m["supportedGenerationMethods"]) {
				if asStr(meth) == "generateContent" {
					gHasMethods = true
				}
			}
		}
	}
	h.check("models-gemini-shape", res.Status == 200 && gFound && gHasMethods && len(gModels) == len(data),
		fmt.Sprintf("status=%d gemini_models=%d openai_entries=%d", res.Status, len(gModels), len(data)))

	// 4. /api/models smoke: Go ignores offset/limit (legacy full list, so
	// oracle-chat-model is present); Rust paginates (limit=2 -> two entries,
	// total >= 3652, has_more=true). Both satisfy the contract.
	res = doReq(client, http.MethodGet, gw+"/api/models?limit=2&offset=0", nil, nil, "")
	apiCat := asMap(decodeJSON(res.Body))
	apiData := asList(apiCat["data"])
	apiTotal := asInt(apiCat["total"])
	apiPaginatedOK := apiTotal >= 3652 && len(apiData) <= 2 && apiCat["has_more"] == true
	apiLegacyOK := findByID(apiData, "oracle-chat-model") != nil
	h.check("api-models-smoke", res.Status == 200 && (apiPaginatedOK || apiLegacyOK),
		fmt.Sprintf("status=%d entries=%d total=%v has_more=%v", res.Status, len(apiData), apiCat["total"], apiCat["has_more"]))

	// 5. Seeded logs visible via admin API (keyword matches seeded client).
	seededLogs := queryLogs(client, gw, "keyword=contract-oracle-seed&page=1&page_size=1")
	h.check("logs-seeded-2500", seededLogs.Total == 2500, fmt.Sprintf("total(seed client)=%d want 2500", seededLogs.Total))

	// 6. Seeded signatures count (before live round-trip adds a row).
	if n, err := countRows(*dbPath, "thought_signatures"); err == nil {
		h.check("signatures-seeded-1000", n == 1000, fmt.Sprintf("thought_signatures=%d want 1000", n))
	} else {
		h.check("signatures-seeded-1000", false, err.Error())
	}

	// Helper for chat calls.
	postChat := func(model string, payload map[string]interface{}, headers map[string]string) httpResult {
		if payload["model"] == nil {
			payload["model"] = model
		}
		b, _ := json.Marshal(payload)
		return doReq(client, http.MethodPost, gw+"/v1/chat/completions", b, headers, "")
	}
	chatText := func(res httpResult) string {
		root := asMap(decodeJSON(res.Body))
		choices := asList(root["choices"])
		if len(choices) == 0 {
			return ""
		}
		return asStr(asMap(asMap(choices[0])["message"])["content"])
	}

	// 7. OpenAI Chat basic + 1 log row.
	baseline := queryLogs(client, gw, "provider=oracle-openai&model=oracle-chat-model&page=1&page_size=1").Total
	res = postChat("oracle-chat-model", map[string]interface{}{"messages": []interface{}{map[string]interface{}{"role": "user", "content": "hello oracle"}}}, nil)
	chatRoot := asMap(decodeJSON(res.Body))
	usage := asMap(chatRoot["usage"])
	h.check("chat-openai-content", res.Status == 200 && chatText(res) == stubChatText && res.Header.Get("X-Provider") == "oracle-openai",
		fmt.Sprintf("status=%d text=%q x-provider=%q", res.Status, chatText(res), res.Header.Get("X-Provider")))
	h.check("chat-openai-usage", asInt(usage["prompt_tokens"]) == 11 && asInt(usage["completion_tokens"]) == 7,
		fmt.Sprintf("prompt=%v completion=%v (stub 11/7)", usage["prompt_tokens"], usage["completion_tokens"]))
	after := pollLogsTotal(client, gw, "oracle-openai", "oracle-chat-model", baseline+1, 6*time.Second)
	logOK := after.Total == baseline+1 && len(after.Items) > 0 && after.Items[0].PromptTokens == 11 && after.Items[0].Success
	h.check("chat-openai-logged-once", logOK, fmt.Sprintf("logs %d->%d newest_prompt=%v success=%v", baseline, after.Total, func() int {
		if len(after.Items) > 0 {
			return after.Items[0].PromptTokens
		}
		return -1
	}(), func() bool {
		if len(after.Items) > 0 {
			return after.Items[0].Success
		}
		return false
	}()))

	// 8. OpenAI Responses.
	resB, _ := json.Marshal(map[string]interface{}{"model": "oracle-responses-model", "input": "hello oracle"})
	res = doReq(client, http.MethodPost, gw+"/v1/responses", resB, nil, "")
	respRoot := asMap(decodeJSON(res.Body))
	respText := ""
	for _, item := range asList(respRoot["output"]) {
		for _, c := range asList(asMap(item)["content"]) {
			respText += asStr(asMap(c)["text"])
		}
	}
	respUsage := asMap(respRoot["usage"])
	h.check("responses-openai", res.Status == 200 && respText == "oracle-responses-ok" && asInt(respUsage["input_tokens"]) == 13,
		fmt.Sprintf("status=%d text=%q input_tokens=%v", res.Status, respText, respUsage["input_tokens"]))

	// 9. Anthropic Messages + count_tokens.
	resB, _ = json.Marshal(map[string]interface{}{"model": "oracle-anthropic-model", "max_tokens": 64, "messages": []interface{}{map[string]interface{}{"role": "user", "content": "hello oracle"}}})
	res = doReq(client, http.MethodPost, gw+"/v1/messages", resB, nil, "")
	anthRoot := asMap(decodeJSON(res.Body))
	anthText := ""
	for _, blk := range asList(anthRoot["content"]) {
		anthText += asStr(asMap(blk)["text"])
	}
	anthUsage := asMap(anthRoot["usage"])
	h.check("anthropic-messages", res.Status == 200 && anthText == "oracle-anthropic-ok" && asInt(anthUsage["output_tokens"]) == 9,
		fmt.Sprintf("status=%d text=%q output_tokens=%v input_tokens=%v", res.Status, anthText, anthUsage["output_tokens"], anthUsage["input_tokens"]))
	resB, _ = json.Marshal(map[string]interface{}{"model": "oracle-anthropic-model", "messages": []interface{}{map[string]interface{}{"role": "user", "content": "hello oracle"}}})
	res = doReq(client, http.MethodPost, gw+"/v1/messages/count_tokens", resB, nil, "")
	cntRoot := asMap(decodeJSON(res.Body))
	h.check("anthropic-count-tokens", res.Status == 200 && asInt(cntRoot["input_tokens"]) > 0,
		fmt.Sprintf("status=%d input_tokens=%v", res.Status, cntRoot["input_tokens"]))

	// 10. Gemini Native generateContent.
	resB, _ = json.Marshal(map[string]interface{}{"contents": []interface{}{map[string]interface{}{"role": "user", "parts": []interface{}{map[string]interface{}{"text": "hello oracle"}}}}})
	res = doReq(client, http.MethodPost, gw+"/v1beta/models/gemini-oracle-flash:generateContent", resB, nil, "")
	gemRoot := asMap(decodeJSON(res.Body))
	gemText := ""
	cands := asList(gemRoot["candidates"])
	if len(cands) > 0 {
		parts := asList(asMap(asMap(cands[0])["content"])["parts"])
		for _, p := range parts {
			gemText += asStr(asMap(p)["text"])
		}
	}
	gemUsage := asMap(gemRoot["usageMetadata"])
	h.check("gemini-generate", res.Status == 200 && gemText == "oracle-gemini-ok" && asInt(gemUsage["promptTokenCount"]) == 19,
		fmt.Sprintf("status=%d text=%q promptTokenCount=%v", res.Status, gemText, gemUsage["promptTokenCount"]))

	// 11. Vertex (API-key) generateContent against stub + path/query shape.
	stub.reset()
	res = doReq(client, http.MethodPost, gw+"/v1beta/models/gemini-oracle-vertex:generateContent", resB, nil, "")
	vReq := stub.lastWhere(":generateContent")
	vOK := res.Status == 200 && vReq != nil &&
		strings.Contains(vReq.Path, "/projects/oracle-test-project/locations/global/publishers/google/models/gemini-oracle-vertex:generateContent") &&
		strings.Contains(vReq.Query, "key=sk-test-vertex")
	vPath := ""
	if vReq != nil {
		vPath = vReq.Path + "?" + vReq.Query
	}
	h.check("vertex-generate", vOK, fmt.Sprintf("status=%d stub=%s", res.Status, vPath))

	// 12. Nested route (3 levels) resolves to leaf provider.
	res = postChat("oracle-nest-top", map[string]interface{}{"messages": []interface{}{map[string]interface{}{"role": "user", "content": "nested please"}}}, nil)
	h.check("nested-route-resolves", res.Status == 200 && chatText(res) == stubChatText && res.Header.Get("X-Provider") == "oracle-openai",
		fmt.Sprintf("status=%d text=%q x-provider=%q", res.Status, chatText(res), res.Header.Get("X-Provider")))

	// 13. 429 failover on priority route + single log row with attempts.
	stub.reset()
	foBaseline := queryLogs(client, gw, "provider=oracle-openai-backup&model=oracle-backup-model&page=1&page_size=1").Total
	res = postChat("oracle-failover", map[string]interface{}{"messages": []interface{}{map[string]interface{}{"role": "user", "content": "failover please"}}}, nil)
	h.check("failover-429-succeeds", res.Status == 200 && chatText(res) == stubChatText && res.Header.Get("X-Provider") == "oracle-openai-backup",
		fmt.Sprintf("status=%d text=%q x-provider=%q", res.Status, chatText(res), res.Header.Get("X-Provider")))
	foLogs := pollLogsTotal(client, gw, "oracle-openai-backup", "oracle-backup-model", foBaseline+1, 6*time.Second)
	foDetail := fmt.Sprintf("logs %d->%d", foBaseline, foLogs.Total)
	foAttemptsOK := false
	if len(foLogs.Items) > 0 {
		attempts := foLogs.Items[0].Attempts
		foDetail += fmt.Sprintf(" attempts=%d newest_success=%v", len(attempts), foLogs.Items[0].Success)
		if len(attempts) >= 2 && attempts[0].Provider == "oracle-openai-429" && attempts[len(attempts)-1].Provider == "oracle-openai-backup" && foLogs.Items[0].Success {
			foAttemptsOK = true
			foDetail += fmt.Sprintf(" first_outcome=%s/%d last_outcome=%s", attempts[0].Outcome, attempts[0].StatusCode, attempts[len(attempts)-1].Outcome)
		}
	}
	h.check("failover-single-log-row", foLogs.Total == foBaseline+1 && foAttemptsOK, foDetail)
	saw429 := false
	sawBackup := false
	for _, sr := range stub.requests() {
		if headerHas(&sr, "Authorization", "sk-test-429") {
			saw429 = true
		}
		if headerHas(&sr, "Authorization", "sk-test-openai-backup") {
			sawBackup = true
		}
	}
	h.check("failover-stub-saw-both", saw429 && sawBackup, fmt.Sprintf("stub saw 429-provider=%v backup-provider=%v", saw429, sawBackup))

	// 14. Route cycle / unknown-ref rejection (must not clobber live config).
	cycleCfg := deepCopyMap(fx.config)
	cycleCfg["routes"] = []interface{}{
		map[string]interface{}{"id": "oracle-cycle-a", "strategy": "priority", "enabled": true, "targets": []interface{}{map[string]interface{}{"route": "oracle-cycle-b", "enabled": true}}},
		map[string]interface{}{"id": "oracle-cycle-b", "strategy": "priority", "enabled": true, "targets": []interface{}{map[string]interface{}{"route": "oracle-cycle-a", "enabled": true}}},
	}
	cycleBody, _ := json.Marshal(cycleCfg)
	res = doReq(client, http.MethodPost, gw+"/api/config", cycleBody, nil, "")
	h.check("route-cycle-config-400", res.Status == 400, fmt.Sprintf("status=%d body=%s", res.Status, snippet(res.Body, 160)))
	selfBody, _ := json.Marshal(map[string]interface{}{"id": "oracle-cycle-self", "strategy": "priority", "targets": []interface{}{map[string]interface{}{"route": "oracle-cycle-self"}}})
	res = doReq(client, http.MethodPost, gw+"/api/routes", selfBody, nil, "")
	h.check("route-cycle-self-400", res.Status == 400, fmt.Sprintf("status=%d body=%s", res.Status, snippet(res.Body, 160)))
	unknownCfg := deepCopyMap(fx.config)
	unknownCfg["routes"] = []interface{}{
		map[string]interface{}{"id": "oracle-bad-ref", "strategy": "priority", "enabled": true, "targets": []interface{}{map[string]interface{}{"route": "no-such-route", "enabled": true}}},
	}
	unknownBody, _ := json.Marshal(unknownCfg)
	res = doReq(client, http.MethodPost, gw+"/api/config", unknownBody, nil, "")
	h.check("route-unknown-ref-400", res.Status == 400, fmt.Sprintf("status=%d body=%s", res.Status, snippet(res.Body, 160)))
	res = doReq(client, http.MethodGet, gw+"/api/config", nil, nil, "")
	afterCfg := asMap(asMap(decodeJSON(res.Body))["config"])
	h.check("route-rejections-preserve-config", len(asList(afterCfg["routes"])) == 25 && len(asList(afterCfg["providers"])) == 17,
		fmt.Sprintf("after rejections routes=%d providers=%d (unchanged)", len(asList(afterCfg["routes"])), len(asList(afterCfg["providers"]))))

	// 15. DNS-rebinding Host guard on admin API.
	res = doReq(client, http.MethodGet, gw+"/api/config", nil, nil, "localhost.evil.example:18499")
	h.check("dns-rebinding-evil-host-403", res.Status == 403, fmt.Sprintf("status=%d body=%s", res.Status, snippet(res.Body, 120)))
	res = doReq(client, http.MethodGet, gw+"/api/health", nil, nil, "0.0.0.0:18499")
	h.check("dns-rebinding-zero-host-403", res.Status == 403, fmt.Sprintf("status=%d body=%s", res.Status, snippet(res.Body, 120)))
	res = doReq(client, http.MethodGet, gw+"/api/health", nil, nil, "localhost:18499")
	h.check("host-localhost-allowed-200", res.Status == 200, fmt.Sprintf("status=%d", res.Status))

	// 16. SSRF: remote media URLs to metadata/loopback are never fetched;
	// the Gemini builder substitutes a "[Remote Media: ...]" placeholder.
	ssrfChat := func(mediaURL string) httpResult {
		return postChat("gemini-oracle-flash", map[string]interface{}{
			"messages": []interface{}{map[string]interface{}{"role": "user", "content": []interface{}{
				map[string]interface{}{"type": "text", "text": "describe this image"},
				map[string]interface{}{"type": "image_url", "image_url": map[string]interface{}{"url": mediaURL}},
			}}},
		}, nil)
	}
	stub.reset()
	res = ssrfChat("http://169.254.169.254/latest/meta-data/image.png")
	gReq := stub.lastWhere(":generateContent")
	h.check("ssrf-media-metadata-blocked", res.Status == 200 && gReq != nil && strings.Contains(gReq.Body, "[Remote Media: http://169.254.169.254/latest/meta-data/image.png]"),
		fmt.Sprintf("status=%d stub_placeholder=%v", res.Status, gReq != nil && strings.Contains(gReq.Body, "[Remote Media:")))
	stub.reset()
	res = ssrfChat("http://127.0.0.1:18500/secret.png")
	gReq = stub.lastWhere(":generateContent")
	fetchedSecret := false
	for _, sr := range stub.requests() {
		if strings.Contains(sr.Path, "secret.png") {
			fetchedSecret = true
		}
	}
	h.check("ssrf-media-loopback-blocked", res.Status == 200 && gReq != nil && strings.Contains(gReq.Body, "[Remote Media: http://127.0.0.1:18500/secret.png]") && !fetchedSecret,
		fmt.Sprintf("status=%d placeholder=%v fetched_secret=%v", res.Status, gReq != nil && strings.Contains(gReq.Body, "[Remote Media:"), fetchedSecret))

	// 17. SSRF/provider-base probe: config save accepts a metadata base URL in
	// current Go (no save-time block); a targeted request must fail (never
	// return stub content). Loopback bases are allowed by design (all stub
	// providers above prove it). TODO(M2/M3): decide save-time metadata deny.
	{
		start := time.Now()
		b, _ := json.Marshal(map[string]interface{}{"model": "oracle-metadata-model", "messages": []interface{}{map[string]interface{}{"role": "user", "content": "metadata probe"}}})
		mres := doReq(directClient(30*time.Second), http.MethodPost, gw+"/v1/chat/completions", b, map[string]string{"X-Target-Provider": "oracle-metadata"}, "")
		elapsed := time.Since(start).Round(time.Millisecond)
		blocked := mres.Err != nil || mres.Status >= 400
		detail := fmt.Sprintf("status=%d err=%v elapsed=%s body=%s", mres.Status, mres.Err, elapsed, snippet(mres.Body, 160))
		h.check("ssrf-provider-metadata-not-served", blocked, detail+" (save-time base_url currently accepted; request fails at dial)")
	}

	// 18. Header sanitization.
	stub.reset()
	res = postChat("oracle-chat-model", map[string]interface{}{"messages": []interface{}{map[string]interface{}{"role": "user", "content": "header check"}}}, nil)
	cReq := stub.lastWhere("/chat/completions")
	h.check("header-custom-passthrough", res.Status == 200 && headerHas(cReq, "X-Oracle-Custom", "oracle-custom-value-123") && cReq != nil && strings.Contains(cReq.Body, "oracle-body-marker"),
		fmt.Sprintf("status=%d custom_header=%v custom_body=%v", res.Status, headerHas(cReq, "X-Oracle-Custom", "oracle-custom-value-123"), cReq != nil && strings.Contains(cReq.Body, "oracle-body-marker")))
	evilCfg := deepCopyMap(fx.config)
	if provs2 := asList(evilCfg["providers"]); len(provs2) > 0 {
		if m0 := asMap(provs2[0]); m0 != nil {
			m0["custom_headers"] = map[string]interface{}{"Host": "evil.example"}
		}
	}
	evilBody, _ := json.Marshal(evilCfg)
	res = doReq(client, http.MethodPost, gw+"/api/config", evilBody, nil, "")
	h.check("header-forbidden-host-save-400", res.Status == 400, fmt.Sprintf("status=%d body=%s", res.Status, snippet(res.Body, 160)))
	stub.reset()
	res = postChat("oracle-chat-model", map[string]interface{}{"messages": []interface{}{map[string]interface{}{"role": "user", "content": "ua check"}}},
		map[string]string{"User-Agent": "oracle-contract-agent/1.0", "X-Evil-Inject": "pwned"})
	cReq = stub.lastWhere("/chat/completions")
	uaOK := headerHas(cReq, "User-Agent", "oracle-contract-agent/1.0")
	evilLeaked := headerHas(cReq, "X-Evil-Inject", "pwned")
	hostOK := cReq != nil && cReq.Host == "127.0.0.1:18500"
	h.check("header-client-allowlist", res.Status == 200 && uaOK && !evilLeaked && hostOK,
		fmt.Sprintf("status=%d ua_forwarded=%v evil_leaked=%v stub_host=%q", res.Status, uaOK, evilLeaked, func() string {
			if cReq != nil {
				return cReq.Host
			}
			return ""
		}()))

	// 19. thoughtSignature: seeded DB recall (row inserted after boot -> L1 miss -> SQLite).
	stub.reset()
	res = postChat("gemini-oracle-flash", map[string]interface{}{
		"messages": []interface{}{
			map[string]interface{}{"role": "user", "content": "lookup ORCL"},
			map[string]interface{}{"role": "assistant", "content": "", "tool_calls": []interface{}{map[string]interface{}{"id": "oracle-seeded-call-001", "type": "function", "function": map[string]interface{}{"name": "oracle_lookup", "arguments": "{}"}}}},
			map[string]interface{}{"role": "tool", "tool_call_id": "oracle-seeded-call-001", "content": "sunny result"},
			map[string]interface{}{"role": "user", "content": "thanks"},
		},
	}, nil)
	gReq = stub.lastWhere(":generateContent")
	h.check("thought-signature-seeded-recall", res.Status == 200 && gReq != nil && strings.Contains(gReq.Body, "oracle-seeded-thought-signature-001") && strings.Contains(gReq.Body, "oracle_lookup"),
		fmt.Sprintf("status=%d stub_has_seeded_sig=%v", res.Status, gReq != nil && strings.Contains(gReq.Body, "oracle-seeded-thought-signature-001")))

	// 20. thoughtSignature: live Gemini round-trip (generate -> replay).
	stub.reset()
	res = postChat("gemini-oracle-flash", map[string]interface{}{
		"messages": []interface{}{map[string]interface{}{"role": "user", "content": "oracle-tool please lookup ORCL"}},
		"tools":    []interface{}{map[string]interface{}{"type": "function", "function": map[string]interface{}{"name": "oracle_lookup", "parameters": map[string]interface{}{"type": "object", "properties": map[string]interface{}{"symbol": map[string]interface{}{"type": "string"}}}}}},
	}, nil)
	toolID := ""
	{
		root2 := asMap(decodeJSON(res.Body))
		choices := asList(root2["choices"])
		if len(choices) > 0 {
			for _, tc := range asList(asMap(asMap(choices[0])["message"])["tool_calls"]) {
				toolID = asStr(asMap(tc)["id"])
			}
		}
	}
	h.check("thought-signature-generate", res.Status == 200 && toolID != "", fmt.Sprintf("status=%d tool_call_id=%q", res.Status, toolID))
	if toolID != "" {
		stub.reset()
		res = postChat("gemini-oracle-flash", map[string]interface{}{
			"messages": []interface{}{
				map[string]interface{}{"role": "user", "content": "lookup ORCL"},
				map[string]interface{}{"role": "assistant", "content": "", "tool_calls": []interface{}{map[string]interface{}{"id": toolID, "type": "function", "function": map[string]interface{}{"name": "oracle_lookup", "arguments": "{\"symbol\":\"ORCL\"}"}}}},
				map[string]interface{}{"role": "tool", "tool_call_id": toolID, "content": "sunny result"},
				map[string]interface{}{"role": "user", "content": "thanks"},
			},
		}, nil)
		gReq = stub.lastWhere(":generateContent")
		sig, dbErr := querySignature(*dbPath, toolID)
		h.check("thought-signature-replay", res.Status == 200 && gReq != nil && strings.Contains(gReq.Body, "oracle-thought-sig-001") && sig == "oracle-thought-sig-001",
			fmt.Sprintf("status=%d stub_has_sig=%v db_err=%v db_sig=%q", res.Status, gReq != nil && strings.Contains(gReq.Body, "oracle-thought-sig-001"), dbErr, sig))
	} else {
		h.check("thought-signature-replay", false, "skipped: no tool_call_id from generate step")
	}

	// 21. thoughtSignature inbound via Gemini generateContent.
	stub.reset()
	resB, _ = json.Marshal(map[string]interface{}{
		"contents": []interface{}{
			map[string]interface{}{"role": "model", "parts": []interface{}{map[string]interface{}{"thoughtSignature": "oracle-inbound-sig-777", "functionCall": map[string]interface{}{"id": "oracle-inbound-call-777", "name": "oracle_lookup", "args": map[string]interface{}{"symbol": "ORCL"}}}}},
			map[string]interface{}{"role": "user", "parts": []interface{}{map[string]interface{}{"functionResponse": map[string]interface{}{"id": "oracle-inbound-call-777", "name": "oracle_lookup", "response": map[string]interface{}{"result": "sunny"}}}}},
		},
	})
	res = doReq(client, http.MethodPost, gw+"/v1beta/models/gemini-oracle-flash:generateContent", resB, nil, "")
	gReq = stub.lastWhere(":generateContent")
	h.check("thought-signature-gemini-inbound", res.Status == 200 && gReq != nil && strings.Contains(gReq.Body, "oracle-inbound-sig-777"),
		fmt.Sprintf("status=%d stub_has_inbound_sig=%v", res.Status, gReq != nil && strings.Contains(gReq.Body, "oracle-inbound-sig-777")))

	// 22. Chat streaming smoke.
	{
		b, _ := json.Marshal(map[string]interface{}{"model": "oracle-chat-model", "stream": true, "messages": []interface{}{map[string]interface{}{"role": "user", "content": "stream please"}}})
		res = doReq(client, http.MethodPost, gw+"/v1/chat/completions", b, nil, "")
		h.check("chat-stream-smoke", res.Status == 200 && strings.Contains(string(res.Body), stubChatText),
			fmt.Sprintf("status=%d body_contains_text=%v bytes=%d", res.Status, strings.Contains(string(res.Body), stubChatText), len(res.Body)))
	}

	// 23. Stats counts.
	res = doReq(client, http.MethodGet, gw+"/api/stats", nil, nil, "")
	stats := asMap(decodeJSON(res.Body))
	h.check("stats-provider-count", res.Status == 200 && asInt(stats["upstream_count"]) == 17,
		fmt.Sprintf("status=%d upstream_count=%v available_models=%v", res.Status, stats["upstream_count"], stats["available_models"]))
	h.check("stats-available-models", asInt(stats["available_models"]) == 3652,
		fmt.Sprintf("available_models=%v want 3652", stats["available_models"]))

	// 24. Routes admin list.
	res = doReq(client, http.MethodGet, gw+"/api/routes", nil, nil, "")
	routesRoot := asMap(decodeJSON(res.Body))
	routeList := asList(routesRoot["routes"])
	ra, rb := false, false
	for _, rItem := range routeList {
		id := asStr(asMap(rItem)["id"])
		if id == "oracle-nest-top" {
			ra = true
		}
		if id == "oracle-failover" {
			rb = true
		}
	}
	h.check("routes-admin-list", res.Status == 200 && ra && rb && len(routeList) >= 26,
		fmt.Sprintf("status=%d routes=%d nest-top=%v failover=%v", res.Status, len(routeList), ra, rb))

	// 25. Encrypted backup export/preview + golden fixture.
	expBody, _ := json.Marshal(map[string]interface{}{"passphrase": *passphrase, "include_secrets": true})
	res = doReq(client, http.MethodPost, gw+"/api/backup/export", expBody, nil, "")
	exp := asMap(decodeJSON(res.Body))
	freshContent := asStr(exp["content"])
	h.check("backup-export", res.Status == 200 && freshContent != "" && exp["encrypted"] == true && asInt(exp["provider_count"]) == 17,
		fmt.Sprintf("status=%d encrypted=%v provider_count=%v", res.Status, exp["encrypted"], exp["provider_count"]))
	if *fixtureDir != "" && freshContent != "" {
		_ = os.MkdirAll(*fixtureDir, 0o755)
		_ = os.WriteFile(filepath.Join(*fixtureDir, "golden-backup.lapwing-backup"), []byte(freshContent), 0o644)
	}
	if *updateGolden && *goldenFixture != "" && freshContent != "" {
		_ = os.MkdirAll(filepath.Dir(*goldenFixture), 0o755)
		if err := os.WriteFile(*goldenFixture, []byte(freshContent), 0o644); err != nil {
			h.fatal("backup-golden-write", err.Error())
		}
	}
	preview := func(content, pass string) httpResult {
		b, _ := json.Marshal(map[string]interface{}{"content": content, "passphrase": pass})
		return doReq(client, http.MethodPost, gw+"/api/backup/preview", b, nil, "")
	}
	res = preview(freshContent, *passphrase)
	prev := asMap(decodeJSON(res.Body))
	h.check("backup-preview-fresh", res.Status == 200 && prev["valid"] == true && asInt(prev["provider_count"]) == 17,
		fmt.Sprintf("status=%d provider_count=%v", res.Status, prev["provider_count"]))
	res = preview(freshContent, "wrong-passphrase-oracle")
	h.check("backup-wrong-passphrase-400", res.Status == 400, fmt.Sprintf("status=%d body=%s", res.Status, snippet(res.Body, 160)))
	if *goldenFixture != "" {
		if b, err := os.ReadFile(*goldenFixture); err == nil {
			res = preview(string(b), *passphrase)
			prev = asMap(decodeJSON(res.Body))
			h.check("backup-golden-fixture", res.Status == 200 && prev["valid"] == true && asInt(prev["provider_count"]) == 17,
				fmt.Sprintf("status=%d provider_count=%v (committed Go-generated fixture)", res.Status, prev["provider_count"]))
		} else {
			h.check("backup-golden-fixture", false, "golden fixture missing: "+err.Error())
		}
	}

	h.summaryAndExit()
}
