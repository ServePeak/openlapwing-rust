package metrics

import (
	"encoding/json"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/openlapwing/openlapwing/internal/config"
)

// The dashboard chart is served by /api/chart. GetDashboardData must not
// recompute it: that duplicated several SQL aggregations on every UI poll.
func TestDashboardDataOmitsRedundantChart(t *testing.T) {
	mgr, err := InitMetrics(filepath.Join(t.TempDir(), "dashboard.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer mgr.Close()

	mgr.RecordWithDetails("Codex", "model-a", "prov-a", "model-a", 10, 5, 0, 0, 100*time.Millisecond, nil)
	time.Sleep(300 * time.Millisecond)

	dash := mgr.GetDashboardData(&config.Config{})
	if dash.TotalRequests == 0 {
		t.Fatal("expected recorded request to appear in dashboard data")
	}
	if dash.Chart != nil {
		t.Fatalf("expected chart to be omitted from dashboard data, got %+v", dash.Chart)
	}
	raw, err := json.Marshal(dash)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(raw), `"chart"`) {
		t.Fatalf("dashboard JSON must not carry a chart field: %s", raw)
	}
}
