package metrics

import (
	"context"
	"encoding/json"
	"errors"
	"math"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/openlapwing/openlapwing/internal/adapter"
	"github.com/openlapwing/openlapwing/internal/config"
	"github.com/openlapwing/openlapwing/internal/model"
)

func TestQueryLogsFilteringAndPagination(t *testing.T) {
	tmpDir, err := os.MkdirTemp("", "metrics_logs_*")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(tmpDir)

	dbPath := filepath.Join(tmpDir, "test_logs.db")
	mgr, err := InitMetrics(dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer mgr.Close()

	mgr.RecordWithDetails("Codex", "gemini-4-argon", "gcp", "gemini-4-argon", 100, 50, 20, 10, 500*time.Millisecond, nil)
	mgr.RecordWithDetails("Claude Code", "claude-3-sonnet", "openrouter", "claude-3-sonnet", 200, 80, 0, 0, 800*time.Millisecond, nil)
	mgr.RecordWithDetails("OpenCode", "gpt-4o", "nvidia", "nemotron-3.5", 300, 120, 50, 30, 1200*time.Millisecond, os.ErrNotExist)

	time.Sleep(300 * time.Millisecond)

	res := mgr.QueryLogs(1, 10, "", "", "", "all", "")
	if res.Total < 3 {
		t.Fatalf("expected total >= 3, got %d", res.Total)
	}

	codexLogs := mgr.QueryLogs(1, 10, "gcp", "", "", "all", "")
	if len(codexLogs.Items) != 1 || codexLogs.Items[0].Client != "Codex" {
		t.Fatalf("expected 1 codex log, got %d", len(codexLogs.Items))
	}
	if codexLogs.Items[0].RequestedModel != "gemini-4-argon" {
		t.Fatalf("expected requested_model gemini-4-argon, got %s", codexLogs.Items[0].RequestedModel)
	}

	failedLogs := mgr.QueryLogs(1, 10, "", "", "failed", "all", "")
	if len(failedLogs.Items) != 1 || failedLogs.Items[0].Success {
		t.Fatalf("expected 1 failed log, got %d", len(failedLogs.Items))
	}

	kwLogs := mgr.QueryLogs(1, 10, "", "", "", "all", "nemotron")
	if len(kwLogs.Items) != 1 || kwLogs.Items[0].Model != "nemotron-3.5" {
		t.Fatalf("expected 1 keyword match, got %d", len(kwLogs.Items))
	}

	targetID := strconv.FormatInt(codexLogs.Items[0].ID, 10)
	idLogs := mgr.QueryLogs(1, 10, "", "", "", "all", targetID)
	if len(idLogs.Items) != 1 || idLogs.Items[0].ID != codexLogs.Items[0].ID {
		t.Fatalf("expected 1 match searching by ID %s, got %+v", targetID, idLogs.Items)
	}

	dash := mgr.GetDashboardData(&config.Config{})
	if dash.ReasoningTokens != 40 {
		t.Fatalf("expected ReasoningTokens=40 (10+30), got %d", dash.ReasoningTokens)
	}
}

func Test24hAnd3dChartBucketingAndLatencyErrorExclusion(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "chart_test.db")
	mgr, err := InitMetrics(dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer mgr.Close()

	now := time.Now()
	curHour := time.Date(now.Year(), now.Month(), now.Day(), now.Hour(), 15, 0, 0, now.Location())
	yesterdaySameHour := curHour.Add(-24 * time.Hour)
	twoHoursAgo := curHour.Add(-2 * time.Hour)
	earliest3d := curHour.Add(-71 * time.Hour)

	insertRow := func(ts time.Time, prov string, tokens int) {
		_, err := mgr.DB().Exec(`
			INSERT INTO requests (timestamp, date, hour, client, requested_model, provider, model, prompt_tokens, completion_tokens, cached_tokens, cache_hit, reasoning_tokens, total_tokens, duration_ms, success, error_msg)
			VALUES (?, ?, ?, 'Codex', 'm1', ?, 'm1', ?, 0, 0, 0, 0, ?, 100, 1, '')
		`, ts.UTC().Format("2006-01-02 15:04:05"), ts.Format("2006-01-02"), ts.Format("15:00"), prov, tokens, tokens)
		if err != nil {
			t.Fatal(err)
		}
	}

	insertRow(yesterdaySameHour, "p1", 999) // Must not merge into today's current hour bucket.
	insertRow(curHour, "p1", 111)
	insertRow(twoHoursAgo, "p1", 222)
	insertRow(earliest3d, "p1", 333)

	chart24 := mgr.GetChartData("24h", "all", "all", nil, false)
	if len(chart24.Points) != 24 {
		t.Fatalf("expected 24 points in 24h chart, got %d", len(chart24.Points))
	}
	lastPt := chart24.Points[23]
	if lastPt.Label != curHour.Format("15:00") || lastPt.TotalCalls != 1 || lastPt.TotalTokens != 111 {
		t.Fatalf("expected current hour bucket (%s) to have 1 call / 111 tokens without yesterday merge, got %+v", curHour.Format("15:00"), lastPt)
	}

	chart3d := mgr.GetChartData("3d", "all", "all", nil, false)
	if len(chart3d.Points) != 72 {
		t.Fatalf("expected 72 points in 3d chart, got %d", len(chart3d.Points))
	}
	if chart3d.Points[0].Label != earliest3d.Format("01-02 15:00") || chart3d.Points[0].TotalCalls != 1 || chart3d.Points[0].TotalTokens != 333 {
		t.Fatalf("expected 3d first bucket (%s) to align chronologically with 1 call, got %+v", earliest3d.Format("01-02 15:00"), chart3d.Points[0])
	}

	insertRow(curHour, "local-session", 400)
	if _, err := mgr.DB().Exec("UPDATE requests SET source='session_log' WHERE provider='local-session'"); err != nil {
		t.Fatal(err)
	}
	insertRow(curHour, "failed-route", 0)
	if _, err := mgr.DB().Exec("UPDATE requests SET success=0, duration_ms=0 WHERE provider='failed-route'"); err != nil {
		t.Fatal(err)
	}
	gateway := mgr.GetChartData("24h", "all", "all", nil, true).Points[23]
	if gateway.TotalCalls != 2 || gateway.FailedCalls != 1 || gateway.TotalTokens != 111 || gateway.PromptTokens != 111 || gateway.TimedCalls != 1 || gateway.DurationSumMs != 100 {
		t.Fatalf("unexpected gateway-only totals: %+v", gateway)
	}

	dashboard := mgr.GetDashboardData(nil)
	if dashboard.GatewayRequests != 5 || dashboard.TotalRequests != 5 {
		t.Fatalf("gateway total = %d, usage total = %d (session_log rows must be excluded)", dashboard.GatewayRequests, dashboard.TotalRequests)
	}

	// Failed requests must not overwrite LastLatency so fast-failing nodes are not ranked first.
	mgr.RecordWithDetails("Codex", "m1", "healthy-slow", "m1", 10, 10, 0, 0, 300*time.Millisecond, nil)
	mgr.RecordWithDetails("Codex", "m1", "broken-fast", "m1", 0, 0, 0, 0, 5*time.Millisecond, errors.New("connection refused"))
	if lat := mgr.GetProviderLatencyMs("broken-fast"); lat != 0 {
		t.Fatalf("expected failed provider latency=0, got %d", lat)
	}
	mgr.RecordWithDetails("Codex", "m1", "healthy-slow", "m1", 0, 0, 0, 0, 2*time.Millisecond, errors.New("transient"))
	mgr.mu.RLock()
	lastLat := mgr.healthMap["healthy-slow"].LastLatency
	mgr.mu.RUnlock()
	if lastLat != 300 {
		t.Fatalf("expected failed request not to overwrite LastLatency=300, got %d", lastLat)
	}
}

type slowHealthAdapter struct {
	delay time.Duration
}

func (a *slowHealthAdapter) Execute(ctx context.Context, _ *http.Client, prov config.ProviderConfig, _ string, _ model.CodexRequest) (*model.ModelResult, error) {
	select {
	case <-time.After(a.delay):
		return &model.ModelResult{Text: "ok", ProviderUsed: prov.Name}, nil
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

func (a *slowHealthAdapter) ExecuteStream(ctx context.Context, _ *http.Client, _ config.ProviderConfig, _ string, _ model.CodexRequest, _ func(model.StreamChunk) error) (*model.ModelResult, error) {
	return nil, nil
}

func TestWarmupRetainsLastProviderResult(t *testing.T) {
	mgr, err := InitMetrics(filepath.Join(t.TempDir(), "health.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer mgr.Close()
	// Equal timestamps are common with second-resolution storage. ID breaks the tie.
	_, err = mgr.DB().Exec(`INSERT INTO requests (timestamp, date, hour, model, provider, duration_ms, success, error_msg)
		VALUES ('2026-01-01 12:00:00', '2026-01-01', '12:00', 'm', 'route', 100, 1, ''),
		       ('2026-01-01 12:00:00', '2026-01-01', '12:00', 'm', 'route', 400, 1, ''),
		       ('2026-01-01 12:00:00', '2026-01-01', '12:00', 'm', 'route', 10, 0, 'timeout')`)
	if err != nil {
		t.Fatal(err)
	}
	mgr.warmupHealthMap()
	h := mgr.healthMap["route"]
	if h == nil || h.Status != "degraded" || h.LastError != "timeout" || h.LastLatency != 400 || h.AvgLatencyMs != 250 {
		t.Fatalf("unexpected restored health: %+v", h)
	}
}

func TestTriggerHealthCheckConcurrentAndBatchCommitRetention(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "health_concurrent.db")
	mgr, err := InitMetrics(dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer mgr.Close()

	cfg := &config.Config{
		ActiveProviders: []string{"p1", "p2", "p3"},
		Providers: []config.ProviderConfig{
			{Name: "p1", Type: "slow_mock", Models: []string{"m1"}},
			{Name: "p2", Type: "slow_mock", Models: []string{"m1"}},
			{Name: "p3", Type: "slow_mock", Models: []string{"m1"}},
		},
	}
	adapters := map[string]adapter.UpstreamAdapter{
		"slow_mock": &slowHealthAdapter{delay: 120 * time.Millisecond},
	}

	start := time.Now()
	res := mgr.TriggerHealthCheck(context.Background(), cfg, nil, adapters)
	elapsed := time.Since(start)
	if elapsed >= 300*time.Millisecond {
		t.Fatalf("expected concurrent health check (<300ms for 3x120ms), took %v", elapsed)
	}
	for _, p := range []string{"p1", "p2", "p3"} {
		if !strings.HasPrefix(res[p], "HEALTHY") {
			t.Fatalf("expected HEALTHY for %s, got %q", p, res[p])
		}
	}

	_, _ = json.Marshal(res)
	if _, err := mgr.DB().Exec("PRAGMA locking_mode = EXCLUSIVE"); err == nil {
		mgr.RecordWithDetails("Codex", "m1", "p1", "m1", 10, 5, 0, 0, 10*time.Millisecond, nil)
		time.Sleep(280 * time.Millisecond)
		q := mgr.QueryLogs(1, 10, "p1", "", "", "all", "")
		if q.Total < 1 {
			t.Fatalf("expected flushed metric in DB, got total=%d", q.Total)
		}
	}
}

func TestClearLogsSynchronizesPendingBatchAndConcurrentDashboardData(t *testing.T) {
	tmpDir := t.TempDir()
	dbPath := filepath.Join(tmpDir, "test_clear_race.db")
	mgr, err := InitMetrics(dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer mgr.Close()

	// Queue writes before the 200ms flush interval, then clear immediately.
	for i := 0; i < 15; i++ {
		mgr.RecordWithDetails("Codex", "gpt-5", "openai", "gpt-5", 10, 20, 5, 0, 120*time.Millisecond, nil)
	}
	if err := mgr.ClearLogs(); err != nil {
		t.Fatalf("ClearLogs failed: %v", err)
	}

	// Wait past one flush cycle to verify no buffered rows resurface.
	time.Sleep(320 * time.Millisecond)
	afterClear := mgr.QueryLogs(1, 50, "", "", "", "all", "")
	if afterClear.Total != 0 || len(afterClear.Items) != 0 {
		t.Fatalf("expected 0 logs after ClearLogs + batch tick, got total=%d items=%d", afterClear.Total, len(afterClear.Items))
	}

	cfg := &config.Config{
		ActiveProviders: []string{"openai"},
		Providers: []config.ProviderConfig{
			{Name: "openai", Type: "openai_responses", Models: []string{"gpt-5"}},
		},
	}
	var wg sync.WaitGroup
	for g := 0; g < 6; g++ {
		wg.Add(2)
		go func() {
			defer wg.Done()
			for i := 0; i < 20; i++ {
				mgr.RecordWithDetails("Codex", "gpt-5", "openai", "gpt-5", 50, 50, 10, 0, 200*time.Millisecond, nil)
			}
		}()
		go func() {
			defer wg.Done()
			for i := 0; i < 20; i++ {
				dash := mgr.GetDashboardData(cfg)
				if len(dash.Providers) != 1 {
					t.Errorf("expected 1 provider in dashboard, got %d", len(dash.Providers))
				}
			}
		}()
	}
	wg.Wait()
}

func TestRecordWithOptionsTTFTStatusCodeAndAnalytics(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "analytics_test.db")
	mgr, err := InitMetrics(dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer mgr.Close()

	if code := extractHTTPStatusCode(nil); code != 200 {
		t.Fatalf("expected 200 for nil err, got %d", code)
	}
	if code := extractHTTPStatusCode(errors.New("[p1] HTTP 429: too many requests")); code != 429 {
		t.Fatalf("expected 429, got %d", code)
	}
	if code := extractHTTPStatusCode(errors.New("dial tcp: connection refused")); code != 502 {
		t.Fatalf("expected 502 fallback, got %d", code)
	}
	if tps := computeOutputTPS(100, 300, 150); tps != 0 {
		t.Fatalf("expected 0 TPS when generation window < 200ms, got %v", tps)
	}

	// 1. Streaming request with valid TTFT + output TPS
	mgr.RecordWithOptions(RecordOptions{
		Client:           "Codex",
		RequestedModel:   "gpt-5.3-codex",
		Provider:         "prov-a",
		Model:            "gpt-5.3-codex",
		PromptTokens:     1000,
		CompletionTokens: 100,
		CachedTokens:     600,
		ReasoningTokens:  20,
		Duration:         1200 * time.Millisecond,
		TTFTMs:           200,
		StatusCode:       200,
	})

	// 2. Non-streaming request via virtual route (ttft_ms = 0 -> output_tps = 0)
	mgr.RecordWithOptions(RecordOptions{
		Client:           "Claude Code",
		RequestedModel:   "auto",
		Provider:         "prov-b",
		Model:            "claude-sonnet-4",
		PromptTokens:     500,
		CompletionTokens: 50,
		CachedTokens:     0,
		Duration:         500 * time.Millisecond,
		TTFTMs:           0,
		StatusCode:       200,
	})

	// 3. Failed 429 request
	mgr.RecordWithOptions(RecordOptions{
		Client:         "Codex",
		RequestedModel: "gpt-5.3-codex",
		Provider:       "prov-a",
		Model:          "gpt-5.3-codex",
		Duration:       150 * time.Millisecond,
		Err:            errors.New("[prov-a] HTTP 429: rate limit exceeded"),
	})

	time.Sleep(320 * time.Millisecond)

	// Verify QueryLogsWithStatusCode
	logs429 := mgr.QueryLogsWithStatusCode(1, 20, "", "", "", "429", "today", "")
	if logs429.Total != 1 || len(logs429.Items) != 1 || logs429.Items[0].StatusCode != 429 || logs429.Items[0].Success {
		t.Fatalf("expected 1 429 log, got %+v", logs429)
	}

	logsCodexOK := mgr.QueryLogsWithStatusCode(1, 20, "prov-a", "", "", "2xx", "today", "")
	if logsCodexOK.Total != 1 || len(logsCodexOK.Items) != 1 {
		t.Fatalf("expected 1 successful prov-a log, got %+v", logsCodexOK)
	}
	item := logsCodexOK.Items[0]
	if item.UncachedInputTokens != 400 {
		t.Fatalf("expected uncached_input_tokens=400, got %d", item.UncachedInputTokens)
	}
	if math.Abs(item.OutputTPS-100.0) > 0.01 {
		t.Fatalf("expected output_tps=100.0, got %v", item.OutputTPS)
	}

	// Verify QueryLogsAnalytics for today
	an := mgr.QueryLogsAnalytics("", "", "", "", "today", "")
	if an.Summary.TotalRequests != 3 || an.Summary.SuccessRequests != 2 {
		t.Fatalf("unexpected summary counts: %+v", an.Summary)
	}
	if an.Summary.PromptTokens != 1500 || an.Summary.CachedTokens != 600 || an.Summary.UncachedInputTokens != 900 || an.Summary.CompletionTokens != 150 || an.Summary.ReasoningTokens != 20 {
		t.Fatalf("unexpected summary token breakdown: %+v", an.Summary)
	}
	if math.Abs(an.Summary.CacheHitRate-40.0) > 0.01 {
		t.Fatalf("expected token-level cache_hit_rate=40.0, got %v", an.Summary.CacheHitRate)
	}
	if math.Abs(an.Summary.AvgTPS-100.0) > 0.01 || an.Summary.AvgTTFTMs != 200 {
		t.Fatalf("expected avg_tps=100.0 avg_ttft_ms=200, got tps=%v ttft=%d", an.Summary.AvgTPS, an.Summary.AvgTTFTMs)
	}
	if len(an.Series) != time.Now().Hour()+1 {
		t.Fatalf("expected %d hourly series buckets for today, got %d", time.Now().Hour()+1, len(an.Series))
	}
	if len(an.Providers) != 2 || an.Providers[0].Provider != "prov-a" || an.Providers[0].Requests != 2 {
		t.Fatalf("unexpected providers rollup: %+v", an.Providers)
	}
	if len(an.Models) != 2 || an.Models[0].Model != "gpt-5.3-codex" {
		t.Fatalf("unexpected models rollup: %+v", an.Models)
	}
	if len(an.Filters.StatusCodes) != 2 {
		t.Fatalf("expected 2 distinct status codes [200, 429], got %v", an.Filters.StatusCodes)
	}
	hasAutoFilter := false
	hasClaudeFilter := false
	for _, fm := range an.Filters.Models {
		if fm == "auto" {
			hasAutoFilter = true
		}
		if fm == "claude-sonnet-4" {
			hasClaudeFilter = true
		}
	}
	if !hasAutoFilter || !hasClaudeFilter {
		t.Fatalf("expected Filters.Models to include both requested virtual route (auto) and resolved model (claude-sonnet-4), got %v", an.Filters.Models)
	}

	// Verify 24h and 7d series bucket counts
	an24 := mgr.QueryLogsAnalytics("", "", "", "", "24h", "")
	if len(an24.Series) != 24 {
		t.Fatalf("expected 24 series buckets for 24h, got %d", len(an24.Series))
	}
	an7d := mgr.QueryLogsAnalytics("", "", "", "", "7d", "")
	if len(an7d.Series) < 7 {
		t.Fatalf("expected at least 7 series buckets for 7d, got %d", len(an7d.Series))
	}
}

func TestPruneOldLogs(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "test_prune.db")
	mgr, err := InitMetrics(dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer mgr.Close()

	oldTS := time.Now().UTC().AddDate(0, 0, -100).Format("2006-01-02 15:04:05")
	newTS := time.Now().UTC().AddDate(0, 0, -5).Format("2006-01-02 15:04:05")
	_, err = mgr.DB().Exec(`
		INSERT INTO requests (timestamp, date, hour, client, requested_model, provider, model, prompt_tokens, completion_tokens, total_tokens, duration_ms, success, source)
		VALUES
		(?, '2026-01-01', '00:00', 'Pi', 'm1', 'gcp', 'm1', 10, 5, 15, 100, 1, 'gateway'),
		(?, '2026-11-16', '00:00', 'Pi', 'm1', 'gcp', 'm1', 20, 10, 30, 100, 1, 'gateway')
	`, oldTS, newTS)
	if err != nil {
		t.Fatal(err)
	}

	deleted, err := mgr.PruneOldLogs(90)
	if err != nil {
		t.Fatalf("PruneOldLogs(90) failed: %v", err)
	}
	if deleted != 1 {
		t.Fatalf("expected 1 old row pruned, got %d", deleted)
	}

	var remaining int
	if err := mgr.DB().QueryRow(`SELECT COUNT(*) FROM requests`).Scan(&remaining); err != nil {
		t.Fatal(err)
	}
	if remaining != 1 {
		t.Fatalf("expected 1 remaining row after prune, got %d", remaining)
	}
}

func TestDashboardSetupActivity(t *testing.T) {
	mgr, err := InitMetrics(filepath.Join(t.TempDir(), "setup.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer mgr.Close()
	check := func(playground, client bool) {
		t.Helper()
		got := mgr.GetDashboardData(&config.Config{}).SetupActivity
		if got == nil || got.PlaygroundSucceeded != playground || got.ClientSucceeded != client {
			t.Fatalf("expected playground=%t client=%t, got %+v", playground, client, got)
		}
	}
	insert := func(client, source string, success bool) {
		t.Helper()
		_, err := mgr.DB().Exec(`INSERT INTO requests
			(timestamp, date, hour, provider, model, client, source, success)
			VALUES (CURRENT_TIMESTAMP, CURRENT_DATE, '00:00', 'provider', 'model', ?, ?, ?)`, client, source, success)
		if err != nil {
			t.Fatal(err)
		}
	}
	check(false, false)
	insert("Codex", "session_log", true)
	check(false, false) // session_log rows are not usage and never complete setup
	insert("Codex", "gateway", false)
	insert("health_check", "gateway", true)
	check(false, false)
	insert("playground", "gateway", true)
	check(true, false)
	insert("Codex", "gateway", true)
	check(true, true)
}

func TestUsageExcludesSessionLogRowsAndFiltersByProvider(t *testing.T) {
	mgr, err := InitMetrics(filepath.Join(t.TempDir(), "usage_exclusion.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer mgr.Close()

	now := time.Now().UTC()
	insert := func(provider, modelName, source string, prompt, completion int) {
		t.Helper()
		_, err := mgr.DB().Exec(`
			INSERT INTO requests (timestamp, date, hour, client, requested_model, provider, model, prompt_tokens, completion_tokens, total_tokens, duration_ms, success, source, status_code)
			VALUES (?, ?, ?, 'Codex', ?, ?, ?, ?, ?, ?, 100, 1, ?, 200)
		`, now.Format("2006-01-02 15:04:05"), now.Format("2006-01-02"), now.Format("15:00"), modelName, provider, modelName, prompt, completion, prompt+completion, source)
		if err != nil {
			t.Fatal(err)
		}
	}
	insert("prov-a", "model-a", "gateway", 100, 50)
	insert("prov-b", "model-b", "gateway", 20, 10)
	insert("harness-only", "harness-model", "session_log", 900, 900)

	an := mgr.QueryLogsAnalytics("", "", "", "", "all", "")
	if an.Summary.TotalRequests != 2 || an.Summary.TotalTokens != 180 {
		t.Fatalf("expected only the 2 gateway rows in summary, got %+v", an.Summary)
	}
	if len(an.Providers) != 2 {
		t.Fatalf("expected 2 provider rollups (no harness-only), got %+v", an.Providers)
	}
	for _, p := range an.Providers {
		if p.Provider == "harness-only" {
			t.Fatalf("session_log provider leaked into provider rollups: %+v", an.Providers)
		}
	}
	for _, mdl := range an.Models {
		if mdl.Model == "harness-model" {
			t.Fatalf("session_log model leaked into model rollups: %+v", an.Models)
		}
	}
	for _, p := range an.Filters.Providers {
		if p == "harness-only" {
			t.Fatalf("session_log provider leaked into provider filter list: %+v", an.Filters.Providers)
		}
	}

	filtered := mgr.QueryLogsAnalytics("prov-a", "", "", "", "all", "")
	if filtered.Summary.TotalRequests != 1 || filtered.Summary.TotalTokens != 150 {
		t.Fatalf("expected provider filter to keep only prov-a, got %+v", filtered.Summary)
	}
	if len(filtered.Providers) != 1 || filtered.Providers[0].Provider != "prov-a" {
		t.Fatalf("expected provider filter rollup prov-a, got %+v", filtered.Providers)
	}

	logs := mgr.QueryLogs(1, 10, "", "", "", "all", "")
	if logs.Total != 2 {
		t.Fatalf("expected request list to hide session_log rows, got total=%d", logs.Total)
	}
	for _, item := range logs.Items {
		if item.Source == "session_log" {
			t.Fatalf("session_log row leaked into request list: %+v", item)
		}
	}
}
