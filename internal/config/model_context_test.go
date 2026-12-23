package config

import (
	"encoding/json"
	"testing"
)

func TestParseModelContext(t *testing.T) {
	tests := []struct {
		name  string
		entry string
		want  int
		ok    bool
	}{
		{"openrouter context_length", `{"id":"m","context_length":200000}`, 200000, true},
		{"context_window", `{"id":"m","context_window":128000}`, 128000, true},
		{"max_context_length", `{"id":"m","max_context_length":1000000}`, 1000000, true},
		{"max_input_tokens", `{"id":"m","max_input_tokens":8192}`, 8192, true},
		{"input_token_limit", `{"id":"m","input_token_limit":32000}`, 32000, true},
		{"max_model_len", `{"id":"m","max_model_len":65536}`, 65536, true},
		{"numeric string", `{"id":"m","context_length":"128000"}`, 128000, true},
		{"nested top_provider", `{"id":"m","top_provider":{"context_length":64000}}`, 64000, true},
		{"nested limits context", `{"id":"m","limits":{"context":16000}}`, 16000, true},
		{"nested limits max_input", `{"id":"m","limits":{"max_input_tokens":"200000"}}`, 200000, true},
		{"google camelCase inputTokenLimit", `{"id":"m","inputTokenLimit":1048576}`, 1048576, true},
		{"camelCase contextLength", `{"id":"m","contextLength":128000}`, 128000, true},
		{"camelCase maxInputTokens", `{"id":"m","maxInputTokens":65536}`, 65536, true},
		{"max_tokens window-like", `{"id":"m","max_tokens":128000}`, 128000, true},
		{"max_tokens with output cap", `{"id":"m","max_tokens":128000,"max_output_tokens":4096}`, 0, false},
		{"max_tokens small output cap", `{"id":"m","max_tokens":512}`, 0, false},
		{"explicit field wins over max_tokens", `{"id":"m","max_tokens":4096,"context_length":200000}`, 200000, true},
		{"zero ignored", `{"id":"m","context_length":0}`, 0, false},
		{"negative ignored", `{"id":"m","context_length":-128}`, 0, false},
		{"invalid string ignored", `{"id":"m","context_length":"lots"}`, 0, false},
		{"null ignored", `{"id":"m","context_length":null}`, 0, false},
		{"implausible ignored", `{"id":"m","context_length":1e12}`, 0, false},
		{"missing", `{"id":"m","object":"model"}`, 0, false},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got, ok := ParseModelContext(json.RawMessage(tt.entry))
			if ok != tt.ok || got != tt.want {
				t.Fatalf("ParseModelContext(%s) = (%d,%v), want (%d,%v)", tt.entry, got, ok, tt.want, tt.ok)
			}
		})
	}
}

func TestExtractModelContextContainers(t *testing.T) {
	body := []byte(`{"data":[
		{"id":"openrouter-style","context_length":200000},
		{"id":"string-ctx","context_window":"32768"},
		{"id":"nested","top_provider":{"context_length":64000}}
	],"models":[
		{"name":"models/gemini-x","inputTokenLimit":1048576}
	]}`)
	got := ExtractModelContext(body)
	if len(got) != 4 {
		t.Fatalf("expected 4 context entries, got %v", got)
	}
	if got["openrouter-style"] != 200000 || got["string-ctx"] != 32768 || got["nested"] != 64000 || got["gemini-x"] != 1048576 {
		t.Fatalf("unexpected context map: %v", got)
	}

	// Google "models/" prefix is stripped; camelCase fields that are not
	// context-like keys are still ignored.
	got = ExtractModelContext([]byte(`{"models":[{"name":"models/gemini-y","context_length":1048576,"displayName":"Gemini Y"}]}`))
	if got["gemini-y"] != 1048576 {
		t.Fatalf("expected Google models/ prefix stripped, got %v", got)
	}
	if _, ok := got["models/gemini-y"]; ok {
		t.Fatal("Google models/ prefix must be stripped")
	}

	// Bare array shape.
	got = ExtractModelContext([]byte(`[{"id":"solo","max_input_tokens":4096}]`))
	if len(got) != 1 || got["solo"] != 4096 {
		t.Fatalf("expected bare-array context, got %v", got)
	}

	// Malformed payloads yield nil, never an error.
	if got := ExtractModelContext([]byte(`not json`)); got != nil {
		t.Fatalf("expected nil for malformed payload, got %v", got)
	}
	if got := ExtractModelContext([]byte(`{"data":[{"id":"m"}]}`)); got != nil {
		t.Fatalf("expected nil when no context is present, got %v", got)
	}
}

func TestMergeModelContext(t *testing.T) {
	dst := map[string]int{"a": 1000, "b": 2000}
	got := MergeModelContext(dst, map[string]int{"b": 3000, "c": 4000, "zero": 0, "neg": -1})
	if got["a"] != 1000 || got["b"] != 3000 || got["c"] != 4000 {
		t.Fatalf("unexpected merge result: %v", got)
	}
	if _, ok := got["zero"]; ok {
		t.Fatal("zero context must be skipped")
	}
	if _, ok := got["neg"]; ok {
		t.Fatal("negative context must be skipped")
	}
	if MergeModelContext(nil, nil) != nil {
		t.Fatal("empty merge must return nil dst")
	}
}
