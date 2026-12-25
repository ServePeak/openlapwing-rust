# Contract Oracle (M0 Golden Fixture)

`scripts/verify_contracts.sh --target go|rust` builds the selected gateway,
a fake upstream (`stubupstream`), and the oracle driver (`oracle`), then runs
every check against an isolated gateway (`mktemp` data dir, `PORT=18499`,
stub on `127.0.0.1:18500`). It never reads the real `~/.lapwing/` and uses
only fake `sk-test-*` keys. As of M4, both targets pass the full 52-check
oracle (`CONTRACTS GO: 52/52 PASS`, `CONTRACTS RUST: 52/52 PASS`).

Run:

```bash
export PATH="/tmp/gosdk/go/bin:$PATH"
scripts/verify_contracts.sh --target go             # Go gateway, expect 52/52 PASS
scripts/verify_contracts.sh --target rust           # Rust lapwingd release build, expect 52/52 PASS
KEEP_TMP=1 scripts/verify_contracts.sh --target rust # preserve temp dir + logs
ORACLE_UPDATE_GOLDEN=1 scripts/verify_contracts.sh --target go  # refresh golden fixture below
```

## Fixture (generated programmatically by `oracle`)

- 17 providers (OpenAI-compatible, OpenAI Responses, Anthropic, Gemini Studio,
  Vertex API-key, one metadata-base probe provider, 9 bulk-fill providers),
  3,652 models total, all `Available` verified so `/v1/models` lists them.
- 25 custom routes (+ built-in `auto`), including the 3-level nest
  `oracle-nest-top → oracle-nest-mid → oracle-nest-leaf → oracle-openai/oracle-chat-model`
  and the priority failover route `oracle-failover` (429 provider → backup).
- 2,500 seeded `requests` rows (`client=contract-oracle-seed`, deterministic
  RNG 42) and 1,000 `thought_signatures` rows inserted directly into the
  isolated `gateway.db` after boot; row 0 is the seeded-recall vector
  `oracle-seeded-call-001`.
- `fixtures/golden-backup.lapwing-backup`: Go-exported encrypted backup
  (PBKDF2-SHA256, 210k iterations, AES-256-GCM; test-only passphrase
  `oracle-golden-passphrase`) for M1 Go↔Rust decrypt cross-checks. Regenerate
  with `ORACLE_UPDATE_GOLDEN=1`. A fresh export is also validated every run.

## Coverage (M0)

Health; `/v1/models` + `/v1beta/models` shapes and route entries; `/api/models`
smoke; OpenAI Chat (content/usage/single log row), Responses, Anthropic
Messages + count_tokens, Gemini Native and Vertex `generateContent` against
the stub; nested-route resolution; 429 failover with one log row carrying both
attempts; route self/indirect-cycle and unknown-ref rejection (400, config
preserved); DNS-rebinding `Host` rejection on admin API (403); SSRF media-URL
blocking (metadata + loopback never fetched, placeholder substituted) and the
provider `base_url` metadata probe; header sanitization (provider custom
header/body passthrough, forbidden `Host` rejected at save, client
User-Agent forwarded while unlisted headers are dropped and the outbound
`Host` is the stub's); `thoughtSignature` seeded-SQLite recall, live
generate→replay round-trip, and Gemini-inbound signature passthrough; chat
streaming smoke; stats/catalog counts; backup export/preview/wrong-passphrase
and the committed golden fixture; secret hygiene (masked API output, no
secrets in `config.toml`).

M0 vs M4 for `thoughtSignature`: M0 proves single-turn persistence/recall and
DB-fallback recall. The 300-turn eviction + restart replay (256-entry LRU) is
the M4 gate in `DESIGN_RUST_SWIFTUI.md` §6 and is not claimed by M0.

## Stub upstream

`stubupstream` echoes all four protocol shapes with fixed usage values,
returns 429 when the request carries the `sk-test-429` credential (any auth
position) or the `oracle-429` model, returns a signed `functionCall` when the
Gemini body contains `oracle-tool`, streams Chat-completions SSE, and records
every request for assertions via `/__oracle__/requests|reset|health`.
