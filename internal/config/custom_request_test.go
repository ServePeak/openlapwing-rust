package config

import (
	"encoding/json"
	"strings"
	"testing"
)

func TestParseCustomHeadersText(t *testing.T) {
	text := "# comment\nX-Test: hello\nAuthorization: Bearer secret-value\nHost: evil.example\nnot a header\nX-Bad: a\rb"
	got, errs := ParseCustomHeadersText(text)
	if len(errs) != 3 {
		t.Fatalf("expected 3 errors, got %v", errs)
	}
	if got["X-Test"] != "hello" || got["Authorization"] != "Bearer secret-value" {
		t.Fatalf("unexpected parsed headers: %+v", got)
	}
	if _, ok := got["Host"]; ok {
		t.Fatal("forbidden Host header must not be kept")
	}
	joined := strings.Join(errs, "\n")
	if strings.Contains(joined, "secret-value") {
		t.Fatalf("errors leaked a header value: %s", joined)
	}
	if !strings.Contains(joined, "Host") {
		t.Fatalf("expected forbidden-header error to name Host, got %s", joined)
	}

	if got, errs := ParseCustomHeadersText("\n# only comments\n"); got != nil || len(errs) != 0 {
		t.Fatalf("empty input should yield nil/0, got %v %v", got, errs)
	}
}

func TestValidateCustomHeader(t *testing.T) {
	for _, tc := range []struct {
		name, value string
		ok          bool
	}{
		{"X-Good", "value", true},
		{"X-Empty", "", true},
		{"Host", "evil", false},
		{"Content-Length", "1", false},
		{"Transfer-Encoding", "chunked", false},
		{"Connection", "close", false},
		{"Bad Name", "x", false},
		{"X-Inject", "a\r\nX-Evil: 1", false},
	} {
		err := ValidateCustomHeader(tc.name, tc.value)
		if tc.ok && err != nil {
			t.Fatalf("%s: unexpected error %v", tc.name, err)
		}
		if !tc.ok && err == nil {
			t.Fatalf("%s: expected error", tc.name)
		}
		if err != nil && strings.Contains(err.Error(), tc.value) && tc.value != "" {
			t.Fatalf("%s: error leaked the header value: %v", tc.name, err)
		}
	}
}

func TestParseCustomBodyText(t *testing.T) {
	got, errs := ParseCustomBodyText("temperature: 0.2\ntop_p: 0.9\nextra: {\"a\":1}\nbad: nope\nno-colon")
	if len(errs) != 2 {
		t.Fatalf("expected 2 errors, got %v", errs)
	}
	var temp float64
	if err := json.Unmarshal(got["temperature"], &temp); err != nil || temp != 0.2 {
		t.Fatalf("temperature = %s (err %v)", got["temperature"], err)
	}
	var extra map[string]int
	if err := json.Unmarshal(got["extra"], &extra); err != nil || extra["a"] != 1 {
		t.Fatalf("extra = %s (err %v)", got["extra"], err)
	}

	// Whole-object form merges every key.
	got, errs = ParseCustomBodyText(`{"temperature":0.3,"nested":{"x":1}}`)
	if len(errs) != 0 || len(got) != 2 {
		t.Fatalf("object form: got %v errs %v", got, errs)
	}
	if string(got["nested"]) != `{"x":1}` {
		t.Fatalf("nested raw JSON not preserved: %s", got["nested"])
	}

	if _, errs := ParseCustomBodyText(`{"temperature":`); len(errs) != 1 {
		t.Fatalf("expected invalid-object error, got %v", errs)
	}
	if got, errs := ParseCustomBodyText("   "); got != nil || len(errs) != 0 {
		t.Fatalf("empty input should yield nil/0, got %v %v", got, errs)
	}
}

func TestValidateCustomBody(t *testing.T) {
	if err := ValidateCustomBody(map[string]json.RawMessage{"ok": json.RawMessage(`{"a":1}`)}); err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if err := ValidateCustomBody(map[string]json.RawMessage{"bad": json.RawMessage(`nope`)}); err == nil {
		t.Fatal("expected invalid JSON error")
	}
	if err := ValidateCustomBody(map[string]json.RawMessage{" ": json.RawMessage(`1`)}); err == nil {
		t.Fatal("expected empty key error")
	}
}
