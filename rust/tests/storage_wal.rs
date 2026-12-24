//! M1 gate: Rust opens a Go-created WAL gateway.db in place, reads the
//! Go-seeded counts, loads the CatalogSnapshot (17 / 3652 / 25 routes),
//! writes a probe row through the Rust writer, and Go re-opens the same
//! file and sees the probe. All paths under mktemp-style temp dirs.

mod common;

use std::path::Path;

use lapwingd::catalog;
use lapwingd::storage::StoragePool;

use common::{run_go_helper, seed_go_fixture, TempArea};

#[test]
fn rust_opens_go_wal_db_in_place_and_go_sees_rust_write() {
    let area = TempArea::new("wal");
    seed_go_fixture(&area);

    // The copied/seeded DB must be openable in place by Rust.
    let pool = StoragePool::open(&area.data).expect("rust opens Go-created db in place");
    assert_eq!(pool.provider_count().unwrap(), 17, "providers count via Rust reader");
    assert_eq!(pool.request_count().unwrap(), 2500, "requests count via Rust reader");
    assert_eq!(pool.table_count("thought_signatures").unwrap(), 1000);

    // PRAGMAs on the Go-created (WAL) file, via a Rust reader connection.
    let (jm, cache, mmap) = pool
        .with_reader(|c| {
            Ok((
                c.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?,
                c.query_row("PRAGMA cache_size", [], |r| r.get::<_, i64>(0))?,
                c.query_row("PRAGMA mmap_size", [], |r| r.get::<_, i64>(0))?,
            ))
        })
        .unwrap();
    assert_eq!(jm, "wal");
    assert_eq!(cache, -512);
    assert_eq!(mmap, 0);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(pool.db_path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "gateway.db mode after Rust open");
        let dir_mode = std::fs::metadata(&area.data).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "data dir mode");
    }

    // CatalogSnapshot from the same fixture DB + config.toml routes.
    let snap = catalog::load_from_pool(&pool, &area.data).expect("load catalog");
    assert_eq!(snap.provider_count(), 17);
    assert_eq!(snap.model_count(), 3652);
    assert_eq!(snap.route_count(), 25, "custom routes preserved from config.toml");
    assert_eq!(snap.effective_route_count(), 26, "25 custom + built-in auto");
    assert!(snap.has_route("oracle-nest-top"));
    assert!(snap.has_route("oracle-failover"));

    let m = snap.lookup_model("oracle-chat-model").expect("known model lookup");
    assert_eq!(m.context, Some(128000));
    assert_eq!(m.input_per_1m, Some(1.5));
    assert_eq!(m.output_per_1m, Some(3.0));
    let prov = snap.provider_of_model(m).expect("provider of model");
    assert_eq!(snap.provider_name(prov), "oracle-openai");
    assert_eq!(snap.arena_str(prov.base_url), "http://127.0.0.1:18500/v1");

    let gemini = snap.models_for_provider("oracle-gemini");
    assert_eq!(gemini.len(), 1);
    assert_eq!(snap.model_id(&gemini[0]), "gemini-oracle-flash");
    assert_eq!(gemini[0].context, Some(1048576));
    assert!(snap.lookup_model("definitely-not-a-model").is_none());

    // Write a probe row through the Rust writer, then drop the pool so the
    // WAL is checkpointed/visible to a fresh Go open of the same file.
    pool.with_writer(|c| {
        c.execute(
            "INSERT INTO requests (timestamp, date, hour, provider, model, success) \
             VALUES ('2026-12-24 00:00:00', '2026-12-24', '00:00', 'rust-wal-probe', 'rust-wal-probe-model', 1)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(pool.request_count().unwrap(), 2501);
    drop(pool);

    // Reopen with Go (modernc sqlite) and assert visibility of the Rust write.
    let db_arg = area.db_path().to_string_lossy().into_owned();
    let (_ok, out) = run_go_helper(
        &area,
        "dbcheck",
        &[
            "-db", &db_arg,
            "-expect-providers", "17",
            "-expect-requests", "2501",
            "-check-provider", "rust-wal-probe",
        ],
        true,
    );
    assert!(out.contains("DBCHECK OK"), "dbcheck output: {out}");
    assert!(out.contains("marker=1"), "dbcheck output: {out}");
}

#[test]
fn rust_open_never_creates_real_home_lapwing() {
    // Guard-rail documentation test: opening with an explicit tmp data dir
    // must not create ~/.lapwing under the (tmp) HOME used for the child
    // env the Go helpers receive. Rust itself only ever receives the tmp
    // path from TempArea, so assert the tmp HOME stays lapwing-free.
    let area = TempArea::new("nohome");
    let pool = StoragePool::open(&area.data).unwrap();
    let _ = pool.provider_count().unwrap();
    drop(pool);
    assert!(!Path::new(&area.home).join(".lapwing").exists());
}
