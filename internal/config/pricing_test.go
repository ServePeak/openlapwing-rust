package config

import (
	"encoding/json"
	"math"
	"testing"
)

func approxEq(t *testing.T, got *float64, want float64) {
	t.Helper()
	if got == nil {
		t.Fatalf("expected price %v, got nil", want)
	}
	if math.Abs(*got-want) > 1e-9 {
		t.Fatalf("expected price %v, got %v", want, *got)
	}
}

func TestParseModelPriceOpenRouterStyle(t *testing.T) {
	raw := json.RawMessage(`{"id":"openai/gpt-4o","pricing":{"prompt":"0.00000015","completion":"0.0000006","request":"0"}}`)
	price, ok := ParseModelPrice(raw)
	if !ok {
		t.Fatal("expected pricing to parse")
	}
	approxEq(t, price.InputPer1M, 0.15)
	approxEq(t, price.OutputPer1M, 0.60)
	if price.IsFreeKnown() {
		t.Fatal("paid model must not report free")
	}
}

func TestParseModelPriceFreeAndExplicitPer1M(t *testing.T) {
	price, ok := ParseModelPrice(json.RawMessage(`{"pricing":{"prompt":"0","completion":"0"}}`))
	if !ok || !price.IsFreeKnown() {
		t.Fatalf("expected known-free price, got ok=%v price=%+v", ok, price)
	}
	for _, payload := range []string{
		`{"input_price_per_1m":0.5,"output_price_per_1m":1.5}`,
		`{"input_per_1m":0.5,"output_per_1m":1.5}`,
	} {
		p, ok := ParseModelPrice(json.RawMessage(payload))
		if !ok {
			t.Fatalf("expected parse for %s", payload)
		}
		approxEq(t, p.InputPer1M, 0.5)
		approxEq(t, p.OutputPer1M, 1.5)
	}
}

func TestParseModelPriceAmbiguousFields(t *testing.T) {
	// Large values are assumed already per-1M; tiny values per-token.
	p, ok := ParseModelPrice(json.RawMessage(`{"input_price":0.15,"output_price":0.6}`))
	if !ok {
		t.Fatal("expected input_price parse")
	}
	approxEq(t, p.InputPer1M, 0.15)
	approxEq(t, p.OutputPer1M, 0.6)

	p, ok = ParseModelPrice(json.RawMessage(`{"input_cost":0.0000002,"output_cost":{"x":1}}`))
	if !ok {
		t.Fatal("expected per-token input_cost parse")
	}
	approxEq(t, p.InputPer1M, 0.2)

	p, ok = ParseModelPrice(json.RawMessage(`{"cost":{"input":0.25,"output":1.25}}`))
	if !ok {
		t.Fatal("expected nested cost parse")
	}
	approxEq(t, p.InputPer1M, 0.25)
	approxEq(t, p.OutputPer1M, 1.25)
}

func TestParseModelPriceUnitTaggedAndBillable(t *testing.T) {
	// ZenMux-style: pricings values are unit-tagged lists.
	p, ok := ParseModelPrice(json.RawMessage(`{"id":"m","pricings":{"prompt":[{"value":4,"unit":"perMTokens","currency":"USD"}],"completion":[{"value":20,"unit":"perMTokens","currency":"USD"}]}}`))
	if !ok {
		t.Fatal("expected unit-tagged pricings to parse")
	}
	approxEq(t, p.InputPer1M, 4)
	approxEq(t, p.OutputPer1M, 20)

	// A per-token unit is scaled up even when the number is tiny.
	p, ok = ParseModelPrice(json.RawMessage(`{"pricings":{"prompt":{"value":0.000001,"unit":"perToken"}}}`))
	if !ok {
		t.Fatal("expected per-token unit object to parse")
	}
	approxEq(t, p.InputPer1M, 1)

	// Architect-style: pricing array of billable entries; cache entries ignored.
	p, ok = ParseModelPrice(json.RawMessage(`{"pricing":[{"billable":"input.text","unit":"mtok","usd":0.998638},{"billable":"cache.read","unit":"mtok","usd":0.0998638},{"billable":"output.text","unit":"mtok","usd":2.995914}]}`))
	if !ok {
		t.Fatal("expected billable pricing array to parse")
	}
	approxEq(t, p.InputPer1M, 0.998638)
	approxEq(t, p.OutputPer1M, 2.995914)

	// Infron-style minimum per-1M prices.
	p, ok = ParseModelPrice(json.RawMessage(`{"id":"m","min_prompt_price":0.05,"min_completion_price":0.25}`))
	if !ok {
		t.Fatal("expected minimum prices to parse")
	}
	approxEq(t, p.InputPer1M, 0.05)
	approxEq(t, p.OutputPer1M, 0.25)

	// Zero minimums are known-free.
	p, ok = ParseModelPrice(json.RawMessage(`{"min_prompt_price":0,"min_completion_price":0}`))
	if !ok || !p.IsFreeKnown() {
		t.Fatalf("expected known-free minimums, got ok=%v price=%+v", ok, p)
	}
}

func TestParseModelPriceTieredAndNestedPer1M(t *testing.T) {
	// Sail-style: prices per service tier, already USD per 1M tokens. The
	// standard "balanced" tier wins and cached input is ignored.
	p, ok := ParseModelPrice(json.RawMessage(`{"id":"moonshotai/Kimi-K3","pricing_usd_per_million_tokens":{"asap":{"input":1.5,"cached_input":0.2,"output":10},"balanced":{"input":1.2,"cached_input":0.15,"output":8},"flex":{"input":0.7,"cached_input":0.1,"output":6}}}`))
	if !ok {
		t.Fatal("expected tiered per-1M pricing to parse")
	}
	approxEq(t, p.InputPer1M, 1.2)
	approxEq(t, p.OutputPer1M, 8)

	// A single unknown tier name still parses deterministically.
	p, ok = ParseModelPrice(json.RawMessage(`{"pricing_usd_per_million_tokens":{"promo":{"input":0.5,"output":2}}}`))
	if !ok {
		t.Fatal("expected single-tier pricing to parse")
	}
	approxEq(t, p.InputPer1M, 0.5)
	approxEq(t, p.OutputPer1M, 2)

	// Token Harbor-style: explicit per-1M USD fields nested under pricing.
	p, ok = ParseModelPrice(json.RawMessage(`{"id":"claude-opus-5.5","pricing":{"input_usd_per_1m":4,"output_usd_per_1m":20,"cache_read_usd_per_1m":0.2,"cache_write_usd_per_1m":5}}`))
	if !ok {
		t.Fatal("expected nested *_usd_per_1m pricing to parse")
	}
	approxEq(t, p.InputPer1M, 4)
	approxEq(t, p.OutputPer1M, 20)

	// The same fields at the top level are also understood.
	p, ok = ParseModelPrice(json.RawMessage(`{"input_usd_per_1m":0,"output_usd_per_1m":1.5}`))
	if !ok {
		t.Fatal("expected top-level *_usd_per_1m pricing to parse")
	}
	approxEq(t, p.InputPer1M, 0)
	approxEq(t, p.OutputPer1M, 1.5)
}

func TestParseModelPriceUnknownNeverErrors(t *testing.T) {
	for _, payload := range []string{
		`{"id":"m1"}`,
		`{"id":"m1","pricing":{"prompt":"not-a-number"}}`,
		`{"id":"m1","input_price":-5}`,
		`not json at all`,
		`{}`,
		`{"pricing":"free"}`,
	} {
		if _, ok := ParseModelPrice(json.RawMessage(payload)); ok {
			t.Fatalf("expected no pricing for %s", payload)
		}
	}
	if got := ExtractModelPricing([]byte(`{"data":[{"id":"a"}]}`)); got != nil {
		t.Fatalf("expected nil pricing map, got %v", got)
	}
}

func TestExtractModelPricingContainers(t *testing.T) {
	body := []byte(`{"data":[{"id":"m1","pricing":{"prompt":"0.000001","completion":"0.000002"}},{"id":"m2"}],"models":[{"name":"models/gemini-x","input_price_per_1m":0.1}]}`)
	got := ExtractModelPricing(body)
	if len(got) != 2 {
		t.Fatalf("expected 2 priced models, got %v", got)
	}
	approxEq(t, got["m1"].InputPer1M, 1.0)
	approxEq(t, got["m1"].OutputPer1M, 2.0)
	approxEq(t, got["gemini-x"].InputPer1M, 0.1)

	// Bare array shape.
	got = ExtractModelPricing([]byte(`[{"id":"solo","price":0}]`))
	if len(got) != 1 || !got["solo"].IsFreeKnown() {
		t.Fatalf("expected bare-array free price, got %v", got)
	}
}

func TestParseModelPriceNestedScaleHeuristic(t *testing.T) {
	// OpenRouter-style per-token values stay tiny and are converted.
	p, ok := ParseModelPrice(json.RawMessage(`{"pricing":{"prompt":"0.00000015","completion":"0.0000006"}}`))
	if !ok {
		t.Fatal("expected per-token pricing to parse")
	}
	approxEq(t, p.InputPer1M, 0.15)
	approxEq(t, p.OutputPer1M, 0.60)

	// Per-1M values inside the same object must not be multiplied by 1e6.
	p, ok = ParseModelPrice(json.RawMessage(`{"pricing":{"input":3.0,"output":15.0}}`))
	if !ok {
		t.Fatal("expected per-1M pricing object to parse")
	}
	approxEq(t, p.InputPer1M, 3.0)
	approxEq(t, p.OutputPer1M, 15.0)

	// Explicit per-1M keys win even when the value is small.
	p, ok = ParseModelPrice(json.RawMessage(`{"pricing":{"input_per_1m":0.001,"output_per_1m":0.002}}`))
	if !ok {
		t.Fatal("expected explicit per-1M pricing to parse")
	}
	approxEq(t, p.InputPer1M, 0.001)
	approxEq(t, p.OutputPer1M, 0.002)

	// Zero stays known-free.
	p, ok = ParseModelPrice(json.RawMessage(`{"pricing":{"input":0,"output":0}}`))
	if !ok || !p.IsFreeKnown() {
		t.Fatalf("expected known-free, got ok=%v %+v", ok, p)
	}
}

func TestParseModelPriceTopLevelAndImplausible(t *testing.T) {
	p, ok := ParseModelPrice(json.RawMessage(`{"input":0.0000005,"output":0.000002}`))
	if !ok {
		t.Fatal("expected top-level input/output to parse")
	}
	approxEq(t, p.InputPer1M, 0.5)
	approxEq(t, p.OutputPer1M, 2.0)

	// Token limits sharing the key must not become absurd prices.
	if _, ok := ParseModelPrice(json.RawMessage(`{"input":128000,"output":8192}`)); ok {
		t.Fatal("implausibly large values must be treated as unknown")
	}
	if _, ok := ParseModelPrice(json.RawMessage(`{"input":-5}`)); ok {
		t.Fatal("negative prices must be treated as unknown")
	}
}

func TestExtractModelPricingIDShapes(t *testing.T) {
	body := []byte(`{"data":[
		{"model":"by-model","pricing":{"prompt":0.000001}},
		{"model_id":"by-model-id","input_price_per_1m":1.0},
		{"slug":"org/by-slug","cost":{"input":0.1,"output":0.2}},
		{"name":"models/gemini-z","pricing":{"prompt":"0.0000001"}}
	]}`)
	got := ExtractModelPricing(body)
	for _, id := range []string{"by-model", "by-model-id", "org/by-slug", "gemini-z"} {
		if _, ok := got[id]; !ok {
			t.Fatalf("missing pricing for %q in %v", id, got)
		}
	}
	if _, ok := got["models/gemini-z"]; ok {
		t.Fatal("Google models/ prefix must be stripped")
	}
	approxEq(t, got["org/by-slug"].OutputPer1M, 0.2)
}
