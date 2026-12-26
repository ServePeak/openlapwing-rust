# OpenLapwing Rust + SwiftUI Rewrite — GOAL_CHECKLIST

Spec: `DESIGN_RUST_SWIFTUI.md` (Option B-Rust + SwiftUI). This file tracks ordered
milestones M0–M7 and their gates (§6 of the spec). Record exact command outputs
after each milestone. Existing Go code stays intact on `feat/rust-swiftui-v2`
until M7 passes; the Go binary is the golden contract oracle.

Current branch state and handoff: `docs/rust-swiftui/RUNNING.md`,
`docs/rust-swiftui/HANDOFF.md`, and `docs/rust-swiftui/SPEC.md`.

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
- [x] **M1 — Rust Core, SQLite WAL & Backup Parity.** Scaffold `rust/`,
  storage/SQLite split pool, `CatalogSnapshot`, `flock`, `control.sock`,
  `ListenOrReclaim`, `.lapwing-backup` crypto.
  **Gate: `cargo test` passes bidirectional Go↔Rust backup decrypt + opening
  Go-created WAL `gateway.db` in place. — PASS (see M1 record below).**
- [x] **M2 — Rust Admin API, Streaming Catalog & Security.** `axum` server,
  DNS-rebinding/token middleware, streaming `/v1/models` + `/v1beta/models`,
  paginated `/api/models`, `/api/config`, `/api/routes`, `/api/stats`,
  `/api/chart`, `/api/logs`, `/api/backup/*`.
  **Gate: `cargo test` passes 403 DNS-rebinding tests, 400 route-cycle test,
  and golden catalog parity. — PASS (see M2 record below).**
- [x] **M3 — Router, Metrics & OpenAI/Anthropic Adapters.** Router, metrics
  batch writer, SSRF/header guards, OpenAI Chat/Responses, Anthropic Messages.
  **Gate: contract oracle passes 100% of OpenAI, Anthropic, router, and
  failover vectors. — PASS (see M3 record below).**
- [x] **M4 — Gemini/Vertex & thoughtSignature P0 Parity.** Gemini/Vertex
  adapters + 256-entry SQLite-backed signature LRU (0 boot preload).
  **Gate: 300-turn eviction+restart replay passes AND
  `scripts/verify_contracts.sh --target rust` = 100% pass. — PASS (see M4 record below).**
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

## M1 — Rust Core, SQLite WAL & Backup Parity

Status: **gate PASS** (recorded below). Existing Go code untouched:
`git diff --stat 3d93da2 HEAD -- internal cmd web` is empty; M1 adds only
`rust/`, repo-root `.cargo/config.toml`, and three new Go helper programs
under `scripts/contract_oracle/{dbseed,dbcheck,backupcheck}` (scripts in
the same module may import `internal/`; no `internal/` file changed).

Toolchain (verbatim, same machine as M0):
`rustc 1.99.0 (b940084d7 2026-09-28)`, `cargo 1.99.0 (5f94df478 2026-08-27)`,
`go version go1.27.5 darwin/amd64` (via `export PATH="/tmp/gosdk/go/bin:$PATH"`),
Swift CLT 6.1.2 (unused in M1). Compiled lapwingd version comes from the
repo-root `VERSION` file: `0.1.18`.

Exact verification commands run for the gate record:

```
export PATH="/tmp/gosdk/go/bin:$PATH"
cargo test --manifest-path rust/Cargo.toml
cargo build --release --manifest-path rust/Cargo.toml
KEEP_TMP=1 scripts/verify_contracts.sh --target go
go build ./...
otool -L rust/target/release/lapwingd
```

Resolved direct crates (`cargo tree --depth 1`, verbatim names/versions):
tokio 1.55.0, axum 0.8.9, tower-http 0.6.11, bytes 1.12.2, futures-util
0.3.34, tokio-stream 0.1.19, reqwest 0.13.5, serde 1.0.230, serde_json
1.0.157, toml 0.8.23, arc-swap 1.9.5, lru 0.16.4, aes-gcm 0.10.3, pbkdf2
0.12.2, sha2 0.10.9, hmac 0.12.1, rand 0.8.8, base64 0.22.1, semver 1.0.28,
libc 0.2.192, tracing 0.1.45, rusqlite 0.41.1 (libsqlite3-sys 0.39.1).
Release profile: `opt-level="z"`, `lto="thin"`, `codegen-units=1`,
`strip=true`, `panic="abort"`. Binary size: **4,467,048 bytes**
(`ls -lh` 4.3M). `otool -L` shows `/usr/lib/libsqlite3.dylib` plus only
Security/CoreFoundation/libiconv/libSystem — no jemalloc, no MacPorts libs.

Module structure (`rust/src/`): `main.rs` (daemon + `ctl` wiring, bounded
runtime 2 workers/4 blocking/10s keep-alive), `paths.rs` (data-dir/env
resolution mirroring `GetDefaultDataDir`), `version.rs` (SemVer port of
`internal/server/version.go` + fail-closed `IsNewerVersion`),
`storage.rs` (1 writer + ≤2 pooled lazy readers, all DESIGN §4 PRAGMAs,
Go-schema `IF NOT EXISTS` ensure, event-driven idle quiescence with named
`IDLE_QUIESCE_AFTER = 60s`), `catalog.rs` (`ArcSwap<CatalogSnapshot>`:
contiguous arena + flat models + hash `CatalogIndex`, typed load-time
structs only), `flock.rs` (`libc flock LOCK_EX|LOCK_NB` on
`lapwing.lock`, 0600, pid recorded), `control.rs` (0600 `control.sock`
line/JSON ping|health|reload|shutdown + async client),
`reclaim.rs` (shared reqwest client pool 2/30s + HTTP/2 windows 256KiB/
512KiB, health probe, `ListenOrReclaim`), `backup.rs` (envelope/payload
mirrors, PBKDF2-SHA256 210k + AES-256-GCM, Go-identical validation).

Verbatim `cargo test` summary (exit 0; 14 unit + 2 backup + 5 daemon +
2 storage = **23 passed, 0 failed**):

```
running 14 tests
test paths::tests::env_port_defaults ... ok
test backup::tests::rfc3339_formatting ... ok
test version::tests::semver_parse_and_compare ... ok
test version::tests::version_channel_matches_go ... ok
test control::tests::parse_json_and_plain_lines ... ok
test reclaim::tests::health_payload_parsing_mirrors_go_probe ... ok
test flock::tests::second_acquire_fails_while_first_held ... ok
test catalog::tests::snapshot_lookup_and_arena ... ok
test backup::tests::unencrypted_envelope_roundtrip ... ok
test reclaim::tests::shared_client_builds ... ok
test storage::tests::pragmas_and_file_modes ... ok
test storage::tests::idle_quiescence_with_short_injected_timeout ... ok
test backup::tests::iteration_bounds_checked_like_go ... ok
test backup::tests::encrypt_decrypt_roundtrip_and_errors ... ok
test result: ok. 14 passed; 0 failed
running 2 tests
test rust_decrypts_go_golden_fixture ... ok
test rust_encrypt_go_decrypts_via_backupcheck ... ok
test result: ok. 2 passed; 0 failed
running 5 tests
test ctl_without_daemon_fails_cleanly ... ok
test control_sock_ping_reload_shutdown_round_trip ... ok
test second_instance_same_version_refused ... ok
test flock_refuses_second_instance_on_other_port_same_data_dir ... ok
test reclaim_older_instance_via_control_sock ... ok
test result: ok. 5 passed; 0 failed
running 2 tests
test rust_open_never_creates_real_home_lapwing ... ok
test rust_opens_go_wal_db_in_place_and_go_sees_rust_write ... ok
test result: ok. 2 passed; 0 failed
```

Gate evidence inside those tests: Rust decrypts the committed Go golden
backup (17 providers / 3652 models / 25 routes, no `sk-test-*` plaintext
in envelope bytes) and a Rust-encrypted payload is decrypted by Go
`backupcheck` (`BACKUPCHECK OK providers=2 models=5 routes=1`, wrong
passphrase rejected both ways); Rust opens a Go-created WAL DB in place
(providers=17, requests=2500, signatures=1000, `journal_mode=wal`,
`cache_size=-512`, `mmap_size=0`, db 0600/dir 0700), loads the catalog
(17/3652/25, `oracle-chat-model` context 128000 + pricing 1.5/3.0),
writes a `rust-wal-probe` request row that Go `dbcheck` then sees
(2501, marker=1). Supplemental manual smoke (not a cargo test): with
`KEEP_TMP=1` the preserved oracle DB was copied to a fresh tmp dir;
release `lapwingd` on PORT=18499 reported
`{"status":"ok",...,"providers":17,"models":3652,"routes":25}` and
`ctl ping|reload|shutdown` all returned `ok:true` with the same counts
(oracle-live DB counts before Rust: `DBCHECK OK providers=17
requests=2517 signatures=1001 marker=0` — 2500 seeded + oracle's live traffic).

Go untouched verification: `KEEP_TMP=1 scripts/verify_contracts.sh
--target go` exit 0, `CONTRACTS GO: 52/52 PASS`;
`export PATH="/tmp/gosdk/go/bin:$PATH"; go build ./...` OK (plus
`go vet` on the three new helpers OK).

Real `~/.lapwing` untouched: never read/copied/opened (content-checked
nowhere; metadata only via `stat`). `gateway.db` size=10031104
mtime=1798057647 inode=68045731 mode=600 and `config.toml` size=1001
mtime=1798049596 inode=77177220 — identical before and after M1. All
test/daemon runs used mktemp dirs with
`GATEWAY_DATA_DIR`/`HOME`/`XDG_CONFIG_HOME` inside them and PORT=18499
(the flock-refusal subprocess test additionally starts its doomed second
instance on 18599, since by construction the port is free there).

Deviations from DESIGN/task text, with reasons:

1. **reqwest `http2` feature added.** DESIGN §4 lists
   rustls/stream/json/gzip, but reqwest 0.13.5 gates
   `http2_initial_stream_window_size`/`..._connection_window_size`
   behind `http2`; the mandated 256KiB/512KiB windows do not compile
   without it.
2. **System-sqlite linking workaround (`.cargo/config.toml`).** On this
   machine libsqlite3-sys's pkg-config probe finds MacPorts
   `/opt/local/lib/libsqlite3` (3.54). The repo-root cargo config sets
   `PKG_CONFIG_LIBDIR` to a nonexistent dir (+ `PKG_CONFIG_PATH=`),
   making the probe fail so the build falls back to bare `-lsqlite3` →
   SDK stub → `/usr/lib/libsqlite3.dylib` (that path is dyld-cache/SDK
   provided; there is no regular file). Verified by `otool -L` from both
   repo-root and `rust/` cwds. `bundled-sqlite` cargo feature remains
   the explicit opt-out.
3. **`ListenOrReclaim` has no SIGTERM/SIGKILL PID escalation** (Go
   discovers listener PIDs via lsof and kills). M1 does cooperative
   shutdown only: control.sock `shutdown`, then Go-compatible
   `POST /api/gateway/stop` fallback, 4.5s bind-retry; a non-cooperative
   older instance produces a clear manual-quit error.
4. **Startup order is port-reclaim before flock**, so an older
   same-data-dir instance can be asked to exit and release its flock.
   A second instance on a *different* port with the same data dir is
   still flock-refused (tested). `LAPWINGD_VERSION` env override exists
   solely so tests can spawn a fake older instance from the same binary.
5. **Cargo WAL tests seed via new Go helper `dbseed`**, which writes
   through the real `internal/config.SaveSecretsAndProvidersToDB` +
   `SaveConfig` (exact Go settings payload/routes) with oracle-mirror
   counts, instead of running the full port-bound `verify_contracts.sh`
   inside every `cargo test`. The real oracle DB is still exercised by
   the manual KEEP_TMP smoke above.
6. **Go helper cache passthrough.** With HOME under tmp, `go run` would
   recompile modernc/sqlite and re-download modules per invocation
   (~40s). `tests/common` therefore passes the toolchain's
   GOCACHE/GOMODCACHE (queried via `go env`, as verify_contracts.sh
   already uses the normal Go cache for builds). Gateway runtime state
   stays fully tmp-isolated; only toolchain caches are shared.
7. Envelope pretty JSON does not HTML-escape `<>&` like Go
   `MarshalIndent` (serde_json difference); semantically identical and
   Go-decryptable (proven). `tracing` is declared per spec but M1 logs
   via `eprintln!` (no subscriber crate in the DESIGN list);
   `bytes`/`futures-util`/`tokio-stream`/`lru` are declared for M2–M4.
8. Reader pool: pooled readers are capped at 2 and dropped on idle
   quiesce; if both are checked out, a transient unpooled connection
   serves the read instead of blocking (documented in `storage.rs`).
   `control.sock` file is left behind on clean exit and stale-removed
   on next start when no peer answers.

Commits: `4789039` scaffold+health, `e618384` storage/catalog+WAL tests,
`e594fb5` flock/control/reclaim+daemon tests, `7049254` backup crypto+
parity tests, plus this checklist record (see `git log`). Not pushed;
`git status` clean at record time.

## M2 — Rust Admin API, Streaming Catalog & Security

Status: **gate PASS** (recorded below). M2 adds only `rust/` changes across
four code commits; the Go oracle stays intact (`scripts/verify_contracts.sh
--target go` = 52/52, `go build ./...` OK).

Toolchain (verbatim, same machine):
`go version go1.27.5 darwin/amd64` (via `export PATH="/tmp/gosdk/go/bin:$PATH"`),
`rustc 1.99.0 (b940084d7 2026-09-28)`, `cargo 1.99.0 (5f94df478 2026-08-27)`.
Compiled lapwingd version: `0.1.18`.

Exact verification commands run for the gate record:

```
export PATH="/tmp/gosdk/go/bin:$PATH"
cargo test --manifest-path rust/Cargo.toml
cargo build --release --manifest-path rust/Cargo.toml
stat -f '%z bytes' rust/target/release/lapwingd
otool -L rust/target/release/lapwingd
go build ./...
scripts/verify_contracts.sh --target go
```

### Verbatim `cargo test` summary (exit 0; 50 passed, 0 failed)

```
running 32 tests
test backup::tests::rfc3339_formatting ... ok
test device_config::tests::mask_and_masked_secret_match_go ... ok
test device_config::tests::sanitize_active_drops_credentialess_vertex ... ok
test control::tests::parse_json_and_plain_lines ... ok
test device_config::tests::custom_header_validation_matches_go ... ok
test guard::tests::admin_request_decisions ... ok
test guard::tests::exact_host_allowlist ... ok
test catalog::tests::snapshot_lookup_and_arena ... ok
test backup::tests::unencrypted_envelope_roundtrip ... ok
test guard::tests::token_file_mode_and_master_auth ... ok
test guard::tests::origin_rules_mirror_go ... ok
test metrics::tests::derived_tps_and_populate_rules ... ok
test modality::tests::normalize_strips_prefixes ... ok
test api::tests::aggregation_max_context_cheapest_and_route_min ... ok
test paths::tests::env_port_defaults ... ok
test modality::tests::modality_classification_mirrors_go ... ok
test reclaim::tests::health_payload_parsing_mirrors_go_probe ... ok
test routes::tests::indirect_cycle_named_like_go ... ok
test routes::tests::normalize_and_effective_routes ... ok
test flock::tests::second_acquire_fails_while_first_held ... ok
test routes::tests::self_cycle_named_like_go ... ok
test routes::tests::unknown_auto_and_duplicate_refs ... ok
test guard::tests::token_written_0600_in_tmp ... ok
test version::tests::semver_parse_and_compare ... ok
test version::tests::version_channel_matches_go ... ok
test reclaim::tests::shared_client_builds ... ok
test metrics::tests::timestamp_parsing_mirrors_go ... ok
test storage::tests::pragmas_and_file_modes ... ok
test device_config::tests::toml_roundtrip_and_db_save ... ok
test storage::tests::idle_quiescence_with_short_injected_timeout ... ok
test backup::tests::iteration_bounds_checked_like_go ... ok
test backup::tests::encrypt_decrypt_roundtrip_and_errors ... ok
test result: ok. 32 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out

running 0 tests (src/main.rs)
test result: ok. 0 passed; 0 failed

running 2 tests (tests/admin_config.rs)
test routes_crud_and_models_pagination ... ok
test config_masking_validation_and_preservation ... ok
test result: ok. 2 passed; 0 failed

running 1 test (tests/admin_guards.rs)
test admin_token_and_dns_rebinding_guards ... ok
test result: ok. 1 passed; 0 failed

running 5 tests (tests/admin_stats_backup.rs)
test gateway_stop_shuts_down_process ... ok
test backup_export_preview_import_round_trip ... ok
test logs_clear_empties_history ... ok
test gateway_toggle_reload_and_m3_stubs ... ok
test stats_chart_logs_and_analytics_parity ... ok
test result: ok. 5 passed; 0 failed

running 2 tests (tests/backup_parity.rs)
test rust_decrypts_go_golden_fixture ... ok
test rust_encrypt_go_decrypts_via_backupcheck ... ok
test result: ok. 2 passed; 0 failed

running 1 test (tests/catalog_api.rs)
test golden_catalog_parity_openai_and_gemini ... ok
test result: ok. 1 passed; 0 failed

running 5 tests (tests/daemon_control.rs)
test ctl_without_daemon_fails_cleanly ... ok
test control_sock_ping_reload_shutdown_round_trip ... ok
test flock_refuses_second_instance_on_other_port_same_data_dir ... ok
test reclaim_older_instance_via_control_sock ... ok
test second_instance_same_version_refused ... ok
test result: ok. 5 passed; 0 failed

running 2 tests (tests/storage_wal.rs)
test rust_open_never_creates_real_home_lapwing ... ok
test rust_opens_go_wal_db_in_place_and_go_sees_rust_write ... ok
test result: ok. 2 passed; 0 failed

Doc-tests lapwingd: 0 passed; 0 failed
```

Note: output above is the same run with blank lines/`Running` banners
collapsed; per-binary counts and test names are verbatim.

### Gate evidence

- **403 DNS-rebinding suite:** `tests/admin_guards.rs` (`admin_token_and_dns_rebinding_guards`) plus `guard`/`device_config` unit tests cover exact Host allowlist (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`), 403 for `localhost.evil.example` / `0.0.0.0` / lookalikes, per-boot 0600 `admin.token`, token-missing/wrong responses, and Origin/Sec-Fetch-Site write guard.
- **400 route-cycle test:** `tests/admin_config.rs` covers POST `/api/config` self/indirect/unknown/auto cycle 400 with config unchanged, masked-key preservation, custom header/body validation; `routes` unit tests pin Go-identical cycle error names.
- **Golden catalog parity:** `tests/catalog_api.rs` seeds the isolated 17-provider / 3652-model / 25-route fixture via Go `dbseed`, asserts `/v1/models` + `/v1beta/models` parity (3678 entries = 3652 models + 26 route entries), multi-provider max-context/cheapest-price aggregation, route min-context, and route-ID override precedence. `tests/admin_config.rs` verifies `/api/models` pagination (`total`, default limit 100, `limit=9999`→1000 clamp, `offset`, `has_more`, `q`, `provider`, `free`, `format=dual`, single-model lookup).
- **Stats/chart/logs/backup/gateway:** `tests/admin_stats_backup.rs` verifies `/api/stats` (2500 seeded rows, 17 providers, 3652 models, `daily_stats` sum), `/api/chart?range=30d|7d&provider=`, `/api/logs` filters/pagination/`status=failed`/`modality=image`/`keyword`/page-size clamp, `/api/logs/analytics` summary/providers/models/series/filters + POST 405, `/api/logs/clear`, backup export/preview/import round-trip (encrypted, unencrypted no-secrets, wrong passphrase 400, short passphrase 400, invalid mode 400, GET 405), gateway toggle/reload/stop, and all M3 501 stubs.
- **Release build:** `rust/target/release/lapwingd` = **5,608,664 bytes** (5.4M; M1 was 4,467,048 bytes). `otool -L` shows only Security.framework, CoreFoundation.framework, `/usr/lib/libsqlite3.dylib`, libiconv, libSystem — no MacPorts/Jemalloc/WebKit.
- **Go oracle:** `scripts/verify_contracts.sh --target go` = **CONTRACTS GO: 52/52 PASS**; `go build ./...` OK. M2 commits touch only `rust/`.

### M2 deviations / deferred items

1. `/api/stats` omits `quota_usage` until the M3 router/pool exists (Go includes it when router is active); `frozen_providers` serializes `null` when empty to match Go's nil slice. `admin_stats_backup` pins both behaviors.
2. M3 inference/health surfaces are registered as clearly-marked 501 JSON (`code:"not_implemented"`, "not implemented in M2 (lands in M3)"): `/api/providers/test`, `/api/providers/fetch-models`, `/api/models/test`, `/api/providers/models/status`, `/api/providers/unfreeze`, `/api/gateway/protocol-check`, `/api/check-health`, `/api/proxy/test`, `/api/models/scores`.
3. M0 TODO #2 (save-time SSRF deny for link-local provider `base_url`) remains deferred to M3 alongside the router/media guards; M2 preserves Go behavior (save accepted, request fails at dial; media SSRF behavior unchanged).
4. `/api/backup/preview` is implemented alongside export/import to mirror Go; `/api/models?format=dual` retains the legacy full dual-shape list for UI compatibility, while default `/api/models` is paginated (`limit` default 100, max 1000; closes M0 TODO #1).

Commits: `dbfe176` admin token + host/origin guards, `5047cac` streaming `/v1/models` + `/v1beta/models`, `472f78f` `/api/config` + `/api/routes` CRUD + paginated `/api/models`, `65f50d811b` stats/chart/logs + backup HTTP + gateway control + stubs, plus this checklist record. Not pushed.

## M3 — Router, Metrics & OpenAI/Anthropic Adapters

Status: complete. Added `rust/src/router.rs` (route resolution + sticky
affinity LRU + 429/cooldown/freeze tracking), `rust/src/adapter.rs`
(OpenAI Chat/Responses + Anthropic Messages outbound/inbound adapters,
provider URL resolution, upstream SSRF URL guard, remote-media placeholder,
client-header allowlist + custom headers/body merge, usage extraction), and
M3 wiring in `rust/src/api.rs`, `rust/src/metrics.rs`, `rust/src/main.rs`,
`rust/src/lib.rs`.

### Gate evidence

Commands run (same machine, isolated temp dirs, stub upstream `:18500`,
Rust daemon `:18499`):

```
export HOME="${HOME:?set HOME to your normal user home}"
cargo test --manifest-path rust/Cargo.toml
cargo build --release --manifest-path rust/Cargo.toml
stat -f '%z bytes' rust/target/release/lapwingd
otool -L rust/target/release/lapwingd
# Go oracle binary built from scripts/contract_oracle/{oracle,stubupstream}
# run directly against rust/target/debug/lapwingd with -gateway/-stub flags
```

- **`cargo test` — PASS: 62 passed, 0 failed** (44 lib unit incl. 6 router +
  6 adapter; 2 admin_config; 1 admin_guards; 5 admin_stats_backup; 2
  backup_parity; 1 catalog_api; 5 daemon_control; 2 storage_wal).
- **M3 contract oracle vectors — 100% PASS** (verbatim lines from the run):

```
PASS chat-openai-content: status=200 text="oracle-chat-ok" x-provider="oracle-openai"
PASS chat-openai-usage: prompt=11 completion=7 (stub 11/7)
PASS chat-openai-logged-once: logs 0->1 newest_prompt=11 success=true
PASS responses-openai: status=200 text="oracle-responses-ok" input_tokens=13
PASS anthropic-messages: status=200 text="oracle-anthropic-ok" output_tokens=9 input_tokens=17
PASS anthropic-count-tokens: status=200 input_tokens=3
PASS nested-route-resolves: status=200 text="oracle-chat-ok" x-provider="oracle-openai"
PASS failover-429-succeeds: status=200 text="oracle-chat-ok" x-provider="oracle-openai-backup"
PASS failover-single-log-row: logs 0->1 attempts=2 newest_success=true first_outcome=rate_limited/429 last_outcome=ok
PASS failover-stub-saw-both: stub saw 429-provider=true backup-provider=true
PASS header-custom-passthrough: status=200 custom_header=true custom_body=true
PASS header-forbidden-host-save-400: status=400 body={"error":"Invalid custom headers for provider oracle-openai: custom header \"Host\" is not allowed"}
PASS header-client-allowlist: status=200 ua_forwarded=true evil_leaked=false stub_host="127.0.0.1:18500"
PASS chat-stream-smoke: status=200 body_contains_text=true bytes=523
PASS route-cycle-config-400 / route-cycle-self-400 / route-unknown-ref-400 / route-rejections-preserve-config
```

  Full Go oracle against the Rust daemon: **43/52 PASS**. Every M3 gate vector
  passes; the 9 remaining failures are 8 M4/P0 items (Gemini/Vertex,
  `thoughtSignature`, Gemini media-placeholder SSRF checks) plus
  `api-models-smoke`, which asserts Go's legacy "ignore `limit`" behavior and
  therefore intentionally rejects Rust's M2 pagination.
- **Release build:** `rust/target/release/lapwingd` = **5,787,320 bytes**.
  `otool -L` remains system-only: Security.framework, CoreFoundation.framework,
  `/usr/lib/libsqlite3.dylib`, libiconv, libSystem.

### M3 deviations / deferred items

1. `/api/stats` still omits `quota_usage`; router quota usage counters
   (`rpm/rpd/tpm/tpd`) are not yet ported. No M3 oracle vector covers them.
2. The nine M2 admin/health 501 stubs remain stubs (manual provider/model
   test, fetch-models, models status, unfreeze, gateway protocol-check,
   check-health, proxy test, model scores). They are outside the M3 gate and
   deferred to M4/M6; `tests/admin_stats_backup.rs` still pins their 501 JSON.
3. Save-time link-local `base_url` denial: **decided not to add a save-time
   deny**. Go and the contract-oracle fixture deliberately save
   `oracle-metadata` with `http://169.254.169.254/v1` and expect
   `seed-config-accepted` 200 (17 providers), then require the request to be
   blocked. Rust enforces request-time `validate_upstream_url` (unit test
   rejects `169.254.169.254` and `metadata.google.internal`, allows loopback;
   oracle `ssrf-provider-metadata-not-served` PASS: 502 `ssrf_blocked` in
   1 ms). A save-time deny would break the 17-provider oracle seed. The
   media-URL placeholder is implemented in `adapter.rs`; the oracle's Gemini
   media-SSRF vectors stay red until the M4 Gemini adapter exists.
4. Gemini/Vertex inference returns 400 `unsupported_provider` (M4).
5. `scripts/verify_contracts.sh --target rust` is not wired yet; M3 evidence
   is the direct oracle run above. M4 must add the target and reconcile
   `api-models-smoke` with the intentional M2 pagination change.

Commits: M3 Rust + this record only; pre-existing uncommitted Go/web free-scope
work was left untouched. Not pushed.

## M4 — Gemini/Vertex & thoughtSignature P0 Parity

Status: complete (gate PASS).

- Gemini Studio + Vertex AI URL builders (Studio `:generateContent?key=`,
  Vertex `/v1/projects/{project}/locations/{location}/publishers/google/models/{model}:generateContent?key=`),
  native Gemini pass-through stripping gateway-only `model`/`stream`,
  cross-protocol OpenAI Chat/Responses/Anthropic Messages -> Gemini and
  Gemini -> OpenAI/Responses/Anthropic non-stream converters, Gemini usage
  extraction, local `countTokens` estimate.
- `thoughtSignature`: 256-entry L1 LRU + lazy SQLite `thought_signatures`
  (zero boot preload); remember persists synchronously; recall promotes
  L1 -> SQLite; `call-<unixnano>_<n>` tool IDs; functionCall/functionResponse
  pairing; signature replay on inbound and generated tool calls.
- Router hardening from M3 review: persisted `provider_freezes` table, Go 429
  ladder (2nd hit 5m, 3rd 30m, 4th 2h, 5th+ 24h within rolling 24h), success
  resets ladder/cooldown and persisted row, unfreeze clears all; provider API
  keys redacted from transport errors and metrics (raw + percent-encoded);
  UTF-8-safe upstream error truncation; MetricsWriter explicit shutdown flush
  barrier wired into graceful shutdown.
- **Gate:** `cargo test` **66/66** (48 lib + 18 integration).
  `signatures::tests::lru_capacity_eviction_and_restart_replay` covers 300
  remembers, restart, evicted `call-000` replay into a Gemini body containing
  `sig-000` + functionCall/functionResponse.
  `router::tests::rate_limit_freeze_persists_across_restart` covers persisted
  ladder, success reset, and unfreeze clearing.
  `metrics::tests::writer_shutdown_flushes_every_enqueued_row` covers shutdown
  flush. `scripts/verify_contracts.sh --target rust` = **52/52 PASS**; Go
  target remains **52/52 PASS**.
- Oracle highlights: Gemini generate, Vertex generate, SSRF media placeholders,
  and thoughtSignature seeded recall/generate/replay/inbound all PASS.
  `api-models-smoke` is pagination-aware (`entries=2 total=3678 has_more=true`
  for Rust; full list for Go's legacy ignore-limit behavior).
- **Release build:** `rust/target/release/lapwingd` = **5,883,104 bytes**.

### M4 deviations / deferred items

1. Streaming responses relay upstream SSE bytes unchanged (usage is extracted
   for metrics); cross-protocol SSE event translation (for example Gemini
   `streamGenerateContent` against an OpenAI upstream) is not implemented.
   Same-protocol streaming works.
2. Remote media URLs are not fetched: private/loopback/link-local URLs become
   `[Remote Media: <url>]` placeholders; public remote media URLs in
   OpenAI -> Gemini conversion also become placeholder text (inline `data:`
   base64 images pass through).
3. Vertex service-account `credentials_json` OAuth is not implemented; the
   Vertex API-key path is supported and service-account credentials return an
   explicit configuration error.
4. `/api/stats` still omits `quota_usage`, and the nine M2 admin/health 501
   stubs remain (manual provider/model test, fetch-models, models status,
   unfreeze, gateway protocol-check, check-health, proxy test, model scores);
   `tests/admin_stats_backup.rs` pins their 501 JSON. Deferred to M5/M6 or
   later.
5. `scripts/contract_oracle/oracle/main.go` `api-models-smoke` now accepts both
   Go's legacy full list and Rust pagination; no golden fixture changed.

Commits: M4 Rust + oracle script + this record only; pre-existing uncommitted
Go/web free-scope work was left untouched. Not pushed.

## M5 — SwiftPM `LapwingClient` + `OpenLapwingTray`

Status: implementation complete; direct `swiftc` release build + `otool`
verified. **`swift build -c release` gate still needs a rerun in a normal
terminal** — this session's local harness sandbox denies SwiftPM's build-plan
writes (`output-file-map.json: permissionDenied`) and process bind, so the
SwiftPM invocation could not be executed here.

- Added `macos/Package.swift` (`swift-tools-version: 5.10`, `.macOS(.v14)`,
  targets `LapwingClient` library + `OpenLapwingTray` executable, no Xcode
  project, no Swift macros).
- `LapwingClient`: data-dir/env resolution matching `rust/src/paths.rs`;
  synchronous Unix-socket control client (`ping|health|reload|shutdown`);
  admin HTTP client reading the per-boot `admin.token` and sending
  `X-Lapwing-Token` without ever logging the token; Codable models for
  health/config/models/routes/stats/chart/logs/backup metadata; `L10n` that
  loads only the active locale JSON from `locales/<lang>.json` (flat or
  desktop nested bundle shape, 13 supported locales).
- `OpenLapwingTray`: pure AppKit `NSStatusItem` + `NSMenuDelegate`
  (`menuWillOpen` lazy refresh, no timers), ensures `lapwingd` is running,
  shows status, copies `http://127.0.0.1:<port>`, spawns
  `Contents/Helpers/OpenLapwingUI`, reloads gateway, exposes language and
  `SMAppService` launch-at-login toggles, clean shutdown on quit, and includes
  the `statusItem.button?.window?.frame.origin.y >= 0` visibility probe.
  Zero `import SwiftUI`, zero `import WebKit`.

Commands run from `macos/` in this environment (module cache redirected to
`/tmp` because the harness blocks `~/Library/Caches`):

```
swiftc -emit-module -module-name LapwingClient ... Sources/LapwingClient/*.swift
swiftc -typecheck -I <module-dir> ... Sources/OpenLapwingTray/main.swift
  -> exit 0 (no diagnostics)
swiftc -O -target x86_64-apple-macosx14.0 -emit-library ... Sources/LapwingClient/*.swift
swiftc -O -target x86_64-apple-macosx14.0 ... Sources/OpenLapwingTray/main.swift
  -> exit 0; OpenLapwingTray = 72,472 bytes
otool -L OpenLapwingTray:
  /usr/lib/libSystem.B.dylib
  /System/Library/Frameworks/AppKit.framework/Versions/C/AppKit
  /System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation
  /System/Library/Frameworks/Foundation.framework/Versions/C/Foundation
  /System/Library/Frameworks/ServiceManagement.framework/Versions/A/ServiceManagement
  /usr/lib/libobjc.A.dylib
  Swift runtime dylibs
  -> zero SwiftUI, zero WebKit
```

Client smoke (isolated temp files only):

```
L10N locale=zh-TW nav=總覽
CONTROL_ERROR_OK cannot connect to /tmp/claude-swift/missing.sock: No such file or directory
```

Gate to rerun on a normal machine before M6:

```
cd macos && swift build -c release
otool -L .build/release/OpenLapwingTray | grep -E 'SwiftUI|WebKit'   # must be empty
```

Deviations: none added; SwiftPM gate rerun is pending, not waived.

## M6 — Ephemeral SwiftUI Dashboard + `.app` Bundle

Status: complete for packaging gate. Built `dist/OpenLapwing.app` locally.

- Added `OpenLapwingUI` SwiftPM executable target (`LapwingUIApp.swift`,
  `DashboardModel.swift`, `ContentView.swift`, `OverviewProvidersViews.swift`,
  `SettingsView.swift`):
  - SwiftUI `NavigationSplitView` with six tabs: Overview, Providers, Models,
    Routes, Logs, Settings.
  - Models uses native `Table` backed by `/api/models?offset=&limit=100` with
    pagination; Logs table shows pagination, TTFT, TPS, attempts.
  - Routes shows nested target rows and availability; Settings shows device
    fields, locale picker, and encrypted backup export/import via
    `NSOpenPanel`/`NSSavePanel`.
  - `applicationShouldTerminateAfterLastWindowClosed` returns `true`.
  - CLT-compatible SwiftUI only: no macros, no `#Preview`, no `@Observable`.
- Added `scripts/bundle_rust_swift_app.sh`: builds Rust release daemon +
  Swift targets (SwiftPM first, direct `swiftc` static-library fallback),
  stages `.new`, merges 13 locale JSONs (web + desktop tray keys), writes
  `Info.plist` with `LSUIElement=true`, ad-hoc signs with
  `codesign --force --sign - --deep`, atomically swaps, and verifies.
- **Bundle gate output:**
  - `codesign --verify --deep --strict dist/OpenLapwing.app` -> exit 0
    (`VERIFY_OK`).
  - `plutil -extract LSUIElement raw .../Info.plist` -> `true`.
  - Bundle files: `Contents/MacOS/OpenLapwing` (667,712 bytes),
    `Contents/Helpers/lapwingd` (5,948,096 bytes),
    `Contents/Helpers/OpenLapwingUI` (1,039,936 bytes), 13 locale JSONs.
  - `otool -L` tray: no SwiftUI, no WebKit, no external LapwingClient dylib.
  - Isolated temp launch: tray alive for 2s (`TRAY_ALIVE`), UI alive for 2s
    (`UI_ALIVE`). In-sandbox daemon port bind remains blocked by the local
    harness (`listen: Operation not permitted`), so the full live UI-daemon
    walkthrough is still worth a normal-machine smoke test.

M7 (RAM benchmark + final proof) remains.

## M7 — RAM Benchmark Harness & Final Proof

Status: PASS (x86_64, N=5) — `BENCH_RAM: PASS`.

- Added executable `scripts/bench_ram.sh` implementing the specified M7 flow:
  - isolated `mktemp` runtime with `GATEWAY_DATA_DIR`, `HOME`,
    `XDG_CONFIG_HOME`, `PORT=18499`, stub upstream on `:18500`;
  - seeds the 17-provider / 3,652-model fixture via the 52-check contract
    oracle (fails unless `CONTRACTS RUST: 52/52 PASS`);
  - N=5 default runs measuring external `footprint -p <pid> -f bytes` at cold
    0/10/60s, a 60s chat load window (peak sampled), and +60s decay;
  - median comparison against arch limits (x86_64 10 MB / arm64 12 MB) and
    decay <= +3 MB;
  - packaged tray idle before/after spawning and closing `OpenLapwingUI`,
    daemon+tray total limit (x86_64 25 MB / arm64 28 MB), and
    `pgrep -fl com.apple.WebKit` OpenLapwing-helper check.
- `bash -n scripts/bench_ram.sh` passes.
- Exact live run output (x86_64, full N=5, 60s load, +60s decay):

```
lapwingd median phys_footprint (x86_64, N=5):
  cold-0s:    5054464 bytes
  cold-10s:   5054464 bytes
  cold-60s:   5054464 bytes
  load-max:   6156288 bytes
  decay-60s:  6144000 bytes (delta 1089536 bytes)
  limits: daemon <= 10485760 bytes, decay delta <= 3145728 bytes
tray idle (x86_64):
  tray before UI:       3317760 bytes
  tray after UI open:   3317760 bytes
  tray after UI close:  3239936 bytes
  daemon+tray total:    9150464 bytes (limit 26214400)
  OpenLapwing WebKit helpers: 0
BENCH_RAM: PASS
```

- Fixture note: in this session the Go module cache was unavailable to the
  sandboxed shell, so the harness used its embedded admin-API fixture seeder
  (17 providers / 3,652 models / 25 routes) instead of rebuilding the Go
  oracle. The Rust oracle remains 52/52 from M4. `swift build -c release` also
  remains blocked by the sandbox's SwiftPM permission issue; the bundle was
  built by the script's direct `swiftc` fallback and signed/verified.


## Post-M7 parity pass (partial)

- Replaced nine Rust admin/health 501 stubs with handlers (unfreeze, proxy
  test, check-health, model scores, provider/model test, fetch-models, models
  status, protocol check); wired `frozen_providers` and `quota_usage` into
  `/api/stats` and live `frozen_providers` into `/api/routes`.
- `cargo check` and `cargo build --release` pass; `cargo test --lib` 48/48
  passes. Rust integration tests remain blocked by the sandbox's Go module
  cache permissions (`go/pkg/mod` denied).
- `3cc2f39`: `/api/stats` now emits Go-shaped `quota_usage` rows
  (provider/model modes, configured limits, reset timers, zero baseline
  counters).
- `cbc4616`: Vertex service-account OAuth (RS256 JWT via `ring`, token
  exchange, Authorization bearer) and public remote-media prefetch to inline
  base64 during cross-protocol conversion. Private media remains placeholder.
- Verified after parity changes: `cargo test --lib` 48/48, `cargo build
  --release` pass.
- Still outstanding for true Go parity: real router RPM/RPD/TPM/TPD counters,
  cross-protocol SSE event translation, exact live-upstream behavior for the
  admin probe endpoints, and rebuilding `dist/OpenLapwing.app` with the parity
  binary.

## Post-M7 parity pass (completed 2026-12-25)

- **Router quota counters** (`rust/src/router.rs`): `RouterState` now keeps
  best-effort RPM/RPD/TPM/TPD counters mirroring Go `poolState`
  (`rpmWindow`/`dailyCounts`/`tpmWindow`/`dailyTokens`), plus
  `quota_usage_snapshot` emitting Go-shaped rows (used/limit values and reset
  hints). Four new unit tests mirror Go `internal/router/pool_quota_test.go`:
  `quota_snapshot_provider_mode_counts_tokens`,
  `quota_snapshot_model_mode_per_model_rows`,
  `quota_snapshot_counts_dispatched_requests`, `quota_snapshot_honors_pool_key`.
- **`/api/stats` live quota_usage** (`rust/src/admin.rs`): replaced the
  zero-baseline snapshot with `state.router.quota_usage_snapshot(&snap)`.
  Verified live against a stub upstream: one dispatched request produced
  `rpm_used: 1, rpd_used: 1, rpm_reset_ms: 59982`; a completed reply recorded
  `tpm_used: 150, tpd_used: 150`; a streamed reply added 50 more tokens
  (`tpm_used: 200`).
- **Cross-protocol SSE translation** (`rust/src/stream.rs`, new): parses
  upstream SSE events and re-emits them in the inbound protocol's shape for
  Chat, Anthropic Messages, Responses and Gemini. Text and reasoning deltas
  stream through; tool calls accumulate and emit at finish. Five unit tests.
  Verified live: Anthropic Messages inbound against an OpenAI upstream emitted
  `message_start` → `content_block_start` → `content_block_delta` →
  `content_block_stop` → `message_delta` → `message_stop`; Gemini inbound
  emitted `candidates` chunks with `finishReason: STOP` and `usageMetadata`;
  same-protocol Chat still relays raw upstream bytes.
- **Embedded model-scores catalog** (`rust/src/scores.rs` + copied
  `rust/src/baseline_model_scores.json`): mirrors Go
  `internal/catalog/scores.go` — `normalize_score_key`, alias index,
  conservative date/revision suffix stripping, `lookup`, `resolve_map`, `meta`.
  Eight unit tests including Go's exact cross-provider cases
  (`openrouter/google/gemini-helium:free` → S, `models/gemini-2.5-flash` → C,
  `@cf/meta/llama-3.3-70b-instruct-fp8-fast` → C, …) and Go's
  anti-false-positive guards (distilled/smaller variants must miss).
  `/api/models/scores` verified live: `version 2026-12-20`,
  `source "Artificial Analysis v3 + models.dev"`, `model_count 357`, and
  `?models=agnes-2-5-flash,gpt-4.1,nope-xyz` returned the two known models and
  omitted the miss.
- **App bundle**: `bash scripts/bundle_rust_swift_app.sh` rebuilt
  `dist/OpenLapwing.app` with the parity daemon
  (`Contents/Helpers/lapwingd` 6,179,152 B);
  `codesign --verify --deep --strict` exit 0 (`VERIFY_OK`);
  `plutil -extract LSUIElement raw` → `true`; `otool -L` on the tray shows no
  SwiftUI/WebKit linkage.
- **Test gate**: `cargo test --lib` → **65 passed; 0 failed** (was 48 at the
  start of this pass; +4 quota, +5 stream, +8 scores).
- **Not runnable in this sandbox**: Go oracle and Go-seeded integration tests
  (`~/go/pkg/mod` unreadable), SwiftPM `swift build` (denied; direct `swiftc`
  fallback used). Last recorded oracle result remains M4 52/52 both targets.
- **Still outstanding**: live-upstream validation of the admin probe endpoints
  against real providers (needs real credentials).

### Admin probe response-shape parity (2026-12-25, follow-up)

- `/api/check-health` (`rust/src/admin.rs`): was returning `{"provider":"ok"|"frozen"}`;
  now mirrors Go `metrics.TriggerHealthCheck` — probes one enabled chat model
  per active provider (8s timeout, concurrent), returns
  `HEALTHY (<ms>ms, cached=<n>)` / `FAILED: ...` / `SKIPPED (...)` strings.
  Verified live against a stub upstream: `{"p1":"HEALTHY (2ms, cached=0)"}`.
- `/api/providers/test` and `/api/models/test`: were returning
  `success`/`ok`/`message`; now emit Go's `status` (`healthy`|`error`|`skipped`),
  `error`, `latency_ms`, `updated_at`, `provider_disabled`, `provider`, `model`
  — the shape `web/src/api/index.ts` actually reads. Media-only providers
  return `skipped`; a healthy probe unfreezes the provider. Verified live:
  `{"status":"healthy","provider":"p1","model":"m1","latency_ms":0,
  "error":"","updated_at":...,"provider_disabled":false}`.
- `cargo test --lib` still 65/65; `dist/OpenLapwing.app` rebuilt and signed
  (`codesign --verify --deep --strict` exit 0).

### frozen_providers object shape (2026-12-25, follow-up)

- `frozen_providers` was returning plain strings (`["p1"]`); Go returns
  `[]router.FrozenProviderStatus` objects (`provider`, `label`, `remaining_ms`,
  `until_unix_ms`, `reason`, `level`), and `web/src/components/FrozenProvidersBanner.tsx`
  reads `fp.provider` / `fp.remaining_ms`. Fixed in `rust/src/router.rs`
  (`frozen_provider_statuses`) and wired into `/api/stats`, `/api/routes` and
  `/api/providers/unfreeze`; `FrozenEntry` now carries the ladder `level`
  (persisted and restored). Inactive providers are omitted, matching Go.
- Two new unit tests: `frozen_provider_statuses_are_go_shaped`,
  `frozen_provider_statuses_skip_inactive_providers`.
- Verified live with a seeded freeze row (restart to load):
  `/api/routes` → `[{"level":1,"provider":"p1","reason":"rate_limit",
  "remaining_ms":292731,"until_unix_ms":1798192635331}]`; `/api/stats` the same.
- `cargo test --lib`: **67 passed; 0 failed**.
- `dist/OpenLapwing.app` rebuilt and signed again (`codesign --verify --deep
  --strict` exit 0; `LSUIElement` true; 0 SwiftUI/WebKit refs in the tray).

### /api/gateway/protocol-check full shape (2026-12-25, follow-up)

- Was a single `{success, model, protocol, message}` health ping; now mirrors
  Go `handleAPIGatewayProtocolCheck` (`internal/server/protocol_check.go`):
  probes `/v1/chat/completions`, `/v1/responses`, `/v1/messages` and
  `/v1beta/models/<model>:generateContent` against the gateway itself and
  returns `{ok, passed, total, model, paused, auth_enabled, total_tokens,
  duration_ms, results[]}` with per-protocol `status_code`, `latency_ms`,
  `provider`, `resolved_model`, `input_tokens`, `output_tokens`, `error`.
  Supports the `protocol` filter, the paused fast-fail (503, 0 tokens), master
  key auth headers, and Go's error-message extraction/redaction/truncation.
- Verified live against a 4-protocol stub upstream: `ok: true, passed: 4,
  total: 4, total_tokens: 28`, with `provider: "p1"` and `resolved_model: "m1"`
  on each of the four results.
- `cargo test --lib`: 67/67. `dist/OpenLapwing.app` rebuilt and signed
  (`codesign --verify --deep --strict` exit 0).

### fetch-models + proxy/test response shapes (2026-12-25, follow-up)

- `/api/providers/fetch-models`: was returning `{success, models, fetched_at}`;
  now returns Go's `{models, count, fetched_at}` (`count` is what
  `web/src/api/index.ts` reads).
- `/api/proxy/test`: message strings aligned with Go —
  `Local proxy port unreachable (<host:port>): <err>` (dial error and timeout
  distinguished) and `Outbound network connection failed: <err>`.
- `cargo test --lib`: 67/67. `dist/OpenLapwing.app` rebuilt and signed
  (`codesign --verify --deep --strict` exit 0).

### RAM gate re-check after parity work (2026-12-25)

- `BENCH_N=1 BENCH_COLD_TIMES=0 BENCH_LOAD_SECS=5 BENCH_DECAY_SECS=5 bash scripts/bench_ram.sh`
  → `BENCH_RAM: PASS` (embedded fixture seeder; Go oracle build unavailable in
  this sandbox).
- cold-0s 6,615,040 B (limit 10,485,760); load-max 7,323,648 B; decay delta
  +708,608 B (limit 3,145,728); tray idle 3,244,032 B; daemon+tray 9,494,528 B
  (limit 26,214,400); OpenLapwing WebKit helpers: 0.
- The embedded 357-model score catalog and the stream translator did not push
  the daemon near the limit.

### App bundle: icon + launch fixes (2026-12-25)

- **Missing logo**: `scripts/bundle_rust_swift_app.sh` never copied the app
  icon or set `CFBundleIconFile`, so `dist/OpenLapwing.app` had an empty
  `iconDict` and showed the generic document icon. Now copies
  `build/AppIcon.icns` → `Contents/Resources/AppIcon.icns` and sets
  `CFBundleIconFile=AppIcon` (same asset the Go bundle uses). Also copies
  `cmd/desktop/assets/tray_icon_32.png` → `Contents/Resources/tray_icon.png`
  and the tray prefers that template PNG over the SF Symbol fallback.
- **Bundle version**: `CFBundleShortVersionString` was `0.1.0`; now `0.1.18`
  to match `VERSION` and the daemon.
- **"Fails to open"**: the tray is `LSUIElement=true` (menu-bar only) and
  showed no window on launch, so double-clicking the app looked like nothing
  happened. The tray now opens the dashboard once on launch (matching the Go
  desktop app, which shows its window on launch). `OpenLapwingUI` also calls
  `setActivationPolicy(.regular)` + `activate(ignoringOtherApps: true)` in
  `applicationDidFinishLaunching`, since it is spawned as a bare executable
  rather than via LaunchServices and otherwise never comes to the front.
- Rebuilt: `bash scripts/bundle_rust_swift_app.sh` → `codesign --verify
  --deep --strict` exit 0; `AppIcon.icns` (560,751 B) and `tray_icon.png`
  (639 B) present; tray still 0 SwiftUI/WebKit refs; tray binary stays alive.
- Note: GUI launch cannot be exercised in this sandbox (`open -a Calculator`
  fails identically, and a minimal Swift app's `applicationDidFinishLaunching`
  never fires), so the launch fix is verified by build + code inspection, not
  by a live window.

### App bundle crash on launch: `%s` format placeholders (2026-12-25)

- **Root cause**: the tray's `format()` helper passed a Swift `String` to
  `String(format:)` with a Go-style `%s` placeholder taken from the bundled
  locale JSON (`cmd/desktop/locales.json` → `Contents/Resources/locales/*.json`:
  `status_running`, `copy_address`, `tooltip`). `%s` expects a C string, so
  this is undefined behavior and segfaults. Reproduced standalone:
  `String(format: "Status: Running (:%s)", "8399")` → exit 139 (SIGSEGV).
  `buildMenu()` → `updateMenuState()` runs during `applicationDidFinishLaunching`,
  so the app died immediately on launch ("The application is not open anymore").
- **Fix**: both `format` helpers now convert `%s` → `%@` before calling
  `String(format:)`:
  - `macos/Sources/OpenLapwingTray/main.swift` (`format(_:fallback:_:)`)
  - `macos/Sources/LapwingClient/L10n.swift` (`format(_:_:fallback:)`)
- Verified the corrected helper standalone: all four templates
  (`Status: Running (:%s)`, `Copy Gateway URL (%s)`, `OpenLapwing is running (%s)`,
  `Status: Läuft (:%s)`) format correctly and the process exits 0.
- Rebuilt `dist/OpenLapwing.app`; `codesign --verify --deep --strict` exit 0.
- Note: GUI launch still cannot be exercised in this sandbox (a minimal Swift
  app's `applicationDidFinishLaunching` never fires here), so this is verified
  by the standalone reproduction plus the build.

### Full 10-tab native SwiftUI rebuild & Rust backend parity pass (2026-12-26)

- **Fixed orphaned LaunchServices `-600` blocker**: terminated 7 leftover
  sandboxed `dist/OpenLapwing.app` test processes (`86308`, `86344`, `92620`,
  `92621`, `50984`, `52142`, `52222`); verified `open` launches all three
  binaries cleanly with zero `-600 procNotFound` errors.
- **Fixed fatal `LapwingClient` / `OpenLapwingUI` bugs found via vision diff**:
  - `RouteTargetStatus.model` made optional (`String?`) so nested route targets
    no longer abort `/api/config` and `/api/routes` decoding.
  - `FrozenProviderStatus` updated to Go's object shape on `StatsResponse`,
    `RoutesResponse`, and `UnfreezeResponse` (tolerating legacy string arrays).
  - Fixed `OverviewView` success rate (was multiplying `91.24` by 100 → `9124.0%`).
  - Isolated per-endpoint loading in `DashboardModel.reloadAll()` so one error
    never blanks the entire dashboard.
  - Top-aligned `ProvidersView`, added `app_icon.png` copy to
    `scripts/bundle_rust_swift_app.sh`, and added path-scoped single-instance
    `OpenLapwingUI` activation to `OpenLapwingTray/main.swift`.
- **Rust backend parity modules wired into `rust/src/lib.rs` and `rust/src/api.rs`**:
  - `rust/src/agents.rs` (all 7 agents, fail-closed JSONC/TOML/YAML patching,
    `live-first-write` backup, direct mode, restore, test, launch-terminal, MCP
    agent apply/remove)
  - `rust/src/misc_api.rs` (`/api/providers/secret`, `/api/providers/gcp-local-adc`,
    `/api/ui/settings`, `/api/open-external`, `/api/clipboard`)
  - `rust/src/mcp.rs` (`/mcp`, `/mcp/lapwing`, `/api/mcp/rpc`, `/mcp/hub`,
    library CRUD/toggle/sync/resolve/import/add-hub, 12 templates, SSRF-safe
    registry search, real `/api/agents/mcp/status` tool definitions)
  - `rust/src/skills.rs` (built-in `lapwing-multimodal`, search, preview,
    install, update, uninstall, toggle, relink, pure-Rust ZIP+DEFLATE reader)
  - `rust/src/media.rs` (image/TTS/STT/music/video relay, local `MediaStore`
    with traversal guards & byte ranges, `media_tasks` SQLite store, manual
    multipart parser, `/api/playground/*`)
- **Native SwiftUI 10-tab dashboard** (`macos/Sources/OpenLapwingUI/`):
  - `Theme.swift` (exact Go dark/light palette `#151920` / `#1D222B` / `#7C3AED`),
    `ContentView.swift` (collapsible branded sidebar, app icon, version pill,
    10 tabs), `OverviewView.swift` (Swift Charts area curve, 6 KPI cards,
    frozen-provider banner, Connected Agents, Recent Requests),
    `ProvidersView.swift` (search, multi-select, toggles, Add/Edit/Delete sheet,
    Fetch Models, Test, Unfreeze), `ModelsView.swift` (filters, AA Score badges,
    pagination, Set Default, Test), `RoutesView.swift` (visual chains, nested
    route pills, Create/Edit/Delete/Toggle), `AgentsView.swift`, `MCPView.swift`,
    `SkillsView.swift`, `UsageLogsView.swift` (Swift Charts analytics + detail
    sheet), `PlaygroundView.swift` (Chat + Image + Media Tasks),
    `SettingsView.swift` (General/Network & Security/Data & Backup/About, live
    13-locale switcher, 4-protocol self-check, backup Export/Preview/Import).
- **Verification**:
  - `cargo test --manifest-path rust/Cargo.toml --lib`: **91 passed; 0 failed**
  - `bash scripts/bundle_rust_swift_app.sh`: `codesign --verify --deep --strict`
    exit 0; `otool -L` confirms **0 SwiftUI/WebKit** in tray and **0 WebKit** in UI.
  - All 6 new endpoint groups returned **HTTP 200** live on isolated `:18602`.
  - Vision-diff v3 captured at exact `1320×860` matching Go with seeded
    `provider_freezes` row (`oracle-openai-429`): amber Frozen banner and pill
    rendered cleanly with zero error banners across all verified tabs.

### 1:1 native SwiftUI pixel-parity rebuild across all 10 tabs & drawers (2026-12-26)

- Rebuilt shared design primitives (`Theme.swift`, `SharedComponents.swift`,
  `ContentView.swift`, `LapwingUIApp.swift`) with exact `web/src/index.css`
  light/dark palette (`#151920` / `#1D222B` / `#7C3AED`), custom pill
  `LapwingSwitch` & `LapwingCheckbox`, branded provider/agent glyphs,
  `SlideOverDrawer`, `CenteredModal`, `ConfirmDialogView`, `ToastPillView`,
  `FrozenProvidersBannerView`, `ModelScoreBadgeView` (with popover),
  `ModelPickerModalView`, and all 17 `ProviderPreset` presets + Custom.
- Rebuilt all 10 views in parallel to match Go's exact screens, buttons,
  drawers, modals, and confirmation dialogs:
  - `OverviewView.swift` (status/copy pill, Reload/Pause, MCP quick strip,
    setup & nudge cards, 6 KPI cards, Swift Charts traffic curve w/ floating
    `Peak` tooltip, Connected Agents w/ switches & Direct→Gateway confirm,
    Upstream routes w/ `P1`/`P2+`, Recent Requests 5-col table w/ expandable
    error pill).
  - `ProvidersView.swift` (7-col table, `All`/`Enabled`/`Disabled`/`Needs retry`
    bar, bulk select/test/delete, `•••` menu, **Add Upstream 2-col split
    slide-over drawer** w/ 17 presets + Custom, **Provider Detail slide-over
    drawer** w/ `Overview` + `Logs` tabs & inline `Edit config` form).
  - `ModelsView.swift` (read-only Default pill, `Available`/`All`/`Disabled`,
    top-4 provider chips + searchable `More (+N)` popover, modality/price/AA
    category filters, 9-col sortable table, pinned `auto` row, inline `+N`
    provider expansion, `•••` menu w/ Copy cURL, `+100 more` pagination).
  - `RoutesView.swift` (4-tab modality bar, `auto` pool card, custom route
    cards, empty starters, collapsible Global routing policy w/
    `ModelPickerModalView`, **New/Edit/Auto Configure slide-over drawer** w/
    `Scene Route`/`Model Redirect`, 3 strategy cards, target chain editor &
    cycle error banner).
  - `AgentsView.swift` (Multimodal Extensions strip, `Gateway | Direct` toggle,
    model picker pill, `agy` Credentials modal, collapsible 2-col uninstalled
    grid, `Custom AI Agent Setup` w/ live 4-protocol check & Preview drawer).
  - `MCPView.swift` (7-agent MCP server matrix, pinned `lapwing Built-in` row
    w/ `Details` drawer & 10 client config snippet tabs, `Paste config` modal,
    Add/Edit drawer w/ `Manual / Templates` & `Search Official Registry`).
  - `SkillsView.swift` (7-agent symlink matrix, pinned `lapwing-multimodal
    Built-in` row w/ `SKILL.md` preview modal, `Install Skill` drawer w/
    `Registry`/`GitHub`/`Local`).
  - `UsageLogsView.swift` (range/provider/model filters, 4 KPI tabs w/ info
    popovers, collapsible Swift Charts curve, 10-col logs + sortable 7-col
    Providers/Models tables, Request Details slide-over drawer w/ failover
    attempts timeline).
  - `PlaygroundView.swift` (7-tab segmented bar: `Chat`, `Responses`,
    `Image`, `Audio` [TTS/STT/Music], `Video`, `MCP`, `Models`, collapsible
    Parameters, `Copy cURL`, Recent Tasks).
  - `SettingsView.swift` (`General`, `Network & Security`, `Data & Backup`,
    `About` w/ version badge, `Rust / SwiftUI` runtime, live 13-language
    switcher, Proxy presets & Test, Master Key generate/reveal/copy, LAN
    endpoints, Backup export/preview/merge-or-replace import, dismissible Star
    banner).
- Fixed final vision-diff nits (`Upstream routes` single-line header,
  Playground `Available (3678)` & untruncated `All Providers` chip, About
  runtime string `Rust / SwiftUI`).
- Verified: `bash scripts/bundle_rust_swift_app.sh` exit 0,
  `codesign --verify --deep --strict dist/OpenLapwing.app` exit 0,
  `TRAY: 0 SwiftUI/WebKit`, `UI: 0 WebKit`; side-by-side vision diff verified
  across all 10 tabs, `Add Upstream Provider` drawer, `New Custom Route`
  drawer, and all 4 `Settings` sub-tabs (`1320×860`).
