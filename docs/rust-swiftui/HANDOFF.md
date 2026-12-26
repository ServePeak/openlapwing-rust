# Rust + SwiftUI Branch Handoff

Branch: `feat/rust-swiftui-v2`
Handoff state: M0–M7 complete; post-M7 parity pass done (quota counters, cross-protocol SSE translation, embedded model-scores catalog, admin handlers, Vertex OAuth, public media prefetch). `dist/OpenLapwing.app` rebuilt and signed with the parity daemon. Remaining: live-upstream validation of the admin probe endpoints (needs real credentials).
Last updated: 2026-12-25

Read in this order:

1. `docs/rust-swiftui/HANDOFF.md` (this file) — how to resume safely.
2. `docs/rust-swiftui/RUNNING.md` — current status, deviations, next action.
3. `docs/rust-swiftui/SPEC.md` — operational requirements and gates.
4. `GOAL_CHECKLIST.md` — verbatim milestone evidence.
5. `DESIGN_RUST_SWIFTUI.md` — original design; superseded only where the
   checklist/running doc records a deviation.

## TL;DR

The Rust daemon is implemented through M4 and passes:

```text
cargo test --manifest-path rust/Cargo.toml --lib -> 65/65 passed
scripts/verify_contracts.sh --target rust         -> CONTRACTS RUST: 52/52 PASS (M4)
scripts/verify_contracts.sh --target go           -> CONTRACTS GO: 52/52 PASS (M4)
```

M0–M7 are implemented. `macos/` now also has the SwiftUI `OpenLapwingUI`
target, `scripts/bundle_rust_swift_app.sh` builds/signs `dist/OpenLapwing.app`,
and `scripts/bench_ram.sh` passed its x86_64 N=5 gate. The post-M7 parity pass
is complete; see `RUNNING.md` and the bottom of `GOAL_CHECKLIST.md`.

Note: the Go oracle and the Go-seeded integration tests could not run in the
latest session because the Go module cache is unreadable in that sandbox;
their last recorded result is the M4 52/52 run.

Latest commits:

```text
fb46eb9 fix(rust): await overflow metrics writes during shutdown
804e0c6 feat(rust): add M4 Gemini/Vertex parity and thoughtSignature cache
7e0e782 docs: clarify M3 save-time SSRF decision and request-time evidence
ae8d8f8 docs: record M3 router/adapters gate evidence in GOAL_CHECKLIST
f399e4b feat(rust): M3 router, metrics writer, and OpenAI/Anthropic adapters
```

## Environment

Reference machine/toolchain from M0 (CLT only, no Xcode):

```text
macOS x86_64
go version go1.27.5 darwin/amd64      # export PATH="/tmp/gosdk/go/bin:$PATH"
rustc 1.99.0
cargo 1.99.0
swift-driver 1.120.5 / Swift 6.1.2
python3 3.13.16 (not needed by the oracle)
node v24.21.0 at /opt/local/bin/node (only if touching web locale JSONs)
xcodebuild: NOT available — active developer dir is Command Line Tools
```

Set these before running commands:

```bash
export HOME="${HOME:?set HOME to your normal user home}"  # cargo/rustup/git need it
export PATH="/tmp/gosdk/go/bin:$PATH"
```

`scripts/verify_contracts.sh` overrides `HOME`, `GATEWAY_DATA_DIR`,
`XDG_CONFIG_HOME`, `GATEWAY_HOME`, and `PORT` only for its isolated runtime;
that override is intentional and must not leak real state into tests.

## Worktree warning: unrelated user changes

The branch worktree currently has **26 uncommitted paths that predate/are
unrelated to the Rust-SwiftUI work**:

- 7 Go paths under `internal/config`, `internal/router`, `internal/server`
  (including new `routes_free_test.go` files).
- 19 web paths under `web/` (models/routes UI, 13 locale JSONs, and
  `web/src/utils/modelFree.ts`).

Do not revert them, reformat them, or fold them into milestone commits unless
the user explicitly asks. Use path-scoped staging/review, for example:

```bash
git status --short
git add rust/ macos/ docs/rust-swiftui/ scripts/ GOAL_CHECKLIST.md
git diff --cached --stat
```

Never use `git add -A`, `git commit -a`, `git stash`, `git reset --hard`, or
`git checkout -- .` in this shared worktree. The previous session used a
selective commit helper that attributed individual lines; if your harness does
not have one, inspect `git diff -- <path>` before staging.

## Verification commands

Use isolated ports. The oracle refuses to run if a foreign process already
answers on `:18499` or `:18500`.

```bash
export HOME="${HOME:?set HOME to your normal user home}"
export PATH="/tmp/gosdk/go/bin:$PATH"

pkill -f 'rust/target/(debug|release)/lapwingd' 2>/dev/null || true

# Full Rust unit + integration suite. Integration tests need Go: they build
# the fixture helpers under scripts/contract_oracle/.
cargo test --manifest-path rust/Cargo.toml

# Release daemon.
cargo build --release --manifest-path rust/Cargo.toml
stat -f '%z bytes' rust/target/release/lapwingd
otool -L rust/target/release/lapwingd

# Full oracle against each gateway. `rust` rebuilds release, launches the
# stub on :18500, seeds the 17-provider/3652-model fixture, runs 52 checks.
bash scripts/verify_contracts.sh --target rust
bash scripts/verify_contracts.sh --target go

# Keep temp dirs/logs when debugging.
KEEP_TMP=1 bash scripts/verify_contracts.sh --target rust
```

Narrow checks while developing:

```bash
cargo test --manifest-path rust/Cargo.toml --lib
cargo test --manifest-path rust/Cargo.toml --lib metrics::tests
cargo test --manifest-path rust/Cargo.toml --test catalog_api
cargo test --manifest-path rust/Cargo.toml --test admin_guards
```

## Repo map for the rewrite

Rust daemon (`rust/`):

| File | Responsibility |
|---|---|
| `src/main.rs` | CLI (`lapwingd`, `lapwingd ctl <ping\|reload\|shutdown>`), runtime limits, startup order (listen/reclaim → flock → storage/catalog → HTTP + control + quiescence), graceful shutdown |
| `src/storage.rs` | SQLite split pool (1 writer + ≤2 readers), Go-compatible schema, WAL PRAGMAs, passive idle quiescence, `provider_freezes` table |
| `src/catalog.rs` | `ArcSwap<CatalogSnapshot>` string arena + flat model index; zero-duplication catalog |
| `src/api.rs` | axum app, guard middleware, streaming `/v1/models` + `/v1beta/models`, inference handlers (Chat/Responses/Messages/Gemini), paginated `/api/models`, `/api/config`, `/api/routes` |
| `src/admin.rs` | `/api/stats`, `/api/chart`, `/api/logs*`, backup HTTP, gateway reload/toggle/stop, 501 admin stubs |
| `src/adapter.rs` | protocol conversion, provider URL/auth, SSRF URL guard, media placeholders, header allowlist/custom merge, usage extraction, error classification/redaction |
| `src/router.rs` | affinity LRU, priority/round-robin/nested routes, vendor pins, 429 cooldown + persisted 24h freeze ladder, success reset |
| `src/metrics.rs` | request rows, failover attempts, TTFT/TPS/cache analytics, batched writer (512 channel + tracked overflow), shutdown flush |
| `src/signatures.rs` | 256-entry L1 `thoughtSignature` LRU + lazy SQLite persistence/replay |
| `src/device_config.rs` | `config.toml` device prefs + DB secrets, masking, custom header/body validation |
| `src/guard.rs` | per-boot 0600 `admin.token`, exact Host allowlist, Origin/Sec-Fetch-Site write guard |
| `src/control.rs` | `control.sock` line/JSON protocol: ping/health/reload/shutdown |
| `src/reclaim.rs` | `ListenOrReclaim` semver HTTP probe, shared upstream client |
| `src/backup.rs` | `.lapwing-backup` PBKDF2-SHA256 (210k) + AES-256-GCM |
| `src/flock.rs`, `paths.rs`, `version.rs`, `routes.rs`, `modality.rs` | lock, path/env resolution, version, route normalization/validation, modality helpers |

Integration tests: `rust/tests/{admin_config,admin_guards,admin_stats_backup,backup_parity,catalog_api,daemon_control,storage_wal}.rs`
plus shared helpers in `rust/tests/common/mod.rs`. The fixture is Go-seeded
via `scripts/contract_oracle/{dbseed,dbcheck,backupcheck}`; tests must keep
using temp dirs and fake keys.

Scripts:

- `scripts/verify_contracts.sh` — isolated oracle runner (`--target go|rust`).
- `scripts/contract_oracle/oracle` — 52 contract checks.
- `scripts/contract_oracle/stubupstream` — deterministic four-protocol fake upstream.
- `scripts/contract_oracle/fixtures/golden-backup.lapwing-backup` — Go-generated
  encrypted fixture; do not regenerate unless required.
- `scripts/contract_oracle/README.md` — fixture and coverage details.

`macos/` contains `Package.swift`, `LapwingClient`, `OpenLapwingTray`, and
`OpenLapwingUI`; `scripts/bundle_rust_swift_app.sh` packages the app bundle.

## M5 playbook

Work from `macos/` and keep the daemon/client contract explicit.

1. Create `macos/Package.swift`:
   - `swift-tools-version: 5.10`; `.macOS(.v14)`.
   - Targets: `LapwingClient` (library), `OpenLapwingTray` (executable).
   - Command Line Tools only: no macros, no `#Preview`, no `@Observable`,
     no Xcode project.
2. `LapwingClient`:
   - Unix socket client for `$DATA/control.sock` (line or JSON request;
     one response line per connection; commands `ping`, `health`, `reload`,
     `shutdown`).
   - HTTP admin client for `http://127.0.0.1:<port>/api/*`; read
     `admin.token` (mode 0600, regenerated every daemon boot) and send
     `X-Lapwing-Token`. Never log the token.
   - Codable models for health, providers/models, routes, stats/logs, and
     backup metadata.
   - `L10n` that loads only the active locale from
     `Contents/Resources/locales/<lang>.json`; locale sources are
     `web/src/i18n/locales/*.json` plus `cmd/desktop/locales.json`
     (copy/prune in M6 packaging).
3. `OpenLapwingTray`:
   - Pure AppKit `NSStatusItem` menu-bar host. **Zero `import SwiftUI` and
     zero `import WebKit` in this target.**
   - `LSUIElement=true` is applied by the bundle's `Info.plist` in M6.
   - Lazy refresh in `NSMenuDelegate.menuWillOpen`; no background polling
     timers, no `TimelineView`.
   - Ensure `lapwingd` is running; show health/status; copy
     `http://127.0.0.1:<port>`; spawn `Contents/Helpers/OpenLapwingUI` for
     "Open Dashboard"; clean quit; `SMAppService` launch-at-login toggle.
   - Check status-item visibility with
     `statusItem.button?.window?.frame.origin.y >= 0` (macOS 26/27 Tahoe
     Control Center behavior).
4. Gate:
   - `cd macos && swift build -c release` (CLT only) succeeds.
   - `otool -L .build/release/OpenLapwingTray` shows no SwiftUI or WebKit
     linkage (system AppKit/Foundation frameworks are fine).
   - Optionally launch the tray against an isolated `lapwingd` instance.
5. Record exact commands/output in a new M5 section of `GOAL_CHECKLIST.md`,
   then update `RUNNING.md` (state, HEAD, next action) and commit only the
   rewrite paths.

M6/M7 remain as defined in `SPEC.md` and `GOAL_CHECKLIST.md`.

## Known traps and decisions

- **Oracle ports are exclusive.** Kill stale `lapwingd` first; the script
  refuses to test a foreign process on `:18499`/`:18500`. Admin guard tests
  also assume the daemon is not left running on `PORT=18499`.
- **`HOME` matters.** Run cargo with your normal `HOME` exported; the oracle overrides
  `HOME` only after building, for the isolated runtime.
- **Do not read real user state.** Never inspect `~/.lapwing`, real
  `gateway.db`, or real API keys. All tests use `mktemp` + fake `sk-test-*`
  values.
- **M2 pagination vs Go legacy.** `/api/models` is intentionally paginated in
  Rust (`limit` default 100, max 1000). The oracle's `api-models-smoke`
  accepts Go's legacy full list and Rust's paginated result; do not "fix"
  Rust back to ignore `limit`.
- **M4 streaming/media deviations are recorded, not bugs to rediscover.**
  Streaming relays upstream SSE bytes unchanged; remote media URLs are
  placeholders and never fetched. See `RUNNING.md` and `GOAL_CHECKLIST.md` M4.
- **Metrics shutdown ordering.** `MetricsWriter` has a bounded 512-slot
  channel plus tracked overflow inserts; `shutdown()` flushes the channel,
  stops the writer task, then awaits overflow handles. Keep the 700-record
  regression test in `metrics::tests` passing.
- **Persisted freezes.** `provider_freezes` is an additive Go-compatible
  table. The Rust writer is the SQLite writer lock; do not bypass it.
- **Release profile matters.** `opt-level="z"`, thin LTO, codegen-units=1,
  strip, `panic="abort"`; do not add jemalloc or background poll timers.
- **Run one narrow check while iterating, then the full gate once.** The full
  Rust suite includes Go-built fixture helpers and is slower than the lib
  tests.

## Commit/docs protocol

- One milestone (or one focused review fix) per commit; update
  `GOAL_CHECKLIST.md` with exact gate output and `RUNNING.md` with current
  state.
- Do not mix the user's unrelated Go/web changes into rewrite commits.
- Prefer conventional subjects (`feat(rust): …`, `fix(rust): …`,
  `docs: …`). Keep the commit body factual.
- Do not push unless the user asks. The branch history is local.

## Definition of done for M5

- `macos/Package.swift` exists and builds with CLT only.
- `LapwingClient` can talk to a running isolated daemon over `control.sock`
  and `/api/*`, reads the per-boot admin token, and has locale loading.
- `OpenLapwingTray` is a pure-AppKit menu-bar target with the required menu
  actions; `otool -L` proves no SwiftUI/WebKit linkage.
- M5 gate output is recorded in `GOAL_CHECKLIST.md`; `RUNNING.md` points to M6.
