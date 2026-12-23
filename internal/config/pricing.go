package config

import (
	"encoding/json"
	"math"
	"strconv"
	"strings"
)

// ModelPrice holds best-effort USD prices per 1M tokens for one model.
// Nil fields mean that side's price is unknown (distinct from a known 0).
type ModelPrice struct {
	InputPer1M  *float64 `json:"input_per_1m,omitempty" toml:"input_per_1m,omitempty"`
	OutputPer1M *float64 `json:"output_per_1m,omitempty" toml:"output_per_1m,omitempty"`
	Currency    string   `json:"currency,omitempty" toml:"currency,omitempty"`
}

// Clone returns a deep copy (pointer fields are copied).
func (mp ModelPrice) Clone() ModelPrice {
	out := mp
	if mp.InputPer1M != nil {
		v := *mp.InputPer1M
		out.InputPer1M = &v
	}
	if mp.OutputPer1M != nil {
		v := *mp.OutputPer1M
		out.OutputPer1M = &v
	}
	return out
}

// IsFreeKnown reports whether at least one price side is known and every
// known price is zero.
func (mp ModelPrice) IsFreeKnown() bool {
	known := mp.InputPer1M != nil || mp.OutputPer1M != nil
	if !known {
		return false
	}
	if mp.InputPer1M != nil && *mp.InputPer1M != 0 {
		return false
	}
	if mp.OutputPer1M != nil && *mp.OutputPer1M != 0 {
		return false
	}
	return true
}

func pricePtr(v float64) *float64 {
	clean := math.Round(v*1e9) / 1e9
	if clean < 0 || math.IsNaN(clean) || math.IsInf(clean, 0) {
		return nil
	}
	return &clean
}

// numericFromRaw extracts a float from a JSON number or a numeric string.
func numericFromRaw(raw json.RawMessage) (float64, bool) {
	if len(raw) == 0 {
		return 0, false
	}
	s := strings.TrimSpace(string(raw))
	if s == "" || s == "null" {
		return 0, false
	}
	if f, err := strconv.ParseFloat(s, 64); err == nil {
		return f, true
	}
	// Quoted numeric string, possibly with a leading "$".
	unq := strings.TrimSpace(strings.Trim(s, `"`))
	unq = strings.TrimPrefix(unq, "$")
	if f, err := strconv.ParseFloat(unq, 64); err == nil {
		return f, true
	}
	return 0, false
}

// maxPlausiblePer1M rejects obviously non-price numbers (token limits, IDs
// and similar metadata) that sometimes share a field name with prices.
const maxPlausiblePer1M = 100_000

// heuristicPricePtr interprets an ambiguously-scaled price: values below
// $0.01 are treated as per-token (typical per-token prices are ~1e-6..1e-4),
// larger values as already per-1M. Zero is known-free either way. Implausibly
// large values are treated as unknown rather than as a $100k+/1M price.
func heuristicPricePtr(v float64) *float64 {
	if v == 0 {
		return pricePtr(0)
	}
	if v < 0 {
		return nil
	}
	if v < 0.01 {
		return pricePtr(v * 1_000_000)
	}
	if v >= maxPlausiblePer1M {
		return nil
	}
	return pricePtr(v)
}

// barePricePtr is the stricter heuristic for unqualified "input"/"output"
// keys: values of $1000+/1M are far more likely to be token limits.
func barePricePtr(v float64) *float64 {
	p := heuristicPricePtr(v)
	if p == nil || *p >= 1000 {
		return nil
	}
	return p
}

func pickField(obj map[string]json.RawMessage, names ...string) (float64, bool) {
	for _, n := range names {
		if raw, ok := obj[n]; ok {
			if v, ok := numericFromRaw(raw); ok {
				return v, true
			}
		}
	}
	return 0, false
}

// ParseModelPrice best-effort extracts pricing from one provider model-list
// entry (raw JSON object). It understands, in priority order:
//
//   - OpenRouter-style {"pricing":{"prompt":"0.00000015","completion":"0.0000006"}}
//     (string per-token prices; also numeric or input/output keys inside pricing)
//   - ZenMux-style {"pricings":{"prompt":[{"value":4,"unit":"perMTokens"}]}}
//     (unit-tagged value lists; also plain objects with a value field)
//   - Architect-style {"pricing":[{"billable":"input.text","unit":"mtok","usd":1.2}]}
//     (array of billable entries)
//   - explicit per-1M fields: input_price_per_1m / output_price_per_1m (and
//     per1m / per_million variants, plus Infron's min_prompt_price /
//     min_completion_price)
//   - input_price/output_price, input_cost/output_cost,
//     prompt_price/completion_price, prompt_cost/completion_cost
//   - a nested {"cost":{"input":..,"output":..}} object
//   - scalar "price"/"cost" applied to both sides (when numeric)
//
// Unknown or malformed pricing never errors: ok=false means "unknown".
// Values < $0.01 for the ambiguous fields are assumed per-token; larger
// values are assumed already per-1M (explicit *_per_1m keys always win).
// Implausibly large numbers are ignored.
func ParseModelPrice(raw json.RawMessage) (ModelPrice, bool) {
	var obj map[string]json.RawMessage
	if err := json.Unmarshal(raw, &obj); err != nil || len(obj) == 0 {
		return ModelPrice{}, false
	}
	out := ModelPrice{Currency: "USD"}

	// 1) Nested pricing object (OpenRouter style) or array of billable
	// entries (Architect style). Values are usually per-token strings, but
	// some providers put per-1M numbers (or unit-tagged values) here, so use
	// the unit when present and the scale heuristic otherwise (explicit
	// *_per_1m keys win when present).
	//
	// Sail-style tiered per-1M pricing nests one object per service tier
	// under pricing_usd_per_million_tokens; pick the standard tier.
	if praw, ok := obj["pricing_usd_per_million_tokens"]; ok {
		if tiered, ok := parseTieredPerMillionPricing(praw); ok {
			return tiered, true
		}
	}
	for _, key := range []string{"pricing", "prices", "cost_info", "pricings"} {
		if praw, ok := obj[key]; ok {
			if nested, ok := parsePricingContainer(praw); ok {
				out.InputPer1M = nested.InputPer1M
				out.OutputPer1M = nested.OutputPer1M
				return out, true
			}
		}
	}

	// 2) Explicit per-1M fields.
	if v, ok := pickField(obj, "input_price_per_1m", "input_per_1m", "input_usd_per_1m", "input_price_per1m", "input_cost_per_1m", "prompt_price_per_1m", "min_prompt_price"); ok {
		out.InputPer1M = pricePtr(v)
	}
	if v, ok := pickField(obj, "output_price_per_1m", "output_per_1m", "output_usd_per_1m", "output_price_per1m", "output_cost_per_1m", "completion_price_per_1m", "min_completion_price"); ok {
		out.OutputPer1M = pricePtr(v)
	}
	if out.InputPer1M != nil || out.OutputPer1M != nil {
		return out, true
	}

	// 3) input_price / output_price style fields (ambiguous scale heuristic).
	if v, ok := pickField(obj, "input_price", "input_cost", "prompt_price", "prompt_cost", "input_token_price"); ok {
		out.InputPer1M = heuristicPricePtr(v)
	}
	if v, ok := pickField(obj, "output_price", "output_cost", "completion_price", "completion_cost", "output_token_price"); ok {
		out.OutputPer1M = heuristicPricePtr(v)
	}
	// Bare "input"/"output" are accepted last with a stricter cap because the
	// same keys often carry token limits (e.g. 128000, 8192).
	if out.InputPer1M == nil && out.OutputPer1M == nil {
		if v, ok := pickField(obj, "input"); ok {
			out.InputPer1M = barePricePtr(v)
		}
		if v, ok := pickField(obj, "output"); ok {
			out.OutputPer1M = barePricePtr(v)
		}
	}
	if out.InputPer1M != nil || out.OutputPer1M != nil {
		return out, true
	}

	// 4) Nested cost {input, output} object.
	for _, key := range []string{"cost", "costs"} {
		if craw, ok := obj[key]; ok {
			var cobj map[string]json.RawMessage
			if err := json.Unmarshal(craw, &cobj); err == nil && len(cobj) > 0 {
				if v, ok := pickField(cobj, "input", "prompt", "input_price", "prompt_price"); ok {
					out.InputPer1M = heuristicPricePtr(v)
				}
				if v, ok := pickField(cobj, "output", "completion", "output_price", "completion_price"); ok {
					out.OutputPer1M = heuristicPricePtr(v)
				}
				if out.InputPer1M != nil || out.OutputPer1M != nil {
					return out, true
				}
			}
		}
	}

	// 5) Scalar price/cost applied to both sides.
	if v, ok := pickField(obj, "price", "cost"); ok {
		p := heuristicPricePtr(v)
		if p != nil {
			out.InputPer1M = p
			o := *p
			out.OutputPer1M = &o
			return out, true
		}
	}
	return ModelPrice{}, false
}

// rawStringField returns the first present string field among names, or "".
func rawStringField(obj map[string]json.RawMessage, names ...string) string {
	for _, n := range names {
		if raw, ok := obj[n]; ok {
			var s string
			if err := json.Unmarshal(raw, &s); err == nil {
				return s
			}
		}
	}
	return ""
}

// priceValue extracts a price from a raw value that is a JSON number, a
// numeric string, a {"value":..,"unit":..} object, or a list of such objects
// (the first usable entry wins). The returned unit string may be empty.
func priceValue(raw json.RawMessage) (float64, string, bool) {
	if v, ok := numericFromRaw(raw); ok {
		return v, "", true
	}
	var entries []map[string]json.RawMessage
	if err := json.Unmarshal(raw, &entries); err == nil {
		for _, e := range entries {
			if v, ok := pickField(e, "value", "price", "amount", "usd"); ok {
				return v, rawStringField(e, "unit"), true
			}
		}
		return 0, "", false
	}
	var obj map[string]json.RawMessage
	if err := json.Unmarshal(raw, &obj); err == nil {
		if v, ok := pickField(obj, "value", "price", "amount", "usd"); ok {
			return v, rawStringField(obj, "unit"), true
		}
	}
	return 0, "", false
}

// pickPrice is pickField for values that may be unit-tagged lists/objects.
func pickPrice(obj map[string]json.RawMessage, names ...string) (float64, string, bool) {
	for _, n := range names {
		if raw, ok := obj[n]; ok {
			if v, unit, ok := priceValue(raw); ok {
				return v, unit, true
			}
		}
	}
	return 0, "", false
}

// unitPricePtr converts a price with an optional unit label into USD per 1M
// tokens. Known per-token units are scaled up; per-1M units are kept as-is;
// unknown or missing units fall back to the scale heuristic.
func unitPricePtr(v float64, unit string) *float64 {
	switch strings.ToLower(strings.TrimSpace(unit)) {
	case "permtokens", "per_mtok", "mtok", "per1mtokens", "per_1m_tokens", "per_million_tokens", "permilliontokens":
		return pricePtr(v)
	case "pertoken", "per_token", "token", "tokens":
		if v == 0 {
			return pricePtr(0)
		}
		return pricePtr(v * 1_000_000)
	default:
		return heuristicPricePtr(v)
	}
}

// explicitPricePtr is for fields documented as per-1M: unit-tagged values are
// converted by unit, untagged values are trusted as per-1M.
func explicitPricePtr(v float64, unit string) *float64 {
	if strings.TrimSpace(unit) == "" {
		return pricePtr(v)
	}
	return unitPricePtr(v, unit)
}

// ambiguousPricePtr is for fields whose scale is provider-dependent: the unit
// wins when present, otherwise the heuristic decides per-token vs per-1M.
func ambiguousPricePtr(v float64, unit string) *float64 {
	if strings.TrimSpace(unit) == "" {
		return heuristicPricePtr(v)
	}
	return unitPricePtr(v, unit)
}

// parsePricingContainer interprets one nested pricing payload. It accepts:
//   - an object of price fields (OpenRouter-style prompt/completion,
//     explicit *_per_1m keys), where each value may itself be a number, a
//     numeric string, or a list of unit-tagged entries (ZenMux-style)
//   - an array of billable entries such as
//     {"billable":"input.text","unit":"mtok","usd":1.2} (Architect-style)
func parsePricingContainer(raw json.RawMessage) (ModelPrice, bool) {
	out := ModelPrice{Currency: "USD"}
	var pobj map[string]json.RawMessage
	if err := json.Unmarshal(raw, &pobj); err == nil && len(pobj) > 0 {
		if v, unit, ok := pickPrice(pobj, "input_per_1m", "input_price_per_1m", "input_usd_per_1m", "prompt_per_1m", "prompt_price_per_1m"); ok {
			out.InputPer1M = explicitPricePtr(v, unit)
		} else if v, unit, ok := pickPrice(pobj, "prompt", "input", "input_price", "prompt_price"); ok {
			out.InputPer1M = ambiguousPricePtr(v, unit)
		}
		if v, unit, ok := pickPrice(pobj, "output_per_1m", "output_price_per_1m", "output_usd_per_1m", "completion_per_1m", "completion_price_per_1m"); ok {
			out.OutputPer1M = explicitPricePtr(v, unit)
		} else if v, unit, ok := pickPrice(pobj, "completion", "output", "output_price", "completion_price"); ok {
			out.OutputPer1M = ambiguousPricePtr(v, unit)
		}
		if out.InputPer1M != nil || out.OutputPer1M != nil {
			return out, true
		}
	}
	var entries []map[string]json.RawMessage
	if err := json.Unmarshal(raw, &entries); err == nil {
		for _, e := range entries {
			label := strings.ToLower(rawStringField(e, "billable", "name", "type", "label"))
			if strings.Contains(label, "cache") {
				continue
			}
			v, ok := pickField(e, "usd", "value", "price", "amount")
			if !ok {
				continue
			}
			unit := rawStringField(e, "unit")
			switch {
			case strings.Contains(label, "input") || strings.Contains(label, "prompt"):
				if out.InputPer1M == nil {
					out.InputPer1M = ambiguousPricePtr(v, unit)
				}
			case strings.Contains(label, "output") || strings.Contains(label, "completion"):
				if out.OutputPer1M == nil {
					out.OutputPer1M = ambiguousPricePtr(v, unit)
				}
			}
		}
	}
	if out.InputPer1M != nil || out.OutputPer1M != nil {
		return out, true
	}
	return ModelPrice{}, false
}

// preferredTierNames orders the service tiers used by tiered pricing payloads.
// "balanced" is the standard middle tier in Sail's asap/balanced/flex scheme;
// the remaining names cover other providers' conventional labels.
var preferredTierNames = []string{"balanced", "standard", "default", "payg", "flex", "asap"}

// parseTieredPerMillionPricing interprets a per-service-tier price map such as
// Sail's {"balanced":{"input":1.2,"cached_input":0.15,"output":8}}. Values are
// already USD per 1M tokens, so they are trusted as-is (cached prices are
// ignored). The standard tier wins when several are present; otherwise the
// lexicographically first tier keeps the result deterministic.
func parseTieredPerMillionPricing(raw json.RawMessage) (ModelPrice, bool) {
	var tiers map[string]json.RawMessage
	if err := json.Unmarshal(raw, &tiers); err != nil || len(tiers) == 0 {
		return ModelPrice{}, false
	}
	var chosen map[string]json.RawMessage
	for _, name := range preferredTierNames {
		traw, ok := tiers[name]
		if !ok {
			continue
		}
		var tobj map[string]json.RawMessage
		if err := json.Unmarshal(traw, &tobj); err == nil && len(tobj) > 0 {
			chosen = tobj
			break
		}
	}
	if chosen == nil {
		bestKey := ""
		for k := range tiers {
			if bestKey == "" || k < bestKey {
				bestKey = k
			}
		}
		var tobj map[string]json.RawMessage
		if err := json.Unmarshal(tiers[bestKey], &tobj); err == nil {
			chosen = tobj
		}
	}
	if chosen == nil {
		return ModelPrice{}, false
	}
	out := ModelPrice{Currency: "USD"}
	if v, ok := pickField(chosen, "input", "prompt", "input_price"); ok {
		out.InputPer1M = pricePtr(v)
	}
	if v, ok := pickField(chosen, "output", "completion", "output_price"); ok {
		out.OutputPer1M = pricePtr(v)
	}
	if out.InputPer1M == nil && out.OutputPer1M == nil {
		return ModelPrice{}, false
	}
	return out, true
}

// trimModelsPrefix normalizes Google-style "models/<id>" identifiers.
func trimModelsPrefix(id string) string {
	trimmed := strings.TrimSpace(id)
	if len(trimmed) >= len("models/") && strings.EqualFold(trimmed[:len("models/")], "models/") {
		return trimmed[len("models/"):]
	}
	return trimmed
}

// modelListEntries flattens the common provider model-list payload shapes into
// a slice of raw model entries: a top-level "data" or "models" array, or a bare
// array.
func modelListEntries(body []byte) []json.RawMessage {
	var top struct {
		Data   []json.RawMessage `json:"data"`
		Models []json.RawMessage `json:"models"`
	}
	entries := []json.RawMessage{}
	if err := json.Unmarshal(body, &top); err == nil {
		entries = append(entries, top.Data...)
		entries = append(entries, top.Models...)
	}
	if len(entries) == 0 {
		var arr []json.RawMessage
		if err := json.Unmarshal(body, &arr); err == nil {
			entries = arr
		}
	}
	return entries
}

// modelEntryID extracts the model identifier from one model-list entry,
// normalizing Google-style "models/<id>" names. It returns "" when the entry
// has no usable identifier.
func modelEntryID(e json.RawMessage) string {
	var head struct {
		ID      string `json:"id"`
		Model   string `json:"model"`
		ModelID string `json:"model_id"`
		Slug    string `json:"slug"`
		Name    string `json:"name"`
	}
	if err := json.Unmarshal(e, &head); err != nil {
		return ""
	}
	for _, candidate := range []string{head.ID, head.Model, head.ModelID, head.Slug, head.Name} {
		if strings.TrimSpace(candidate) != "" {
			return trimModelsPrefix(candidate)
		}
	}
	return ""
}

// ExtractModelPricing parses a whole provider model-list payload and returns
// pricing by model ID. It accepts the common container shapes: a top-level
// "data" or "models" array of objects with an id/model/model_id/slug/name
// field, or a bare array. Google AI Studio entries use "name": "models/<id>".
// Malformed payloads yield nil (never an error).
func ExtractModelPricing(body []byte) map[string]ModelPrice {
	out := make(map[string]ModelPrice)
	for _, e := range modelListEntries(body) {
		id := modelEntryID(e)
		if id == "" {
			continue
		}
		if price, ok := ParseModelPrice(e); ok {
			out[id] = price
		}
	}
	if len(out) == 0 {
		return nil
	}
	return out
}

// MergeModelPricing merges src into dst in place (src wins per model),
// skipping entries with no known price side.
func MergeModelPricing(dst map[string]ModelPrice, src map[string]ModelPrice) map[string]ModelPrice {
	if len(src) == 0 {
		return dst
	}
	if dst == nil {
		dst = make(map[string]ModelPrice, len(src))
	}
	for k, v := range src {
		if v.InputPer1M == nil && v.OutputPer1M == nil {
			continue
		}
		dst[k] = v.Clone()
	}
	return dst
}
