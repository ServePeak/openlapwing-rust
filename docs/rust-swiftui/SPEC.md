# Rust + SwiftUI Rewrite — Operational Specification

Status: normative for the `feat/rust-swiftui-v2` rewrite.
Original design: `DESIGN_RUST_SWIFTUI.md`.
Milestone evidence: `GOAL_CHECKLIST.md`.
Live deviations/status: `docs/rust-swiftui/RUNNING.md`.

This document states the requirements an implementation/handoff must preserve.
If code and this document disagree, stop and reconcile the document, the
checklist, and the code before declaring a milestone complete. Do not silently
widen scope or narrow a gate.

## 1. Product goal

Replace the Go gateway + desktop manager on macOS with three cooperating
binaries assembled into `dist/OpenLapwing.app`, using Rust for the always-on
daemon and SwiftPM/AppKit for the desktop shell. No Xcode project is allowed;
the build must work with Command Line Tools only.

Bundle layout:

```text
dist/OpenLapwing.app/
  Contents/
    Info.plist                    # LSUIElement=true for the tray app
    MacOS/
      OpenLapwing                 # pure AppKit tray / menu-bar host
    Helpers/
      lapwingd                    # Rust gateway daemon
      OpenLapwingUI               # ephemeral SwiftUI dashboard
    Resources/
      locales/<lang>.json         # pruned 13-locale strings
```

The tray and dashboard are sidecars around the daemon. The daemon owns local
state and all upstream traffic; the UI never talks to providers directly.

## 2. Scope lock

### Drop completely (do not port)

- Agents (`internal/agent`), MCP (`internal/mcp`, `internal/mcphub`,
  `mcp_bridge`), Skills APIs.
- CLI session-log sync in `internal/metrics`.
- Catalog background ETag refresh.
- Media generation relay (`internal/media`, image/audio/video generation
  adapters) and Playground/MultimodalPlayground. Chat multimodal input
  passthrough and SSRF URL safety stay.
- Legacy cloud/vault sync, telemetry, auto-updater.

### Keep and port with behavioral parity

1. Two-tier storage: `config.toml` device preferences + existing
   `gateway.db` WAL SQLite schema opened in place. No breaking migrations;
   additive tables/columns only.
2. Inference protocols:
   - `POST /v1/chat/completions` (OpenAI Chat Completions, SSE + non-stream)
   - `POST /v1/responses` (OpenAI Responses)
   - `POST /v1/messages` + `POST /v1/messages/count_tokens`
     (Anthropic Messages)
   - `POST /v1beta/models/*` (Gemini Native + Vertex AI; Vertex
     service-account JWT auth is in the target design)
   - `GET /v1/models` (OpenAI shape only)
   - `GET /v1beta/models` (Gemini shape only)
   - `GET /api/models?offset=&limit=&q=&provider=&free=` (server-paginated
     for UI; optional `?format=dual` legacy fallback)
   - Short aliases without `/v1` or `/v1beta` are supported where the Go
     server supports them.
3. Protocol translation, router, and metrics:
   - Bidirectional translation across OpenAI Chat, OpenAI Responses,
     Anthropic Messages, and Gemini Native/Vertex.
   - `thoughtSignature` + `tool_call_reasoning`: origin isolation, parallel
     tool calls sharing the first turn's signature, prefix-parts replay,
     7-day SQLite TTL, 256-entry L1 LRU with zero rows preloaded at boot.
   - Router: 512-entry sticky session affinity, `auto` pool scoring,
     priority/round-robin chains, nested routes with save-time DFS cycle
     rejection and runtime visited/depth guards, min-context aggregation,
     max-context/cheapest-price catalog metadata with route-ID override
     precedence, vendor `provider/model` pins, mid-stream failover,
     empty-reply rescue, 429 escalating freeze persisted in SQLite, custom
     headers/body merge, keyless local providers (Ollama).
   - Metrics: one `requests` row per logical request across failover
     attempts, TTFT/TPS/cache analytics, batched SQLite writer (channel cap
     512), dashboard/chart/log queries.
4. Admin HTTP API, IPC, and security:
   - Localhost guard and exact Host allowlist
     (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`; reject
     `0.0.0.0`, `localhost.evil.example`, lookalikes) with 403.
   - `Sec-Fetch-Site`/`Origin` write guard.
   - Per-boot 256-bit `0600` `<data>/admin.token`; UI sends
     `X-Lapwing-Token`.
   - Endpoints: `/api/health`, `/api/config`, `/api/routes`, `/api/models`,
     `/api/stats`, `/api/chart`, `/api/logs` (+`analytics`, `clear`),
     `/api/backup/{export,preview,import}`, gateway reload/toggle/stop, and
     manual Test / Fetch Models when implemented.
   - Unix `control.sock` (`0600`) for tray status/reload/shutdown, plus
     `lapwing.lock` `flock` and `ListenOrReclaim` semver HTTP probe.

## 3. Hard invariants

Violating any of these is a release blocker:

1. **Never read or mutate real user state during development/tests.** Do not
   open `~/.lapwing/`, the real `gateway.db`, or real API keys. Every test,
   smoke run, and benchmark uses `mktemp -d` plus `GATEWAY_DATA_DIR`,
   `HOME`, `XDG_CONFIG_HOME`, and non-default `PORT` (oracle uses `18499`,
   stub `18500`).
2. **Zero plaintext secrets in `config.toml` or Git.** API keys, GCP
   service-account JSON, and master keys live only in SQLite
   (`gateway.db`, mode `0600`). Fixtures use fake `sk-test-*` values.
3. **Official APIs only; passive health only.** No consumer-subscription
   OAuth hijacking, reverse proxying, or background timers polling upstream
   inference endpoints. Update health from real traffic or explicit manual
   Test actions.
4. **Preserve SSRF protection.** Remote media URL validation must block
   private, loopback, and link-local addresses, including redirects. Provider
   upstream URLs are validated before dialing. Outbound headers pass an
   allowlist; client `Host` is never forwarded.
5. **Preserve `.lapwing-backup` compatibility exactly.** PBKDF2-SHA256
   (210,000 iterations) + AES-256-GCM matching `internal/config/backup.go`;
   Go can decrypt Rust backups and Rust can decrypt the Go golden fixture.
6. **Keep the Go implementation intact until M7 passes.** The Go binary is
   the contract oracle. Do not delete or rewrite Go endpoints to make Rust
   tests pass.
7. **Fail closed on config writes.** Validate existing agent/config files
   before writing; never overwrite malformed files. Existing Go code remains
   untouched by the rewrite (except explicit shared scripts).
8. **Locale parity.** There are 13 supported UI locales. macOS must copy
   pruned locale JSONs from `web/src/i18n/locales/` and
   `cmd/desktop/locales.json`; no strings are re-translated in Swift. If new
   UI copy is added, update all 13 locales and keep the web/desktop sources
   consistent.

## 4. Rust daemon specification (`rust/`)

### Runtime and build

- Release profile: `opt-level="z"`, `lto="thin"`, `codegen-units=1`,
  `strip=true`, `panic="abort"`.
- Default macOS system allocator (`libmalloc`). Do **not** add jemalloc.
- Tokio: multi-thread runtime, `worker_threads(2)`,
  `max_blocking_threads(4)`, `thread_keep_alive(10s)`.
- Reqwest: one shared client; rustls, stream/json/gzip; HTTP/2 enabled
  (required for the mandated window setters in this reqwest version);
  `pool_max_idle_per_host(2)`, `pool_idle_timeout(30s)`, 256 KiB initial
  stream window, 512 KiB connection window.
- SQLite via `rusqlite` linking the macOS system
  `/usr/lib/libsqlite3.dylib` by default; optional `bundled-sqlite` feature
  only for environments without it.

### Storage

- One writer connection + at most two on-demand pooled readers, dropped on
  idle quiescence.
- PRAGMAs: `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`,
  `foreign_keys=ON`, `cache_size=-512`, `mmap_size=0`, `temp_store=DEFAULT`,
  `soft_heap_limit=2097152`, `journal_size_limit=4194304`.
- Passive idle quiescence: after in-flight traffic reaches zero and stays
  zero for 60s, run one `PRAGMA shrink_memory` +
  `PRAGMA wal_checkpoint(PASSIVE)` and prune expired 1-minute RPM/TPM
  entries. No recurring poll timers.
- Go-compatible schema, opened in place. `provider_freezes` is an additive
  table used by the persisted 429 ladder.

### Catalog

- One `ArcSwap<CatalogSnapshot>` shared by router and HTTP handlers.
- Contiguous string arena + flat `Vec<ModelEntry>` + precomputed
  `CatalogIndex`; stream `/v1/models` and `/v1beta/models` directly from the
  index without intermediate `HashMap`/`Value` trees.

### Router semantics

- Sticky affinity keyed by session fingerprint, 512-entry LRU.
- `auto` scoring over verified/available models; min-context aggregation;
  route-ID override for max-context/cheapest metadata.
- Custom priority and round-robin routes; nested routes validated at save
  time (DFS cycle rejection) and guarded at runtime (visited + depth).
- Vendor-prefix `provider/model` pins and target-provider pins.
- On upstream 429: immediate model cooldown (60s) and provider ladder:
  2nd hit in 24h → 5m, 3rd → 30m, 4th → 2h, 5th+ → 24h. Persist hits/until
  in `provider_freezes`. A success resets ladder, cooldown, and persisted
  row; manual unfreeze clears all.
- Failover across candidates on retryable errors; one metrics row records
  all attempts.

### Metrics

- Batched writer with channel capacity 512.
- Enqueue must be non-blocking; on a full channel, perform a tracked
  fallback insert so counts are not lost.
- Graceful shutdown must flush queued rows, stop the writer task, and await
  every tracked overflow insert before process exit. The regression test
  enqueues >512 rows while the SQLite writer lock is held.
- Request rows: timestamp/date/hour, client, requested model, provider,
  model, prompt/completion/cached/reasoning/total tokens, cache hit,
  duration, TTFT, status, success, error message, attempts JSON, modality,
  media count, task ID.

### Security and errors

- Validate provider upstream URLs before dialing; reject unsupported
  schemes and link-local/metadata hosts. Loopback is allowed for local
  providers and tests.
- Remote media URLs are never fetched; private targets become
  `[Remote Media: <url>]` placeholders. Inline `data:` media may pass
  through.
- Never include provider API keys in transport errors, logs, metrics, or
  response bodies. Redact both raw and percent-encoded query values.
- Upstream error snippets are whitespace-normalized and truncated on UTF-8
  boundaries.
- Admin write endpoints require the localhost/Host/Origin guard and the
  per-boot token where applicable.

## 5. macOS SwiftPM specification (`macos/`)

- `swift-tools-version: 5.10`, platform `.macOS(.v14)`. No Xcode project.
- Command Line Tools compatibility: no `#Preview`, `@Entry`, `@Observable`,
  or macro plugins. Use `ObservableObject`, `@Published`, `@StateObject`,
  `@ObservedObject`, `NSWindow`, `NSHostingController`.

### Targets

1. **`LapwingClient` (library)**
   - Unix socket client for `$DATA/control.sock`; one request per connection,
     line or JSON command, one JSON response line.
   - HTTP client for the admin API; reads `admin.token` (0600) and sends
     `X-Lapwing-Token`. Never print/log the token.
   - Shared Codable models for health, catalog/provider/model/route rows,
     stats/chart/logs, and backup metadata.
   - `L10n` loads only the active locale JSON from
     `Contents/Resources/locales/<lang>.json`.
2. **`OpenLapwingTray` → `Contents/MacOS/OpenLapwing`**
   - Pure AppKit, `LSUIElement=true`, zero `import SwiftUI`, zero
     `import WebKit`.
   - Fixed-width template `NSStatusItem`; verify visibility with
     `statusItem.button?.window?.frame.origin.y >= 0` (macOS 26/27 Tahoe
     Control Center behavior).
   - `NSMenuDelegate.menuWillOpen` lazy status refresh; no timers or
     `TimelineView`.
   - Ensure `lapwingd` is running; show status; copy
     `http://127.0.0.1:<port>`; spawn `Contents/Helpers/OpenLapwingUI` for
     "Open Dashboard"; clean quit; `SMAppService` launch-at-login toggle.
3. **`OpenLapwingUI` → `Contents/Helpers/OpenLapwingUI`**
   - Ephemeral SwiftUI `NavigationSplitView` with six tabs: Overview,
     Providers, Models (native `Table` backed by
     `/api/models?offset=&limit=100`), Routes (nested chains + cycle errors),
     Logs (paginated, TTFT/TPS/attempts), Settings (port/proxy/retention/
     language/encrypted backup import-export).
   - `applicationShouldTerminateAfterLastWindowClosed` **must** return
     `true` so closing the window terminates the process and reclaims
     SwiftUI/AppKit memory.

## 6. Packaging (`scripts/bundle_rust_swift_app.sh`, M6)

- Build all three binaries in release mode.
- Stage to `<dest>.new` and swap with atomic `mv -f`; fresh inode avoids
  macOS AMFI `SIGKILL` exit 137.
- Write `Info.plist` with `LSUIElement=true`.
- Copy pruned 13-locale JSONs.
- Ad-hoc sign with `codesign --force --sign - --deep`; verify with
  `codesign --verify --deep --strict`.
- Bundle gate: `codesign --verify --deep --strict dist/OpenLapwing.app`
  exits 0 and an isolated temp launch works cleanly.

## 7. Ordered milestones and gates

Record exact command output in `GOAL_CHECKLIST.md` after each milestone.

| Milestone | Scope | Gate |
|---|---|---|
| M0 | Preflight; branch; golden contract oracle | Go oracle 100% |
| M1 | Rust core, SQLite WAL, backup parity | Bidirectional Go↔Rust backup decrypt + Go-created WAL DB opened in place |
| M2 | axum admin API, streaming catalog, guards | 403 DNS-rebinding, 400 route-cycle, golden catalog parity |
| M3 | Router, metrics, OpenAI/Anthropic adapters | Oracle 100% of OpenAI/Anthropic/router/failover vectors |
| M4 | Gemini/Vertex + `thoughtSignature` P0 | 300-turn eviction/restart replay + Rust oracle 100% |
| M5 | SwiftPM `LapwingClient` + `OpenLapwingTray` | `swift build -c release` via CLT; `otool -L` shows zero SwiftUI/WebKit linkage |
| M6 | Ephemeral SwiftUI 6-tab dashboard + `.app` | `codesign --verify --deep --strict` exits 0; isolated temp launch clean |
| M7 | RAM benchmark + final proof | lapwingd median ≤10 MB x86_64 / ≤12 MB arm64, decay ≤+3 MB; tray idle ≤25/28 MB after UI open/close; 0 WebKit helpers; Rust oracle 100% |

M0 fixture: 17 providers, 3,652 models, 25 custom routes (+ built-in
`auto`), 2,500 seeded requests, 1,000 thought signatures, Go-exported
`.lapwing-backup`. The oracle is built from
`scripts/contract_oracle/{oracle,stubupstream}` and must never require live
upstream calls or real user state.

## 8. Contract test matrix

The oracle (`scripts/verify_contracts.sh --target go|rust`) must cover:

- health and isolated-port identity;
- `/v1/models` OpenAI shape and `/v1beta/models` Gemini shape, entry counts,
  route entries, context/price metadata;
- `/api/models` pagination (Rust; Go legacy full list accepted by the
  current oracle assertion);
- all four inference protocols and usage extraction;
- Gemini Studio and Vertex API-key URL/auth routes;
- nested-route resolution;
- route self/indirect-cycle and unknown-reference rejection with config
  preserved;
- 429 failover, both upstream attempts observed, one log row with attempts;
- DNS-rebinding/evil Host rejection (403), allowed localhost Host;
- SSRF media blocking (metadata + loopback placeholder, no fetch) and
  provider metadata dial refusal;
- header allowlist/custom header-body passthrough/forbidden Host save-time
  rejection;
- `thoughtSignature` seeded recall, generate→replay, Gemini inbound
  passthrough;
- chat streaming smoke;
- stats/catalog counts;
- backup export/preview/wrong-passphrase and committed golden fixture;
- secret hygiene (masked API output, no plaintext secrets in
  `config.toml`).

As of M4, both targets pass **52/52**. Any new endpoint or behavior should
add an oracle vector only when it is covered by the current milestone gate;
do not weaken existing assertions.

## 9. Accepted implementation deviations

The following are current, intentional, and recorded in `GOAL_CHECKLIST.md`
M4. They are accepted for M4 but remain candidates for later milestones:

1. Streaming relays upstream SSE bytes unchanged; cross-protocol SSE event
   translation is not implemented. Same-protocol streaming works.
2. Remote media is never fetched; public remote media in OpenAI → Gemini
   conversion also becomes placeholder text (inline base64 passes through).
3. Vertex service-account `credentials_json` OAuth is not implemented;
   API-key Vertex routing works and service-account credentials return an
   explicit configuration error.
4. `/api/stats` omits `quota_usage`; nine M2 admin/health endpoints remain
   501 stubs as listed in `RUNNING.md` and pinned by tests.
5. The oracle's `api-models-smoke` accepts both Go's legacy ignore-limit
   response and Rust's paginated response.

Do not treat these as permission to remove safety checks, change protocol
shapes, or skip M5–M7 gates. Update this section and the running/checklist
records when a deviation is fixed or a new one is accepted.
