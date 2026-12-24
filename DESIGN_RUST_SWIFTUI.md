# OpenLapwing Option B-Rust + SwiftUI Implementation Spec

## 1. Target Three-Binary macOS Bundle (No Xcode Required)
Build two top-level directories — `rust/` (Cargo workspace) and `macos/` (SwiftPM package) — assembled into `dist/OpenLapwing.app`:
- `Contents/Helpers/lapwingd` (Rust): Always-on gateway daemon owning `127.0.0.1:8399`, `~/.lapwing/control.sock` (`0600`), `~/.lapwing/lapwing.lock` (`flock`), and `~/.lapwing/gateway.db` (WAL, `0600`). Target idle `phys_footprint`: <= 10 MB (`x86_64`) / <= 12 MB (`arm64`).
- `Contents/MacOS/OpenLapwing` (Pure AppKit Swift): Always-on `LSUIElement=true` menu bar host (`NSStatusItem`). ZERO `import SwiftUI`, ZERO `import WebKit`, ZERO background timers or `TimelineView`. Target constant idle `phys_footprint`: 12–15 MB (never ratchets after UI open/close).
- `Contents/Helpers/OpenLapwingUI` (Ephemeral SwiftUI, macOS 14+): Spawned on "Open Dashboard"; `applicationShouldTerminateAfterLastWindowClosed` MUST return `true` so closing the window terminates the process and reclaims 100% of SwiftUI/AppKit memory.

## 2. Environment, Isolation & Security Invariants
- Dev machine quirks:
  - Go toolchain: `export PATH="/tmp/gosdk/go/bin:$PATH"` (`go1.27.5 darwin/amd64`)
  - npm (if reading web locale JSONs): `/opt/local/bin/node /opt/local/lib/node_modules/npm/bin/npm-cli.js`
- Hard invariants (NEVER VIOLATE):
  1. NEVER read, copy, or open `~/.lapwing/`, `~/.lapwing/gateway.db`, or real API keys. Every test, smoke run, and benchmark MUST use `mktemp -d` with `GATEWAY_DATA_DIR`, `HOME`, `XDG_CONFIG_HOME`, and `PORT=18499`.
  2. Zero plaintext secrets in `config.toml` or Git. Secrets live ONLY in SQLite (`gateway.db`, mode `0600`).
  3. Official APIs only, passive health only. ZERO background timers polling upstream LLM endpoints.
  4. Preserve SSRF-safe remote media URL validation (block private/loopback/link-local IPs including redirects) and outbound header allowlist sanitization (`internal/adapter/forward_headers.go`, `internal/adapter/media.go`).
  5. Preserve exact `.lapwing-backup` crypto compatibility: PBKDF2-SHA256 (210,000 iterations) + AES-256-GCM matching `internal/config/backup.go`.
  6. Keep existing Go code intact on branch `feat/rust-swiftui-v2` until M7 passes so the Go binary serves as the contract oracle.

## 3. Scope Lock
DROP completely (do NOT port):
- Agents (`internal/agent`), MCP (`internal/mcp`, `internal/mcphub`, `mcp_bridge`), Skills (`skills_api.go`).
- CLI session-log sync in `internal/metrics`.
- `internal/catalog` background ETag refresh.
- Media generation relay (`internal/media`, image/audio/video gen adapters) and `Playground` / `MultimodalPlayground` (KEEP chat multimodal input passthrough and SSRF URL safety).
- Legacy cloud/vault sync, telemetry, and auto-updater.

KEEP & PORT with 100% behavioral parity (against Go code & tests):
1. Two-tier storage: `config.toml` (device prefs) + existing `gateway.db` WAL SQLite schema opened in place (zero breaking schema migrations).
2. Inference protocols:
   - `POST /v1/chat/completions` (OpenAI Chat Completions, SSE + non-streaming)
   - `POST /v1/responses` (OpenAI Responses)
   - `POST /v1/messages` + `POST /v1/messages/count_tokens` (Anthropic Messages)
   - `POST /v1beta/models/*` (Google Gemini Native + GCP Vertex AI Service Account JWT auth)
   - `GET /v1/models` (OpenAI shape only), `GET /v1beta/models` (Gemini shape only), `GET /api/models?offset=&limit=&q=&provider=&free=` (server-paginated for UI; optional `?format=dual` fallback).
3. Protocol translation, router & metrics:
   - Bidirectional translation across all 4 protocols (`internal/adapter/*`).
   - `thoughtSignature` + `tool_call_reasoning` (`internal/adapter/signatures.go`): origin isolation, parallel tool calls sharing first turn's signature, `PrefixParts` replay, 7-day SQLite TTL. Use a 256-entry L1 LRU (0 rows preloaded at boot; fetch from SQLite on miss).
   - Router (`internal/router/*`): sticky session-fingerprint affinity (512-entry LRU), `auto` pool scoring, custom priority/round-robin chains, nested routes (save-time DFS cycle rejection + runtime visited/depth guard), min-context aggregation, max-context + cheapest-price metadata in `/v1/models` with route-ID override precedence, vendor-prefix `provider/model` routing, mid-stream failover, empty-reply rescue, 429 escalating freeze (24h persisted in SQLite), custom headers/body merge, keyless local providers (Ollama).
   - Metrics (`internal/metrics/*`): one `requests` row per logical request across failover attempts, TTFT/TPS/cache-hit analytics, batched SQLite writer (channel cap 512), dashboard/chart/log queries.
4. Admin HTTP API, IPC & security:
   - Localhost guard + exact-match `Host` allowlist (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`; reject `0.0.0.0` and lookalikes like `localhost.evil.example` with `403`) + `Sec-Fetch-Site`/`Origin` write guard + per-boot 256-bit `0600` `~/.lapwing/admin.token` (`X-Lapwing-Token` header for `OpenLapwingUI`).
   - Endpoints: `/api/config`, `/api/routes`, `/api/models`, `/api/stats`, `/api/chart`, `/api/logs` (+`analytics`, `clear`), `/api/health`, `/api/backup/export`, `/api/backup/import`, manual Test & Fetch Models, gateway reload/stop.
   - Unix socket `~/.lapwing/control.sock` (`0600`) for tray status/reload/shutdown + `flock` `~/.lapwing/lapwing.lock` + `ListenOrReclaim` SemVer HTTP probe.

## 4. Rust Daemon Specification (`rust/`)
- Release profile: `opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`, `strip = true`, `panic = "abort"`.
- Allocator: default macOS system allocator (`libmalloc`). Do NOT add `jemalloc`.
- Crates & runtime limits:
  - `tokio` (`rt-multi-thread`, `net`, `io-util`, `time`, `sync`, `signal`, `macros`): `worker_threads(2)`, `max_blocking_threads(4)`, `thread_keep_alive(Duration::from_secs(10))`.
  - `axum = "0.8"`, `tower-http`, `bytes = "1"`, `futures-util`, `tokio-stream`.
  - `reqwest = { version = "0.13", default-features = false, features = ["rustls", "stream", "json", "gzip"] }`: single shared `Client`, `pool_max_idle_per_host(2)`, `pool_idle_timeout(30s)`, HTTP/2 initial stream window 256 KiB, connection window 512 KiB.
  - `rusqlite = { version = "0.41", default-features = false, features = ["limits", "backup"] }` linking `/usr/lib/libsqlite3.dylib` by default (add optional `bundled-sqlite` feature using `bundled`).
  - `serde`, `serde_json`, `toml`, `arc-swap`, `lru`, `aes-gcm = "0.10"`, `pbkdf2`, `sha2`, `hmac`, `rand`, `base64`, `semver`, `libc`, `tracing`.
- SQLite split pool (1 writer + max 2 on-demand readers dropped on idle):
  - Per-connection PRAGMAs: `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`, `foreign_keys=ON`, `cache_size=-512`, `mmap_size=0`, `temp_store=DEFAULT`, `soft_heap_limit=2097152`, `journal_size_limit=4194304`.
  - Passive idle quiescence: once in-flight requests drop to 0 and stay 0 for 60s, execute ONE `PRAGMA shrink_memory` + `PRAGMA wal_checkpoint(PASSIVE)` and prune expired 1-min RPM/TPM entries (zero recurring poll timers).
- Zero-duplication catalog:
  - Single `ArcSwap<CatalogSnapshot>` shared by router and HTTP handlers: contiguous string arena + flat `Vec<ModelEntry>` + precomputed `CatalogIndex`. Stream `/v1/models` and `/v1beta/models` directly from `CatalogIndex` without intermediate `HashMap` or `serde_json::Value` trees.

## 5. SwiftPM macOS Specification (`macos/`)
- `swift-tools-version: 5.10`, platform `.macOS(.v14)`. NO Xcode project.
- STRICT Command-Line-Tools compatibility: Do NOT use `#Preview`, `@Entry`, `@Observable`, or any Swift macro plugins. Use `ObservableObject`, `@Published`, `@StateObject`, `@ObservedObject`, `NSWindow`, and `NSHostingController`.
- Targets:
  1. `LapwingClient` (library): Unix socket client for `control.sock`, HTTP client reading `admin.token`, shared `Codable` models, and `L10n` helper reading only the active locale JSON from `Contents/Resources/locales/<lang>.json` (copy pruned 13-locale JSONs from `web/src/i18n/locales/` + `cmd/desktop/locales.json` so zero strings are re-translated).
  2. `OpenLapwingTray` (`Contents/MacOS/OpenLapwing`): Pure AppKit ONLY (zero `import SwiftUI` or `WebKit`). `LSUIElement = true`. Fixed-width template `NSStatusItem` (check `statusItem.button?.window?.frame.origin.y >= 0` for macOS 26/27 Tahoe ControlCenter visibility), `NSMenuDelegate.menuWillOpen` lazy status refresh, ensures `lapwingd` is running, copies `http://127.0.0.1:<port>`, spawns `Contents/Helpers/OpenLapwingUI` on "Open Dashboard", clean quit + `SMAppService` Launch-at-Login toggle.
  3. `OpenLapwingUI` (`Contents/Helpers/OpenLapwingUI`): Ephemeral SwiftUI `NavigationSplitView` with 6 tabs: Overview, Providers, Models (native `Table` backed by `/api/models?offset=&limit=100`), Routes (nested chains + cycle errors), Logs (paginated + TTFT/TPS/attempts), Settings (port/proxy/retention/language/encrypted `.lapwing-backup` import-export). `applicationShouldTerminateAfterLastWindowClosed` MUST return `true`.
- Packaging script `scripts/bundle_rust_swift_app.sh`:
  - Builds `lapwingd`, `OpenLapwingTray`, and `OpenLapwingUI` in release mode.
  - Stages every binary to `<dest>.new` and swaps via atomic `mv -f` (fresh inode to avoid macOS AMFI SIGKILL exit 137), writes `Info.plist` (`LSUIElement=true`), copies pruned 13-locale JSONs, ad-hoc signs with `codesign --force --sign - --deep`, and verifies with `codesign --verify --deep --strict`.

## 6. Ordered Milestones & Gates
Record exact command outputs in `GOAL_CHECKLIST.md` after each milestone:
- **M0 (Preflight & Golden Contract Oracle):** Verify `rustc`, `cargo`, `swift`, Go. Create branch `feat/rust-swiftui-v2` and `GOAL_CHECKLIST.md`. Build `scripts/contract_oracle/` + `scripts/verify_contracts.sh` seeding an isolated 17-provider / 3,652-model / 25-route (incl. 3-level nested) / 2,500-request / 1,000-signature fixture + Go-generated `.lapwing-backup`, testing all 4 protocols, `thoughtSignature`, nested routes, `/v1/models` + `/v1beta/models`, 429 failover + 1-row logging, SSRF blocking, header sanitization, and DNS-rebinding `Host` rejection. Gate: `scripts/verify_contracts.sh --target go` = 100% pass.
- **M1 (Rust Core, SQLite WAL & Backup Parity):** Scaffold `rust/`, storage/SQLite split pool, `CatalogSnapshot`, `flock`, `control.sock`, `ListenOrReclaim`, `.lapwing-backup` crypto. Gate: `cargo test` passes bidirectional Go<->Rust backup decrypt + opening Go-created WAL `gateway.db` in place.
- **M2 (Rust Admin API, Streaming Catalog & Security):** Implement `axum` server, DNS-rebinding/token middleware, streaming `/v1/models` + `/v1beta/models`, paginated `/api/models`, `/api/config`, `/api/routes`, `/api/stats`, `/api/chart`, `/api/logs`, `/api/backup/*`. Gate: `cargo test` passes 403 DNS-rebinding tests, 400 route-cycle test, and golden catalog parity.
- **M3 (Router, Metrics & OpenAI/Anthropic Adapters):** Port router, metrics batch writer, SSRF/header guards, OpenAI Chat/Responses, Anthropic Messages. Gate: Contract oracle passes 100% of OpenAI, Anthropic, router, and failover vectors.
- **M4 (Gemini/Vertex & `thoughtSignature` P0 Parity):** Port Gemini/Vertex adapters + 256-entry SQLite-backed signature LRU (0 boot preload). Gate: 300-turn eviction+restart replay test passes AND `scripts/verify_contracts.sh --target rust` = 100% pass.
- **M5 (SwiftPM Pure-AppKit Tray + `LapwingClient`):** Scaffold `macos/Package.swift`, `LapwingClient`, `OpenLapwingTray`. Gate: `swift build -c release` succeeds via CLT alone; `otool -L` proves zero `SwiftUI`/`WebKit` linkage in `OpenLapwingTray`.
- **M6 (Ephemeral SwiftUI 6-Tab Dashboard + `.app`):** Implement `OpenLapwingUI` + `scripts/bundle_rust_swift_app.sh`. Gate: `codesign --verify --deep --strict dist/OpenLapwing.app` exits 0; isolated temp launch works cleanly.
- **M7 (RAM Benchmark Harness & Final Proof):** Implement `scripts/bench_ram.sh` (N=5 runs on seeded 17-provider/3,652-model fixture + stub SSE upstream on `:18500`, external `footprint -p <pid> -f bytes` without forking from inside the target, `/usr/bin/time -l`, cold 0/10/60s, 60s load, +60s decay, plus tray before/after opening and closing `OpenLapwingUI`, plus `pgrep -fl com.apple.WebKit`). Gate: `lapwingd` median <= 10 MB (`x86_64`) / <= 12 MB (`arm64`) with decay within +3 MB; `lapwingd` + `OpenLapwingTray` tray-idle <= 25 MB (`x86_64`) / <= 28 MB (`arm64`) after UI open/close; 0 OpenLapwing WebKit XPC helpers; `scripts/verify_contracts.sh --target rust` = 100% pass.
