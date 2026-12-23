package config

import (
	"encoding/json"
	"math"
)

// maxPlausibleContextTokens rejects junk values that are clearly not context
// window sizes (e.g. timestamps or IDs sharing a field name).
const maxPlausibleContextTokens = 100_000_000

// minContextLikeMaxTokens is the smallest "max_tokens" value treated as a
// context window. Smaller values are almost always output caps.
const minContextLikeMaxTokens = 1024

// positiveTokenCount parses a JSON number or numeric string into a positive
// token count, rejecting zero, negative, non-finite and implausible values.
func positiveTokenCount(raw json.RawMessage) (int, bool) {
	v, ok := numericFromRaw(raw)
	if !ok || v <= 0 || math.IsNaN(v) || math.IsInf(v, 0) || v > maxPlausibleContextTokens {
		return 0, false
	}
	return int(math.Round(v)), true
}

// pickTokenCount returns the first present field that holds a valid token
// count.
func pickTokenCount(obj map[string]json.RawMessage, names ...string) (int, bool) {
	for _, n := range names {
		if raw, ok := obj[n]; ok {
			if v, ok := positiveTokenCount(raw); ok {
				return v, true
			}
		}
	}
	return 0, false
}

// ParseModelContext best-effort extracts a context window size (in tokens)
// from one provider model-list entry. It understands, in priority order:
//   - context_length / context_window / max_context_length
//   - max_input_tokens / input_token_limit / max_model_len
//   - the camelCase spellings used by Google (inputTokenLimit, contextLength,
//     contextWindow, maxContextLength, maxInputTokens, maxModelLen)
//   - nested top_provider.context_length and limits.context (plus the same
//     context-like keys inside those objects)
//   - max_tokens, only when no explicit output cap is present and the value is
//     large enough to plausibly be a window rather than an output limit
//
// Numbers and numeric strings are accepted. Never errors: ok=false means
// "unknown".
func ParseModelContext(raw json.RawMessage) (int, bool) {
	var obj map[string]json.RawMessage
	if err := json.Unmarshal(raw, &obj); err != nil || len(obj) == 0 {
		return 0, false
	}
	if v, ok := pickTokenCount(obj,
		"context_length", "context_window", "max_context_length",
		"max_input_tokens", "input_token_limit", "max_model_len",
		"contextLength", "contextWindow", "maxContextLength",
		"maxInputTokens", "inputTokenLimit", "maxModelLen",
	); ok {
		return v, true
	}
	for _, key := range []string{"top_provider", "limits"} {
		nraw, ok := obj[key]
		if !ok {
			continue
		}
		var nested map[string]json.RawMessage
		if err := json.Unmarshal(nraw, &nested); err != nil {
			continue
		}
		if v, ok := pickTokenCount(nested,
			"context_length", "context_window", "max_context_length",
			"max_input_tokens", "input_token_limit", "max_model_len", "context",
			"contextLength", "contextWindow", "maxContextLength",
			"maxInputTokens", "inputTokenLimit", "maxModelLen",
		); ok {
			return v, true
		}
	}
	// max_tokens usually caps the output, so only trust it when no explicit
	// output limit exists and it looks like a full window.
	if _, hasOut := obj["max_output_tokens"]; !hasOut {
		if _, hasOut := obj["max_completion_tokens"]; !hasOut {
			if v, ok := positiveTokenCount(obj["max_tokens"]); ok && v >= minContextLikeMaxTokens {
				return v, true
			}
		}
	}
	return 0, false
}

// ExtractModelContext parses a whole provider model-list payload and returns
// context window sizes by model ID. It accepts the same container shapes and
// ID fields as ExtractModelPricing (including Google's "models/" name prefix).
// Malformed payloads yield nil (never an error).
func ExtractModelContext(body []byte) map[string]int {
	out := make(map[string]int)
	for _, e := range modelListEntries(body) {
		id := modelEntryID(e)
		if id == "" {
			continue
		}
		if ctx, ok := ParseModelContext(e); ok {
			out[id] = ctx
		}
	}
	if len(out) == 0 {
		return nil
	}
	return out
}

// MergeModelContext merges src into dst in place (src wins per model),
// skipping non-positive entries.
func MergeModelContext(dst map[string]int, src map[string]int) map[string]int {
	if len(src) == 0 {
		return dst
	}
	if dst == nil {
		dst = make(map[string]int, len(src))
	}
	for k, v := range src {
		if v <= 0 {
			continue
		}
		dst[k] = v
	}
	return dst
}
