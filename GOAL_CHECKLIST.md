# OpenLapwing Rust + SwiftUI Rewrite — GOAL_CHECKLIST

Spec: `DESIGN_RUST_SWIFTUI.md` (Option B-Rust + SwiftUI). This file tracks ordered
milestones M0–M7 and their gates (§6 of the spec). Record exact command outputs
after each milestone. Existing Go code stays intact on `feat/rust-swiftui-v2`
until M7 passes; the Go binary is the golden contract oracle.

Hard invariants (spec §2): never read/open `~/.lapwing/` or real API keys; all
runs isolated via `mktemp -d` + `GATEWAY_DATA_DIR`/`HOME`/`XDG_CONFIG_HOME` +
`PORT=18499`; zero plaintext secrets in `config.toml`/Git (fake `sk-test-…`
keys only in fixtures); official APIs only, passive health only; preserve
SSRF + header sanitization and `.lapwing-backup` crypto (PBKDF2-SHA256
210,000 iterations + AES-256-GCM).

## Toolchain (verbatim, M0 preflight)

Captured on branch `feat/rust-swiftui-v2` before any implementation. Go via
`export PATH="/tmp/gosdk/go/bin:$PATH"`; Swift is Command Line Tools only
(no Xcode). npm: `/opt/local/bin/node /opt/local/lib/node_modules/npm/bin/npm-cli.js`.

```
$ go version
go version go1.27.5 darwin/amd64
$ rustc --version
rustc 1.99.0 (b940084d7 2026-09-28)
$ cargo --version
cargo 1.99.0 (5f94df478 2026-08-27)
$ swift --version
swift-driver version: 1.120.5 Apple Swift version 6.1.2 (swiftlang-6.1.2.1.2 clang-1700.0.13.5)
Target: x86_64-apple-macosx15.0
$ python3 --version
Python 3.13.16
$ sqlite3 --version
3.54.0 2026-10-09 15:46:58 be8d059e9a49089ab2dce5ed26dd87aaf598fdc5fbe0b107c0dd758464bcd5e3 (64-bit)
$ /opt/local/bin/node --version
v24.21.0
$ xcodebuild -version
xcode-select: error: tool 'xcodebuild' requires Xcode, but active developer directory '/Library/Developer/CommandLineTools' is a command line tools instance
$ uname -m
x86_64
```

Notes: `python3` and `sqlite3` exist, but the oracle deliberately uses Go
helpers (`scripts/contract_oracle/stubupstream`, `scripts/contract_oracle/oracle`)
so contract runs do not depend on Python. Swift 6.1.2 CLT-only constrains the
SwiftPM work in M5/M6 (no Xcode, no SwiftUI macros, per spec §5).

## Milestones & gates (spec §6)

- [x] **M0 — Preflight & Golden Contract Oracle.** Verify rustc/cargo/swift/Go;
  branch `feat/rust-swiftui-v2` + this checklist; `scripts/contract_oracle/` +
  `scripts/verify_contracts.sh` seeding isolated 17-provider / 3,652-model /
  25-route (incl. 3-level nested; 25 custom routes + built-in `auto`) /
  2,500-request / 1,000-signature fixture + Go-generated `.lapwing-backup`,
  testing all 4 protocols, `thoughtSignature`, nested routes,
  `/v1/models` + `/v1beta/models`, 429 failover + 1-row logging, SSRF blocking,
  header sanitization, DNS-rebinding `Host` rejection.
  **Gate: `scripts/verify_contracts.sh --target go` = 100% pass.**
- [ ] **M1 — Rust Core, SQLite WAL & Backup Parity.** Scaffold `rust/`,
  storage/SQLite split pool, `CatalogSnapshot`, `flock`, `control.sock`,
  `ListenOrReclaim`, `.lapwing-backup` crypto.
  **Gate: `cargo test` passes bidirectional Go↔Rust backup decrypt + opening
  Go-created WAL `gateway.db` in place.**
- [ ] **M2 — Rust Admin API, Streaming Catalog & Security.** `axum` server,
  DNS-rebinding/token middleware, streaming `/v1/models` + `/v1beta/models`,
  paginated `/api/models`, `/api/config`, `/api/routes`, `/api/stats`,
  `/api/chart`, `/api/logs`, `/api/backup/*`.
  **Gate: `cargo test` passes 403 DNS-rebinding tests, 400 route-cycle test,
  and golden catalog parity.**
- [ ] **M3 — Router, Metrics & OpenAI/Anthropic Adapters.** Router, metrics
  batch writer, SSRF/header guards, OpenAI Chat/Responses, Anthropic Messages.
  **Gate: contract oracle passes 100% of OpenAI, Anthropic, router, and
  failover vectors.**
- [ ] **M4 — Gemini/Vertex & thoughtSignature P0 Parity.** Gemini/Vertex
  adapters + 256-entry SQLite-backed signature LRU (0 boot preload).
  **Gate: 300-turn eviction+restart replay passes AND
  `scripts/verify_contracts.sh --target rust` = 100% pass.**
- [ ] **M5 — SwiftPM Pure-AppKit Tray + LapwingClient.** `macos/Package.swift`,
  `LapwingClient`, `OpenLapwingTray`.
  **Gate: `swift build -c release` succeeds via CLT alone; `otool -L` proves
  zero SwiftUI/WebKit linkage in `OpenLapwingTray`.**
- [ ] **M6 — Ephemeral SwiftUI 6-Tab Dashboard + `.app`.** `OpenLapwingUI` +
  `scripts/bundle_rust_swift_app.sh`.
  **Gate: `codesign --verify --deep --strict dist/OpenLapwing.app` exits 0;
  isolated temp launch works cleanly.**
- [ ] **M7 — RAM Benchmark Harness & Final Proof.** `scripts/bench_ram.sh`
  (N=5, seeded fixture + stub SSE upstream `:18500`, external `footprint`).
  **Gate: `lapwingd` median ≤10 MB (x86_64) / ≤12 MB (arm64) with decay
  within +3 MB; tray-idle ≤25/28 MB after UI open/close; 0 WebKit helpers;
  `scripts/verify_contracts.sh --target rust` = 100% pass.**

## M0 — Preflight & Golden Contract Oracle

Status: in progress (oracle implementation; gate pending first full run).

Fixture (all fake secrets, generated programmatically by the oracle):
17 providers / 3,652 models / 25 custom routes (+ built-in `auto`, incl.
3-level nested `oracle-nest-top → oracle-nest-mid → oracle-nest-leaf`) /
2,500 seeded `requests` rows / 1,000 `thought_signatures` rows, plus a
Go-generated encrypted `.lapwing-backup` (passphrase `oracle-golden-passphrase`,
test-only) under `scripts/contract_oracle/fixtures/` for M1 cross-checks.

Oracle coverage (see `scripts/contract_oracle/README.md` for the full list):
health; `/v1/models` + `/v1beta/models` shapes; all four inference protocols
(OpenAI Chat, OpenAI Responses, Anthropic Messages, Gemini Native + Vertex
API-key against the stub); nested-route resolution; route-cycle/unknown-ref
rejection (400); DNS-rebinding `Host` rejection (403) on admin API; SSRF media
blocking; header sanitization (custom header/body passthrough, forbidden
`Host` at save time, client-header allowlist); 429 failover with a single
log row carrying attempts; `thoughtSignature`
seeded-DB-recall + live Gemini round-trip smoke. Full 300-turn
eviction+restart replay is M4 scope, not M0.

**M0 gate: PASS** — `scripts/verify_contracts.sh --target go` exits 0 at
52/52 (three consecutive full runs; first run was 51/52 only because the
golden fixture did not exist yet — bootstrap, not a Go bug). Verbatim stdout
of the recorded run (`2>` progress banners omitted; tool_call_id, cycle
endpoint order, and metadata dial timing vary run to run):

```
PASS seed-config-accepted: POST /api/config 200 with 17 providers / 3652 models / 25 routes
PASS config-providers-17: GET /api/config providers=17 routes=25
PASS config-routes-25: custom routes=25 (plus built-in auto)
PASS config-api-keys-masked: GET /api/config masks provider keys (no plaintext sk-test-*)
PASS config-toml-no-secrets: config.toml contains no sk-test-* secrets
PASS seed-db-rows: inserted 2500 requests + 1000 thought_signatures + 100 tool_call_reasoning
PASS health-200: status=200 body_port=18499
PASS models-openai-shape: status=200 entries=3678 (3652 models + 26 route entries expected)
PASS models-openai-seeded-present: contains oracle-chat-model, gemini-oracle-flash, oracle-metadata-model
PASS models-openai-routes-present: contains route entries oracle-nest-top, oracle-failover, auto
PASS models-context-metadata: oracle-chat-model context_length=128000 (seeded 128000)
PASS models-gemini-shape: status=200 gemini_models=3678 openai_entries=3678
PASS api-models-smoke: status=200 entries=3678 (limit=2 currently ignored by Go handler; TODO M2 server pagination)
PASS logs-seeded-2500: total(seed client)=2500 want 2500
PASS signatures-seeded-1000: thought_signatures=1000 want 1000
PASS chat-openai-content: status=200 text="oracle-chat-ok" x-provider="oracle-openai"
PASS chat-openai-usage: prompt=11 completion=7 (stub 11/7)
PASS chat-openai-logged-once: logs 0->1 newest_prompt=11 success=true
PASS responses-openai: status=200 text="oracle-responses-ok" input_tokens=13
PASS anthropic-messages: status=200 text="oracle-anthropic-ok" output_tokens=9 input_tokens=17
PASS anthropic-count-tokens: status=200 input_tokens=7
PASS gemini-generate: status=200 text="oracle-gemini-ok" promptTokenCount=19
PASS vertex-generate: status=200 stub=/v1/projects/oracle-test-project/locations/global/publishers/google/models/gemini-oracle-vertex:generateContent?key=sk-test-vertex
PASS nested-route-resolves: status=200 text="oracle-chat-ok" x-provider="oracle-openai"
PASS failover-429-succeeds: status=200 text="oracle-chat-ok" x-provider="oracle-openai-backup"
PASS failover-single-log-row: logs 0->1 attempts=2 newest_success=true first_outcome=rate_limited/429 last_outcome=ok
PASS failover-stub-saw-both: stub saw 429-provider=true backup-provider=true
PASS route-cycle-config-400: status=400 body={"error":"Invalid routes: route reference cycle detected: oracle-cycle-b -\u003e oracle-cycle-a -\u003e oracle-cycle-b"}
PASS route-cycle-self-400: status=400 body={"error":"route \"oracle-cycle-self\" references itself (route cycle: oracle-cycle-self -\u003e oracle-cycle-self)"}
PASS route-unknown-ref-400: status=400 body={"error":"Invalid routes: route \"oracle-bad-ref\" target references unknown route \"no-such-route\""}
PASS route-rejections-preserve-config: after rejections routes=25 providers=17 (unchanged)
PASS dns-rebinding-evil-host-403: status=403 body={"error":"forbidden host header (DNS rebinding protection)"}
PASS dns-rebinding-zero-host-403: status=403 body={"error":"forbidden host header (DNS rebinding protection)"}
PASS host-localhost-allowed-200: status=200
PASS ssrf-media-metadata-blocked: status=200 stub_placeholder=true
PASS ssrf-media-loopback-blocked: status=200 placeholder=true fetched_secret=false
PASS ssrf-provider-metadata-not-served: status=502 err=<nil> elapsed=10.018s body={"error":{"code":"upstream_error","message":"Post \"http://169.254.169.254/v1/chat/completions\": dial tcp 169.254.169.254:80: i/o timeout","type":"server_error... (save-time base_url currently accepted; request fails at dial)
PASS header-custom-passthrough: status=200 custom_header=true custom_body=true
PASS header-forbidden-host-save-400: status=400 body={"error":"Invalid custom headers for provider oracle-openai: custom header \"Host\" is not allowed"}
PASS header-client-allowlist: status=200 ua_forwarded=true evil_leaked=false stub_host="127.0.0.1:18500"
PASS thought-signature-seeded-recall: status=200 stub_has_seeded_sig=true
PASS thought-signature-generate: status=200 tool_call_id="call_1798089266787743000_1"
PASS thought-signature-replay: status=200 stub_has_sig=true db_err=<nil> db_sig="oracle-thought-sig-001"
PASS thought-signature-gemini-inbound: status=200 stub_has_inbound_sig=true
PASS chat-stream-smoke: status=200 body_contains_text=true bytes=934
PASS stats-provider-count: status=200 upstream_count=17 available_models=3652
PASS stats-available-models: available_models=3652 want 3652
PASS routes-admin-list: status=200 routes=26 nest-top=true failover=true
PASS backup-export: status=200 encrypted=true provider_count=17
PASS backup-preview-fresh: status=200 provider_count=17
PASS backup-wrong-passphrase-400: status=400 body={"code":"invalid_passphrase","error":"invalid passphrase or corrupted backup"}
PASS backup-golden-fixture: status=200 provider_count=17 (committed Go-generated fixture)
CONTRACTS GO: 52/52 PASS
```

Rust stub (expected until M4): `scripts/verify_contracts.sh --target rust`
prints `CONTRACTS RUST: NOT IMPLEMENTED (Rust daemon lands in M1-M4; gate is
M4)` and exits 1.

Pre-existing Go bugs / TODOs found by M0 (assertions pin current behavior;
nothing was silently weakened):

1. **TODO(M2) — `/api/models` pagination missing.** `handleModels` ignores
   `offset`/`limit`/`q`/`provider`/`free` and always returns the full catalog
   (3,678 entries for `?limit=2`). DESIGN §3 requires server-paginated
   `/api/models` for the UI; Rust must implement it (M2 gate includes golden
   catalog parity). Oracle check `api-models-smoke` documents this.
2. **TODO(M2/M3) — no save-time SSRF deny for provider `base_url`.** Saving a
   provider with `base_url=http://169.254.169.254/v1` succeeds; a targeted
   request fails only at dial (502; observed both `i/o timeout` after ~10s
   and immediate `host is down`, network-dependent). Loopback bases are
   allowed by design (local Ollama-style providers; all stub providers prove
   the path works). Media-URL SSRF blocking itself is correct and proven
   (`validateSafeMediaURL` placeholders, never fetched). Decide in M2/M3
   whether metadata/link-local provider bases should also be denied at save;
   oracle check `ssrf-provider-metadata-not-served` pins "never served".
3. No other Go defects found: every other current-behavior assertion passed
   as-is, including Vertex API-key routing to a loopback stub, signature
   DB-fallback recall for rows inserted after boot, and 429 failover logging
   exactly one row with both attempts. Oracle semantics: all checks run and
   report (full drift picture); exit code is non-zero if any check fails
   (`-fail-fast` available in the oracle binary for halt-on-first-failure).

Commits: `1301376` (branch scaffold + this checklist + spec), plus the
oracle commit adding `scripts/contract_oracle/` + `scripts/verify_contracts.sh`
and this M0 record (see `git log` on `feat/rust-swiftui-v2`). Not pushed.
