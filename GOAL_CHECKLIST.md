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

- [ ] **M0 — Preflight & Golden Contract Oracle.** Verify rustc/cargo/swift/Go;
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

Verbatim gate output: pending — appended below after the first 100% run.

Pre-existing Go bugs / TODOs found by M0: pending oracle probes.

Commit(s): pending.
