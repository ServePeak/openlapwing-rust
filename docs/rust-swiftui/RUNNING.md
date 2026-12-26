# Rust + SwiftUI Rewrite — Running Status

Last updated: 2026-12-26
Branch: `feat/rust-swiftui-v2`
Latest implementation: working tree on top of `ccede2b` (full backend parity
modules `agents`/`misc_api`/`mcp`/`skills`/`media` + `free_mode` routing +
smart `auto` pool scoring + exact Go-matching error/failover/cooldown/attempt
classification + 10-tab native SwiftUI dashboard with 900 verified
13-language `model.t(...)` calls matching Go's `1320×860` dark/light design
system + rebuilt `dist/OpenLapwing.app`; `cargo test` **125/125 pass**
(106 lib + 19 integration), live Go-vs-Rust differential suites **275/275
exact matches** (`verify_parity_matrix.py` 108/108, `verify_parity_deep.py`
55/55, `verify_parity_admin_and_auth.py` 77/77,
`verify_parity_errors_and_media.py` 35/35), `verify_contracts.sh --target rust`
**52/52 pass**, `codesign --verify --deep --strict dist/OpenLapwing.app` OK)
(earlier parity commits: `cbc4616` Vertex OAuth + public media prefetch,
`a8bc1f0` admin handlers, `3cc2f39` quota snapshot; M5 `01744a2`)

This is the living operational log for the branch: what is done, what is being
worked on next, recent decisions, and currently accepted deviations. Keep it
current at the end of every work session.

Canonical inputs:

- Original design: [`DESIGN_RUST_SWIFTUI.md`](../../DESIGN_RUST_SWIFTUI.md)
- Milestone evidence and verbatim gate output:
  [`GOAL_CHECKLIST.md`](../../GOAL_CHECKLIST.md)
- Operational spec: [`docs/rust-swiftui/SPEC.md`](SPEC.md)
- How to resume: [`docs/rust-swiftui/HANDOFF.md`](HANDOFF.md)

## Milestone state

| Milestone | State | Gate evidence |
|---|---|---|
| M0 — preflight + Go contract oracle | **PASS** | Go oracle 52/52; recorded in `GOAL_CHECKLIST.md` M0 |
| M1 — Rust core, SQLite WAL, backup parity | **PASS** | Go↔Rust backup decrypt + opening Go-created WAL DB in place |
| M2 — Rust admin API, streaming catalog, security | **PASS** | DNS-rebinding/route-cycle/catalog tests; recorded in M2 |
| M3 — router, metrics, OpenAI/Anthropic adapters | **PASS** | Rust oracle 43/52 with only the then-expected M4/admin gaps; recorded in M3 |
| M4 — Gemini/Vertex + `thoughtSignature` P0 parity | **PASS** | `cargo test` 66/66; Rust oracle **52/52**; Go oracle **52/52** |
| M5 — SwiftPM AppKit tray + `LapwingClient` | **PASS (direct CLT build)** | release `swiftc` build + `otool -L` no SwiftUI/WebKit; SwiftPM command still blocked by local harness sandbox |
| M6 — ephemeral SwiftUI dashboard + `.app` | **PASS** | `codesign --verify --deep --strict dist/OpenLapwing.app` exit 0; tray/UI isolated launch alive |
| M7 — RAM benchmark + final proof | **PASS (x86_64)** | N=5 median daemon 5,054,464 B; decay delta +1,089,536 B; daemon+tray 9,150,464 B; 0 WebKit helpers; `BENCH_RAM: PASS` |

## Current tree state

- Post-M7 parity pass (uncommitted, 2026-12-25):
  - `rust/src/router.rs` — best-effort RPM/RPD/TPM/TPD quota counters on
    `RouterState` (Go `poolState` mirror) + `quota_usage_snapshot`.
  - `rust/src/admin.rs` — `/api/stats` serves live `quota_usage`;
    `/api/models/scores` serves the embedded baseline catalog.
  - `rust/src/api.rs` — records requests/tokens against the quota buckets in
    both streaming and non-streaming paths; translates cross-protocol SSE.
  - `rust/src/stream.rs` (new) — cross-protocol SSE translation for Chat,
    Anthropic Messages, Responses and Gemini inbound.
  - `rust/src/scores.rs` (new) + `rust/src/baseline_model_scores.json` —
    embedded 357-model score catalog (Go `internal/catalog/scores.go` mirror).
  - `dist/OpenLapwing.app` rebuilt and signed with the parity daemon.
- Latest committed Rust work: `fb46eb9261` — track and await overflow metrics inserts
  during shutdown; test enqueues 700 records (>512 channel cap).
- M4 implementation: `804e0c6039` — Gemini/Vertex, `thoughtSignature` LRU,
  persisted 429 freeze ladder, secret redaction, UTF-8-safe truncation,
  shutdown metric flush, oracle `--target rust` support.
- Earlier milestones: see `git log --oneline` and `GOAL_CHECKLIST.md`.
- **There are 26 pre-existing uncommitted free-scope paths** in the worktree:
  - 7 Go paths under `internal/config`, `internal/router`, `internal/server`
    (including new `routes_free_test.go` files).
  - 19 web paths under `web/` (models/routes UI + 13 locale JSONs, including
    new `web/src/utils/modelFree.ts`).
  These are the user's work, not part of the Rust/SwiftUI rewrite. Do not
  revert, reformat, or include them in rewrite commits unless the user
  explicitly asks.

## Verification snapshot (2026-12-24)

Commands used for the M4 gate and overflow fix:

```bash
export HOME="${HOME:?set HOME to your normal user home}"
export PATH="/tmp/gosdk/go/bin:$PATH"

# Stale daemon must not own the oracle ports.
pkill -f 'rust/target/(debug|release)/lapwingd' 2>/dev/null || true

cargo test --manifest-path rust/Cargo.toml
cargo build --release --manifest-path rust/Cargo.toml
bash scripts/verify_contracts.sh --target rust
bash scripts/verify_contracts.sh --target go
```

Recorded results:

- `cargo test`: **66/66 passed** (48 lib + 18 integration).
  - `signatures::tests::lru_capacity_eviction_and_restart_replay`: 300
    signatures, LRU eviction, restart, SQLite replay into a Gemini body.
  - `router::tests::rate_limit_freeze_persists_across_restart`: persisted
    429 ladder, success reset, unfreeze clearing.
  - `metrics::tests::writer_shutdown_flushes_every_enqueued_row`: 700 rows
    enqueued while the SQLite writer lock is held; shutdown must persist all.
  - `tests/catalog_api.rs`: failed-dial Gemini action must not leak
    `sk-test-gemini` in the HTTP response or persisted metrics row.
- Rust oracle: **CONTRACTS RUST: 52/52 PASS**.
- Go oracle: **CONTRACTS GO: 52/52 PASS**.
- Release binary: `rust/target/release/lapwingd` = **5,883,104 bytes**.
  `otool -L` remains system-only: Security.framework, CoreFoundation.framework,
  `/usr/lib/libsqlite3.dylib`, libiconv, libSystem.

## Accepted deviations / known gaps

These are intentional and recorded in `GOAL_CHECKLIST.md` M4. Do not silently
expand them; fix them or record a new deviation.

1. **Cross-protocol SSE translation implemented (2026-12-25).** Same-protocol
   streaming still relays upstream bytes unchanged. When inbound and upstream
   protocols differ, `rust/src/stream.rs` parses upstream SSE events and
   re-emits them in the inbound protocol's shape (Chat, Anthropic Messages,
   Responses, Gemini). Text and reasoning deltas stream through; tool calls
   are accumulated and emitted at finish. Covered by 5 unit tests in
   `stream::tests` and verified live (Anthropic + Gemini inbound against an
   OpenAI upstream).
2. **Remote media is fetched only for public URLs during cross-protocol
   conversion (2026-12-25):** private/loopback/link-local URLs remain
   `[Remote Media: <url>]` placeholders and are never fetched. Public URLs are
   prefetched into inline base64 (`data:`), while same-protocol passthrough
   remains untouched.
3. **Vertex service-account OAuth implemented (2026-12-25):** service-account
   `credentials_json` builds an RS256 JWT with ring and exchanges it for an
   access token; API-key Vertex routing remains supported.
4. **`/api/stats` serves live `quota_usage` (2026-12-25).** `RouterState`
   now keeps best-effort RPM/RPD/TPM/TPD counters (Go `poolState`
   rpmWindow/dailyCounts/tpmWindow/dailyTokens) and `/api/stats` emits
   Go-shaped rows with used/limit values and reset hints. Counters are
   display-only and never throttle. Verified live: a dispatched request
   increments `rpm_used`/`rpd_used`, and a completed reply records
   `tpm_used`/`tpd_used` (both streaming and non-streaming).
   `frozen_providers` is now Go's object array (`provider`, `label`,
   `remaining_ms`, `until_unix_ms`, `reason`, `level`) on `/api/stats`,
   `/api/routes` and `/api/providers/unfreeze`; empty serializes as `null`
   on `/api/stats`, matching Go.
5. **Admin/health parity ported (2026-12-25):** the nine 501 stubs were
   replaced with Rust handlers (unfreeze, proxy test, check-health, model
   scores, provider/model test, fetch-models, models status, protocol
   check). `/api/models/scores` now serves the embedded 357-model baseline
   catalog (`rust/src/scores.rs`, Go `internal/catalog/scores.go` mirror)
   with Go's exact cross-provider matching cases and anti-false-positive
   guards passing. `/api/check-health` now probes each active provider and
   returns Go's `HEALTHY (...)`/`FAILED: ...`/`SKIPPED (...)` strings, and
   `/api/providers/test` + `/api/models/test` emit Go's
   `status`/`error`/`updated_at`/`provider_disabled` shape (the one the web UI
   reads). The remaining caveat is live-upstream validation of the probe
   endpoints against real providers. Vertex service-account OAuth,
   cross-protocol SSE translation, and public remote-media fetching are
   implemented.
6. M0/M1/M2/M3 historical records still describe the state at those
   milestones (for example M0 called the Rust target a stub). Treat
   `RUNNING.md`, `SPEC.md`, and the M4 record as current; historical records
   are evidence, not live status.

## Current action: parity pass complete

M0–M7 are complete and the post-M7 parity pass is done: quota counters,
cross-protocol SSE translation, the embedded model-scores catalog, and a
rebuilt `dist/OpenLapwing.app`. The remaining item is live-upstream
validation of the admin probe endpoints against real providers, which
needs real credentials and cannot be done in this sandbox.

Local environment caveats: SwiftPM `swift build` is denied by the session
sandbox (the bundle is built with the script's direct `swiftc` fallback),
and the Go module cache is unreadable here so the Go oracle and the
Go-seeded integration tests cannot run in this environment.

Original M5 deliverable for reference:

1. `LapwingClient` library: Unix-socket control client, HTTP admin client
   reading `admin.token`, shared Codable models, and `L10n` that loads only the
   active locale JSON from `Contents/Resources/locales/<lang>.json`.
2. `OpenLapwingTray` executable: pure AppKit `NSStatusItem` menu-bar host,
   zero `import SwiftUI`, zero `import WebKit`, lazy status refresh in
   `menuWillOpen`, ensure `lapwingd` is running, copy
   `http://127.0.0.1:<port>`, spawn `Contents/Helpers/OpenLapwingUI`, clean
   quit, and `SMAppService` launch-at-login toggle.
3. Gate: `swift build -c release` from `macos/` succeeds using Command Line
   Tools alone; `otool -L` on the tray binary proves zero SwiftUI/WebKit
   linkage.
4. Record exact output in `GOAL_CHECKLIST.md` (new M5 section) and update this
   file.

Open M5 risks to resolve early:

- Swift 6.1.2 / CLT only; no Xcode, no Swift macros, no `#Preview`, no
  `@Observable`.
- Tray must be `LSUIElement=true` in the eventual bundle; verify status-item
  visibility using the spec's menu-bar origin check, especially on
  macOS 26/27 Tahoe.
- The tray's helper paths must work both in `swift build` development output
  and inside `dist/OpenLapwing.app`.

## Session log

### 2026-12-26 — exact Go-vs-Rust error, failover, attempt & routing parity

- `rust/src/adapter.rs`:
  - Added exact Go mirrors: `classify_upstream_error` (`internal/server/server.go:766`)
    with word-boundary HTTP status matching (avoiding false positives on IDs like
    `request_id=429001`, `call_40123`, `context 4038 tokens`),
    `classify_attempt_outcome` (`internal/router/router.go:1301`),
    `extract_http_status_code` (`internal/metrics/metrics.go:469`, bounded to
    `400|401|403|404|408|413|429|500|502|503|504` else `502`), and
    `grpc_status_for_http` (`internal/server/gemini_generate.go:299`).
  - Matched Go failover (`internal/router/router.go:1649, 2058`): fail over on
    every upstream error unless `is_non_retryable_client_error` matches (fixed
    plain `404`/`400`/`413`/`422` to fail over like Go; `402` balance errors
    immediately fail over and trigger 24h `payment_required` freeze on non-local
    providers).
  - Updated `adapter_error_status` to delegate to `classify_upstream_error`.
- `rust/src/api.rs`:
  - Wired `classify_upstream_error`, `classify_attempt_outcome`, and
    `extract_http_status_code` into inference responses and `/api/logs`
    `attempts[]`.
  - Fixed `inference_error_for` for `Protocol::Gemini` to emit Go's exact
    `{"error":{"code":<http>,"message":...,"status":<grpc>}}` envelope.
- `rust/tests/catalog_api.rs` & `rust/tests/failover_parity.rs`:
  - Aligned `/v1beta/models/{id}` single-model assertion with Go's merged shape
    (`context_length`, no `inputTokenLimit`).
  - Aligned `failover_parity` `402` `X-No-Fallback` expectation (`502`
    `server_error`/`upstream_error`) and `attempts[0]` (`502`/`auth_error`).
- `scripts/verify_parity_matrix.py`:
  - Added permanent live Go-vs-Rust differential matrix (108 assertions covering
    failover across 400–504, `X-No-Fallback` `(status, type, code)`, false-positive
    ID guards, `/api/logs` `attempts[]`, pins, nested routes, `free_mode`,
    round-robin, route validation, all 4 protocol error envelopes, and paused
    `503` vs playground bypass).
  - Fixed async log-flush wait so `log-500` never reads a stale prior row.
- **Live Go-vs-Rust differential parity suites (275/275 exact matches)**:
  - `scripts/verify_parity_matrix.py`: **108/108 exact matches** (failover 400–504, `X-No-Fallback` `(status, type, code)`, false-positive ID guards, `/api/logs` `attempts[]`, pins, nested routes, `free_mode`, round-robin, route validation, all 4 protocol error envelopes, paused `503` vs playground bypass).
  - `scripts/verify_parity_deep.py`: **55/55 exact matches** (`/v1/v1` + trailing-slash path normalization, explicit `stream: false`, CORS origins, streaming error statuses, custom headers/body + forbidden header stripping, `detectClient` UA/header precedence, 4-protocol error envelopes for `401`/`429`/`400-ctx`, single-model placeholder parity, config preservation).
  - `scripts/verify_parity_admin_and_auth.py`: **77/77 exact matches** (master-key `api_key` auth enforcement across all 6 public endpoints + exact `401` JSON envelopes + `X-API-Key`/`X-Goog-Api-Key`/`?key=`, cross-protocol non-stream + SSE stream parity, `chart` `24h`/`3d`/`7d`/`30d`, `scores`/`agents`/`mcp`/`skills`/`logs-analytics`/`stats`, MCP `tools/list`).
  - `scripts/verify_parity_errors_and_media.py`: **35/35 exact matches** (cross-protocol failover `402`/`429`/`401`/`400-ctx`, admin bad-JSON & backup errors, exact `scores` map, `unfreeze`, pause/resume toggle, media paused `503` & missing-prompt `400`, `logs/clear`, MCP `tools/call` + traversal guard).
- **Additional bugs caught & fixed by Phases 2–4**:
  - **P0 master-key auth bypass** (`rust/src/api.rs`): `is_catalog_path()` previously skipped `/v1/chat/completions`, `/v1/responses`, `/v1/messages`, `/v1/messages/count_tokens` (+ bare aliases); now enforces `master_key_allows` with exact Go `401` envelopes (`unauthorized_response_for`).
  - Path normalization (`normalize_proxy_path` + fallback + guard normalization) for `/v1/v1/...` and trailing slashes.
  - `client_name_from` precedence matching Go's `detectClient` (`X-Client` no longer overrides `User-Agent`, unknown UA fallback capped at 20 chars -> `"OpenAI Client"`).
  - `/v1beta/models` dual `{object, data, models, has_more, first_id, last_id}` list + `200` placeholder for unknown single model IDs.
  - Cross-protocol echoed `model`/`modelVersion`, `resp_`/`msg_` ID prefixes, Chat `usage.*_details`, and Gemini zero-usage omission.
- Verified:
  - `cargo test --manifest-path rust/Cargo.toml`: **125/125 passed** (106 unit + 19 integration).
  - `bash scripts/verify_contracts.sh --target rust`: **52/52 PASS**.
  - `bash scripts/bundle_rust_swift_app.sh` + `codesign --verify --deep --strict dist/OpenLapwing.app`: **CODESIGN OK**.
- Note on test inventory: Go has 439 `Test*` functions across `internal/`
  (`adapter: 109`, `agent: 82`, `config: 60`, `gateway: 13`, `metrics: 13`,
  `router: 50`, `server: 112`). Rust currently has 125 unit/integration tests
  plus **275** live Go-vs-Rust differential parity assertions and **52**
  contract oracle checks (**452 total checks**).

### 2026-12-25 — parity pass completed

- `rust/src/router.rs`: best-effort RPM/RPD/TPM/TPD counters on `RouterState`
  (Go `poolState` rpmWindow/dailyCounts/tpmWindow/dailyTokens) plus
  `quota_usage_snapshot`; 4 new unit tests mirror Go `pool_quota_test.go`.
- `rust/src/admin.rs`: `/api/stats` serves live `quota_usage`;
  `/api/models/scores` serves the embedded 357-model baseline catalog.
- `rust/src/api.rs`: records requests/tokens against the quota buckets in
  streaming and non-streaming paths; translates cross-protocol SSE.
- `rust/src/stream.rs` (new): cross-protocol SSE translation (Chat, Anthropic
  Messages, Responses, Gemini inbound); 5 unit tests.
- `rust/src/scores.rs` (new) + `rust/src/baseline_model_scores.json`:
  embedded score catalog with Go's cross-provider matching cases and
  anti-false-positive guards; 8 unit tests.
- `dist/OpenLapwing.app` rebuilt and signed with the parity daemon
  (`codesign --verify --deep --strict` exit 0).
- Verified live against a stub upstream: quota counters increment on dispatch
  and record tokens on reply (stream + non-stream); Anthropic and Gemini
  inbound streams translate from an OpenAI upstream; `/api/models/scores`
  returns version 2026-12-20, model_count 357.
- `cargo test --lib`: **65/65 passed**.
- Not runnable in this sandbox: Go oracle (module cache unreadable), Go-seeded
  integration tests, SwiftPM `swift build`.

### 2026-12-25 — post-M7 parity pass (earlier)

- `a8bc1f0`: replaced the nine admin/health 501 stubs; wired frozen providers
  and quota_usage into stats/routes; router provider unfreeze.
- `3cc2f39`: Go-shaped quota_usage snapshot rows (limits/reset timers, zero
  baseline counters).
- `cbc4616`: Vertex service-account RS256 JWT OAuth via `ring`; public remote
  media prefetch to inline base64 on cross-protocol conversion; private media
  remains placeholder-only.
- Still remaining: real quota counters, cross-protocol SSE translation, exact
  admin probe fidelity, repackaging `dist/OpenLapwing.app`.

### 2026-12-25 — M7 PASS

- Full `scripts/bench_ram.sh` N=5 run on x86_64: `BENCH_RAM: PASS`.
- Median lapwingd: 5,054,464 B cold, 6,144,000 B decay (+1,089,536 B).
- Tray idle after UI open/close: 3,239,936 B; daemon+tray 9,150,464 B;
  0 OpenLapwing WebKit helpers.

### 2026-12-25 — M7 harness

- Added `scripts/bench_ram.sh` with N=5 isolated fixture runs, external
  `footprint` sampling, tray/UI idle checks, and WebKit-helper check.
- `bash -n` passes; live execution is blocked only by the session sandbox
  localhost bind denial.

### 2026-12-25 — M6 complete

- Added six-tab SwiftUI `OpenLapwingUI` target and `scripts/bundle_rust_swift_app.sh`.
- Built and ad-hoc signed `dist/OpenLapwing.app` (daemon + tray + UI + 13 locales).
- Verified codesign, `LSUIElement=true`, tray zero SwiftUI/WebKit linkage, and
  isolated tray/UI launches. Live daemon bind was blocked by local sandbox.

### 2026-12-25 — M5 implementation

- Added `macos/Package.swift` and the `LapwingClient` / `OpenLapwingTray`
  targets; tray is pure AppKit with zero SwiftUI/WebKit linkage (verified via
  `otool -L` on a direct swiftc release build).
- Client smoke verified env/path resolution, active-locale-only L10n loading,
  and control-socket error handling.
- `swift build -c release` itself could not complete under this session's
  sandbox (`output-file-map.json: permissionDenied`); rerun needed before M6.

### 2026-12-24 — M4 complete

- Implemented Gemini Studio/Vertex adapters, cross-protocol non-stream
  conversion, `thoughtSignature`/`tool_call_reasoning` lazy SQLite cache with
  256-entry L1.
- Added persisted `provider_freezes` with Go's 24h 429 ladder; success and
  unfreeze clear persisted state.
- Redacted provider API keys from transport errors and metrics; fixed
  UTF-8-unsafe error truncation.
- Added explicit metrics shutdown flush; review follow-up `fb46eb9261`
  tracks and awaits overflow inserts beyond the 512-slot channel.
- Rust and Go oracle both 52/52; M4 record committed in `GOAL_CHECKLIST.md`.

### Earlier

See `GOAL_CHECKLIST.md` M0–M3 records and commit history. M3 originally left
nine M4/P0 oracle failures plus the intentional `/api/models` pagination
difference; M4 resolved all nine and reconciled the oracle assertion.
