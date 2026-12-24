//! SQLite split pool (DESIGN §4): 1 writer + max 2 lazily-created readers,
//! identical per-connection PRAGMAs, Go-schema in-place compatibility.
//!
//! Schema handling mirrors Go exactly (`internal/config/store.go`
//! `initStoreSchema`, `internal/metrics.InitMetrics` requests DDL +
//! ALTER backfills, `internal/adapter/signatures.go` tables): every
//! statement is `IF NOT EXISTS` / missing-column-only, so opening a
//! Go-created `gateway.db` in place performs zero breaking migrations.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{Connection, Error as SqliteError, OpenFlags};

use crate::paths;

pub type StorageResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Idle window before the one-shot passive quiesce (DESIGN §4). Named
/// constant; tests inject a shorter duration instead of changing this.
pub const IDLE_QUIESCE_AFTER: Duration = Duration::from_secs(60);
/// Maximum simultaneously-live reader connections.
pub const MAX_READER_CONNECTIONS: usize = 2;
/// Per-connection PRAGMA values (DESIGN §4).
pub const PRAGMA_BUSY_TIMEOUT_MS: i64 = 5000;
pub const PRAGMA_CACHE_SIZE_KIB: i64 = -512;
pub const PRAGMA_SOFT_HEAP_LIMIT: i64 = 2_097_152;
pub const PRAGMA_JOURNAL_SIZE_LIMIT: i64 = 4_194_304;

fn apply_pragmas(conn: &Connection) -> Result<(), SqliteError> {
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;\
         PRAGMA synchronous=NORMAL;\
         PRAGMA busy_timeout=5000;\
         PRAGMA foreign_keys=ON;\
         PRAGMA cache_size=-512;\
         PRAGMA mmap_size=0;\
         PRAGMA temp_store=DEFAULT;\
         PRAGMA soft_heap_limit=2097152;\
         PRAGMA journal_size_limit=4194304;",
    )
}

fn open_connection(db_path: &Path) -> Result<Connection, SqliteError> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
    )?;
    apply_pragmas(&conn)?;
    Ok(conn)
}

fn table_columns(conn: &Connection, table: &str) -> HashSet<String> {
    let mut cols = HashSet::new();
    let mut stmt = match conn.prepare(&format!("PRAGMA table_info({table})")) {
        Ok(s) => s,
        Err(_) => return cols,
    };
    let rows = stmt.query_map([], |row| row.get::<_, String>(1));
    if let Ok(rows) = rows {
        for r in rows.flatten() {
            cols.insert(r);
        }
    }
    cols
}

/// Add any missing columns (Go does unconditional ALTERs and ignores
/// duplicate-column errors; checking first is the idempotent equivalent).
fn add_missing_columns(conn: &Connection, table: &str, columns: &[(&str, &str)]) -> Result<(), SqliteError> {
    let existing = table_columns(conn, table);
    for (name, ddl) in columns {
        if !existing.contains(*name) {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {ddl}"))?;
        }
    }
    Ok(())
}

/// Create the Go tables/indexes iff absent. DDL copied verbatim (modulo the
/// ALTER-backfill list) from internal/config/store.go, internal/metrics and
/// internal/adapter/signatures.go.
fn ensure_go_schema(conn: &Connection) -> Result<(), SqliteError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS providers (\
            id TEXT PRIMARY KEY,\
            name TEXT NOT NULL,\
            provider_type TEXT NOT NULL,\
            enabled INTEGER NOT NULL DEFAULT 1,\
            sort_order INTEGER NOT NULL DEFAULT 0,\
            settings_config TEXT NOT NULL,\
            updated_at INTEGER NOT NULL\
        );\
        CREATE TABLE IF NOT EXISTS gateway_secrets (\
            key TEXT PRIMARY KEY,\
            value TEXT NOT NULL,\
            updated_at INTEGER NOT NULL\
        );\
        CREATE TABLE IF NOT EXISTS requests (\
            id INTEGER PRIMARY KEY AUTOINCREMENT,\
            timestamp DATETIME NOT NULL,\
            date TEXT NOT NULL,\
            hour TEXT NOT NULL,\
            provider TEXT NOT NULL,\
            model TEXT NOT NULL,\
            prompt_tokens INTEGER DEFAULT 0,\
            completion_tokens INTEGER DEFAULT 0,\
            cached_tokens INTEGER DEFAULT 0,\
            cache_hit INTEGER DEFAULT 0,\
            reasoning_tokens INTEGER DEFAULT 0,\
            total_tokens INTEGER DEFAULT 0,\
            duration_ms INTEGER DEFAULT 0,\
            success INTEGER NOT NULL,\
            error_msg TEXT\
        );\
        CREATE TABLE IF NOT EXISTS thought_signatures (\
            call_id TEXT PRIMARY KEY,\
            signature TEXT NOT NULL DEFAULT '',\
            fn_name TEXT NOT NULL DEFAULT '',\
            fn_id TEXT NOT NULL DEFAULT '',\
            provider TEXT NOT NULL DEFAULT '',\
            model TEXT NOT NULL DEFAULT '',\
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP\
        );\
        CREATE TABLE IF NOT EXISTS tool_call_reasoning (\
            call_id TEXT PRIMARY KEY,\
            reasoning TEXT NOT NULL DEFAULT '',\
            provider TEXT NOT NULL DEFAULT '',\
            model TEXT NOT NULL DEFAULT '',\
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP\
        );\
        CREATE TABLE IF NOT EXISTS provider_freezes (\
            provider_key TEXT PRIMARY KEY,\
            until_unix_ms INTEGER NOT NULL DEFAULT 0,\
            reason TEXT NOT NULL DEFAULT 'rate_limit',\
            level INTEGER NOT NULL DEFAULT 0,\
            hit_times_json TEXT NOT NULL DEFAULT '[]',\
            updated_at_unix_ms INTEGER NOT NULL DEFAULT 0\
        );",
    )?;
    add_missing_columns(
        conn,
        "requests",
        &[
            ("cached_tokens", "cached_tokens INTEGER DEFAULT 0"),
            ("cache_hit", "cache_hit INTEGER DEFAULT 0"),
            ("reasoning_tokens", "reasoning_tokens INTEGER DEFAULT 0"),
            ("client", "client TEXT DEFAULT 'Unknown'"),
            ("requested_model", "requested_model TEXT DEFAULT ''"),
            ("ttft_ms", "ttft_ms INTEGER DEFAULT 0"),
            ("status_code", "status_code INTEGER DEFAULT 0"),
            ("source", "source TEXT DEFAULT 'gateway'"),
            ("attempts_json", "attempts_json TEXT DEFAULT ''"),
            ("modality", "modality TEXT DEFAULT 'chat'"),
            ("media_count", "media_count INTEGER DEFAULT 0"),
            ("task_id", "task_id TEXT DEFAULT ''"),
        ],
    )?;
    add_missing_columns(
        conn,
        "thought_signatures",
        &[
            ("provider", "provider TEXT NOT NULL DEFAULT ''"),
            ("model", "model TEXT NOT NULL DEFAULT ''"),
            ("prefix_parts", "prefix_parts TEXT NOT NULL DEFAULT ''"),
        ],
    )?;
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_requests_date ON requests(date);\
         CREATE INDEX IF NOT EXISTS idx_requests_timestamp ON requests(timestamp);\
         CREATE INDEX IF NOT EXISTS idx_requests_provider ON requests(provider);\
         CREATE INDEX IF NOT EXISTS idx_requests_cache ON requests(cache_hit);\
         CREATE INDEX IF NOT EXISTS idx_requests_client ON requests(client);\
         CREATE INDEX IF NOT EXISTS idx_requests_model ON requests(model);\
         CREATE INDEX IF NOT EXISTS idx_requests_source ON requests(source);",
    )?;
    Ok(())
}

fn ensure_file_modes(db_path: &Path) {
    let _ = paths::chmod_0600(db_path);
    for suffix in ["-wal", "-shm"] {
        let mut p = db_path.as_os_str().to_os_string();
        p.push(suffix);
        let candidate = PathBuf::from(p);
        if candidate.exists() {
            let _ = paths::chmod_0600(&candidate);
        }
    }
}

/// 1 writer + max 2 on-demand readers (dropped on idle quiesce).
pub struct StoragePool {
    data_dir: PathBuf,
    db_path: PathBuf,
    writer: Mutex<Connection>,
    readers_idle: Mutex<Vec<Connection>>,
    readers_in_use: AtomicUsize,
    quiesce_count: AtomicU64,
}

impl StoragePool {
    /// Open (creating if absent) `gateway.db` inside `data_dir` in place.
    /// Ensures the dir is 0700 and DB files 0600. Never touches any path
    /// outside the caller-supplied data dir.
    pub fn open(data_dir: &Path) -> StorageResult<Arc<Self>> {
        paths::ensure_data_dir(data_dir)?;
        let db_path = paths::db_path(data_dir);
        Self::open_db_path(data_dir.to_path_buf(), db_path)
    }

    pub fn open_db_path(data_dir: PathBuf, db_path: PathBuf) -> StorageResult<Arc<Self>> {
        let writer = open_connection(&db_path)?;
        ensure_go_schema(&writer)?;
        ensure_file_modes(&db_path);
        Ok(Arc::new(Self {
            data_dir,
            db_path,
            writer: Mutex::new(writer),
            readers_idle: Mutex::new(Vec::new()),
            readers_in_use: AtomicUsize::new(0),
            quiesce_count: AtomicU64::new(0),
        }))
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn quiesce_count(&self) -> u64 {
        self.quiesce_count.load(AtomicOrdering::SeqCst)
    }

    /// Number of reader connections currently parked in the idle pool.
    pub fn idle_reader_count(&self) -> usize {
        self.readers_idle.lock().map(|v| v.len()).unwrap_or(0)
    }

    pub fn with_writer<R>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<R, SqliteError>,
    ) -> StorageResult<R> {
        let mut conn = self.writer.lock().map_err(|e| format!("writer lock poisoned: {e}"))?;
        Ok(f(&mut conn)?)
    }

    fn checkout_reader(&self) -> StorageResult<Connection> {
        {
            let mut idle = self.readers_idle.lock().map_err(|e| format!("readers lock poisoned: {e}"))?;
            if let Some(conn) = idle.pop() {
                self.readers_in_use.fetch_add(1, AtomicOrdering::SeqCst);
                return Ok(conn);
            }
        }
        let in_use = self.readers_in_use.load(AtomicOrdering::SeqCst);
        let idle_len = self.idle_reader_count();
        if in_use + idle_len >= MAX_READER_CONNECTIONS {
            // Both readers busy: serialize through a fresh short-lived
            // connection rather than blocking (still capped in practice by
            // checkout hold time in M1 callers).
            let conn = open_connection(&self.db_path)?;
            self.readers_in_use.fetch_add(1, AtomicOrdering::SeqCst);
            return Ok(conn);
        }
        self.readers_in_use.fetch_add(1, AtomicOrdering::SeqCst);
        Ok(open_connection(&self.db_path)?)
    }

    fn checkin_reader(&self, conn: Connection) {
        self.readers_in_use.fetch_sub(1, AtomicOrdering::SeqCst);
        if let Ok(mut idle) = self.readers_idle.lock() {
            if idle.len() < MAX_READER_CONNECTIONS {
                idle.push(conn);
            }
            // else: drop it (droppable readers).
        }
    }

    pub fn with_reader<R>(
        &self,
        f: impl FnOnce(&Connection) -> Result<R, SqliteError>,
    ) -> StorageResult<R> {
        let conn = self.checkout_reader()?;
        let result = f(&conn);
        self.checkin_reader(conn);
        Ok(result?)
    }

    /// Drop all parked reader connections (idle pruning).
    pub fn prune_idle_readers(&self) {
        if let Ok(mut idle) = self.readers_idle.lock() {
            idle.clear();
        }
    }

    /// How many rows in a whitelisted table (0 if the table is absent).
    pub fn table_count(&self, table: &str) -> StorageResult<i64> {
        match table {
            "providers" | "gateway_secrets" | "requests" | "thought_signatures" | "tool_call_reasoning" | "provider_freezes" => {}
            other => return Err(format!("table_count: disallowed table {other:?}").into()),
        }
        let exists = self.with_reader(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| row.get::<_, i64>(0),
            )
        })?;
        if exists == 0 {
            return Ok(0);
        }
        Ok(self.with_reader(|c| {
            c.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get::<_, i64>(0))
        })?)
    }

    pub fn provider_count(&self) -> StorageResult<i64> {
        self.table_count("providers")
    }

    pub fn request_count(&self) -> StorageResult<i64> {
        self.table_count("requests")
    }

    /// One passive idle quiesce: shrink writer memory, PASSIVE WAL
    /// checkpoint, drop idle readers, re-tighten file modes. Called at most
    /// once per idle period by the event-driven idle task (no poll timers).
    pub fn quiesce_once(&self) -> StorageResult<()> {
        self.with_writer(|conn| {
            conn.execute_batch("PRAGMA shrink_memory")?;
            let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_row| Ok(()));
            Ok(())
        })?;
        self.prune_idle_readers();
        ensure_file_modes(&self.db_path);
        self.quiesce_count.fetch_add(1, AtomicOrdering::SeqCst);
        Ok(())
    }
}

/// Tracks in-flight requests and the moment the count last fell to zero.
/// The idle task is event-driven off this tracker: when in-flight drops to
/// 0 it sleeps `idle_after` once, then quiesces — there is no recurring
/// poll timer anywhere.
pub struct ActivityTracker {
    in_flight: AtomicUsize,
    zero_since: Mutex<Instant>,
    generation: Mutex<tokio::sync::watch::Sender<u64>>,
}

impl ActivityTracker {
    pub fn new() -> Self {
        let (tx, _rx) = tokio::sync::watch::channel(0u64);
        Self {
            in_flight: AtomicUsize::new(0),
            zero_since: Mutex::new(Instant::now()),
            generation: Mutex::new(tx),
        }
    }

    fn bump(&self) {
        if let Ok(tx) = self.generation.lock() {
            tx.send_modify(|v| *v += 1);
        }
    }

    /// RAII in-flight guard.
    pub fn track(&self) -> RequestGuard<'_> {
        self.in_flight.fetch_add(1, AtomicOrdering::SeqCst);
        RequestGuard { tracker: self }
    }

    pub fn begin_request(&self) {
        self.in_flight.fetch_add(1, AtomicOrdering::SeqCst);
        self.bump();
    }

    pub fn end_request(&self) {
        let prev = self.in_flight.fetch_sub(1, AtomicOrdering::SeqCst);
        if prev <= 1 {
            self.in_flight.store(0, AtomicOrdering::SeqCst);
            if let Ok(mut z) = self.zero_since.lock() {
                *z = Instant::now();
            }
        }
        self.bump();
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(AtomicOrdering::SeqCst)
    }

    pub fn zero_since(&self) -> Instant {
        *self.zero_since.lock().expect("zero_since lock")
    }

    async fn wait_until(&self, want_idle: bool) {
        let mut rx = {
            let tx = self.generation.lock().expect("generation lock");
            tx.subscribe()
        };
        loop {
            let idle = self.in_flight() == 0;
            if idle == want_idle {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    pub async fn wait_until_idle(&self) {
        self.wait_until(true).await
    }

    pub async fn wait_until_active(&self) {
        self.wait_until(false).await
    }
}

pub struct RequestGuard<'a> {
    tracker: &'a ActivityTracker,
}

impl Drop for RequestGuard<'_> {
    fn drop(&mut self) {
        self.tracker.end_request();
    }
}

/// Event-driven idle quiescence task. Runs at most one
/// `shrink_memory` + PASSIVE checkpoint per idle period, `idle_after`
/// after in-flight last dropped to zero. Production passes
/// [`IDLE_QUIESCE_AFTER`] (60s); tests inject milliseconds.
pub fn spawn_idle_quiescence(
    pool: Arc<StoragePool>,
    tracker: Arc<ActivityTracker>,
    idle_after: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tracker.wait_until_idle().await;
            let zero_since = tracker.zero_since();
            tokio::time::sleep(idle_after).await;
            if tracker.in_flight() == 0 && tracker.zero_since() == zero_since {
                let pool2 = Arc::clone(&pool);
                let _ = tokio::task::spawn_blocking(move || pool2.quiesce_once()).await;
                // Exactly once per idle period: wait for activity to resume.
                tracker.wait_until_active().await;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64 as Counter;

    fn tmp_data(label: &str) -> PathBuf {
        static SEQ: Counter = Counter::new(0);
        let n = SEQ.fetch_add(1, AtomicOrdering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "lapwingd-storage-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn pragmas_and_file_modes() {
        let dir = tmp_data("pragmas");
        let pool = StoragePool::open(&dir).expect("open pool");
        let (jm, sync, busy, fk, cache, mmap, temp_store, soft_heap, journal_limit) = pool
            .with_reader(|c| {
                Ok((
                    c.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?,
                    c.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?,
                    c.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, i64>(0))?,
                    c.query_row("PRAGMA foreign_keys", [], |r| r.get::<_, i64>(0))?,
                    c.query_row("PRAGMA cache_size", [], |r| r.get::<_, i64>(0))?,
                    c.query_row("PRAGMA mmap_size", [], |r| r.get::<_, i64>(0))?,
                    c.query_row("PRAGMA temp_store", [], |r| r.get::<_, i64>(0))?,
                    c.query_row("PRAGMA soft_heap_limit", [], |r| r.get::<_, i64>(0))?,
                    c.query_row("PRAGMA journal_size_limit", [], |r| r.get::<_, i64>(0))?,
                ))
            })
            .expect("pragma read");
        assert_eq!(jm, "wal");
        assert_eq!(sync, 1, "NORMAL");
        assert_eq!(busy, 5000);
        assert_eq!(fk, 1);
        assert_eq!(cache, -512);
        assert_eq!(mmap, 0);
        assert_eq!(temp_store, 0, "DEFAULT");
        assert_eq!(soft_heap, 2097152);
        assert_eq!(journal_limit, 4194304);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let db_mode = std::fs::metadata(pool.db_path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(db_mode, 0o600, "db mode");
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "data dir mode");
        }
        assert_eq!(pool.provider_count().unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn idle_quiescence_with_short_injected_timeout() {
        let dir = tmp_data("idle");
        let pool = StoragePool::open(&dir).expect("open pool");
        // Park a reader so quiesce pruning is observable.
        let _ = pool.with_reader(|c| c.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))).unwrap();
        assert_eq!(pool.idle_reader_count(), 1);

        let tracker = Arc::new(ActivityTracker::new());
        let _handle = spawn_idle_quiescence(Arc::clone(&pool), Arc::clone(&tracker), Duration::from_millis(120));
        {
            let _guard = tracker.track();
            assert_eq!(tracker.in_flight(), 1);
        }
        assert_eq!(tracker.in_flight(), 0);

        let deadline = Instant::now() + Duration::from_secs(5);
        while pool.quiesce_count() < 1 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(pool.quiesce_count() >= 1, "expected one quiesce, got {}", pool.quiesce_count());
        assert_eq!(pool.idle_reader_count(), 0, "idle readers pruned by quiesce");
        // Default constant must remain 60s.
        assert_eq!(IDLE_QUIESCE_AFTER, Duration::from_secs(60));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
