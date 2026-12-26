//! Thought-signature store: 256-entry in-memory LRU backed by SQLite,
//! with zero boot preload. Mirrors the storage schema and call_id model of
//! call_id model of Go `internal/adapter/signatures.go`, while replacing
//! Go's 5000-entry eager map with the bounded lazy LRU required by the
//! memory budget.
//!
//! Reads check L1 first; on miss they query `thought_signatures` and
//! promote the row into the LRU. Writes update L1 and persist synchronously
//! (INSERT OR REPLACE) so a restart can replay any recently generated call.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use lru::LruCache;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::storage::StoragePool;

pub const SIGNATURE_LRU_CAP: usize = 256;

static CALL_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignatureEntry {
    pub thought_signature: String,
    pub fn_name: String,
    pub fn_id: String,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub prefix_parts: Vec<Value>,
}

pub struct SignatureStore {
    pool: Arc<StoragePool>,
    lru: Mutex<LruCache<String, SignatureEntry>>,
}

impl std::fmt::Debug for SignatureStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignatureStore")
            .field("capacity", &SIGNATURE_LRU_CAP)
            .field("len", &self.lru_len())
            .finish()
    }
}

/// Generate a Gemini function-call id like Go `nextCallID`.
pub fn next_call_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = CALL_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("call_{nanos}_{seq}")
}

/// Normalize a model id for provider/model-scoped signature recall.
pub fn normalize_model_name(raw: &str) -> String {
    let mut s = raw.trim().to_lowercase();
    if let Some(rest) = s.strip_prefix("models/") {
        s = rest.to_string();
    }
    if let Some(rest) = s.strip_prefix("google/") {
        s = rest.to_string();
    }
    s
}

impl SignatureStore {
    /// Create an empty store. Never preloads SQLite at boot.
    pub fn new(pool: Arc<StoragePool>) -> Self {
        let cap = NonZeroUsize::new(SIGNATURE_LRU_CAP).expect("signature LRU cap > 0");
        Self {
            pool,
            lru: Mutex::new(LruCache::new(cap)),
        }
    }

    pub fn lru_len(&self) -> usize {
        self.lru.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Remember a Gemini function call's signature. Persists before
    /// returning so an immediate follow-up request or restart can replay it.
    pub fn remember(
        &self,
        call_id: &str,
        thought_signature: &str,
        fn_name: &str,
        fn_id: &str,
        provider: &str,
        model: &str,
    ) {
        if call_id.is_empty() {
            return;
        }
        let entry = SignatureEntry {
            thought_signature: thought_signature.to_string(),
            fn_name: fn_name.to_string(),
            fn_id: fn_id.to_string(),
            provider: provider.to_string(),
            model: normalize_model_name(model),
            prefix_parts: Vec::new(),
        };
        if let Ok(mut lru) = self.lru.lock() {
            lru.put(call_id.to_string(), entry.clone());
        }
        let prefix_json = if entry.prefix_parts.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&entry.prefix_parts).unwrap_or_default()
        };
        let _ = self.pool.with_writer(|conn| {
            conn.execute(
                "INSERT OR REPLACE INTO thought_signatures \
                 (call_id, signature, fn_name, fn_id, provider, model, prefix_parts) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    call_id,
                    entry.thought_signature,
                    entry.fn_name,
                    entry.fn_id,
                    entry.provider,
                    entry.model,
                    prefix_json,
                ],
            )?;
            Ok(())
        });
    }

    /// Recall by call_id: L1 LRU, then SQLite on miss (promoting to L1).
    pub fn recall(&self, call_id: &str) -> Option<SignatureEntry> {
        if call_id.is_empty() {
            return None;
        }
        if let Ok(mut lru) = self.lru.lock() {
            if let Some(entry) = lru.get(call_id) {
                return Some(entry.clone());
            }
        }
        let mut found: Option<SignatureEntry> = None;
        let _ = self.pool.with_reader(|conn| {
            let row = conn
                .query_row(
                    "SELECT signature, fn_name, fn_id, provider, model, prefix_parts \
                     FROM thought_signatures WHERE call_id = ?1",
                    params![call_id],
                    |r| {
                        let signature: String = r.get(0)?;
                        let fn_name: String = r.get(1)?;
                        let fn_id: String = r.get(2)?;
                        let provider: String = r.get(3)?;
                        let model: String = r.get(4)?;
                        let prefix_raw: String = r.get(5)?;
                        let prefix_parts: Vec<Value> = if prefix_raw.is_empty() {
                            Vec::new()
                        } else {
                            serde_json::from_str(&prefix_raw).unwrap_or_default()
                        };
                        Ok(SignatureEntry {
                            thought_signature: signature,
                            fn_name,
                            fn_id,
                            provider,
                            model,
                            prefix_parts,
                        })
                    },
                )
                .optional()?;
            found = row;
            Ok(())
        });
        if let Some(entry) = &found {
            if let Ok(mut lru) = self.lru.lock() {
                lru.put(call_id.to_string(), entry.clone());
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempPool {
        dir: std::path::PathBuf,
        pool: Arc<StoragePool>,
    }

    impl TempPool {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "lapwingd-signatures-{tag}-{}-{nanos}",
                std::process::id()
            ));
            let pool = StoragePool::open(&dir).unwrap();
            Self { dir, pool }
        }
        fn reopen(&mut self) {
            let dir = self.dir.clone();
            self.pool = StoragePool::open(&dir).unwrap();
        }
    }

    impl Drop for TempPool {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn lru_capacity_eviction_and_restart_replay() {
        let mut tp = TempPool::new("m4");
        let store = SignatureStore::new(Arc::clone(&tp.pool));
        assert_eq!(store.lru_len(), 0, "zero boot preload");
        for i in 0..300 {
            store.remember(
                &format!("call-{i:03}"),
                &format!("sig-{i:03}"),
                "oracle_lookup",
                &format!("fn-{i:03}"),
                "oracle-gemini",
                "gemini-oracle-flash",
            );
        }
        assert_eq!(store.lru_len(), SIGNATURE_LRU_CAP);
        drop(store);

        // Restart: same SQLite, fresh store with no preload.
        tp.reopen();
        let store2 = SignatureStore::new(Arc::clone(&tp.pool));
        assert_eq!(store2.lru_len(), 0, "restart must not preload SQLite rows");
        let evicted = store2.recall("call-000").expect("oldest evicted row replays from SQLite");
        assert_eq!(evicted.thought_signature, "sig-000");
        assert_eq!(evicted.fn_name, "oracle_lookup");
        assert_eq!(evicted.provider, "oracle-gemini");
        let newest = store2.recall("call-299").expect("newest row replays from SQLite");
        assert_eq!(newest.thought_signature, "sig-299");
        assert!(store2.lru_len() <= SIGNATURE_LRU_CAP);

        // Replay an evicted call after restart through the Gemini request
        // builder: the signature must be recovered from SQLite and emitted
        // with its paired functionCall/functionResponse.
        let replay_body = serde_json::json!({
            "messages": [
                {"role": "user", "content": "lookup ORCL"},
                {"role": "assistant", "content": "", "tool_calls": [{
                    "id": "call-000", "type": "function",
                    "function": {"name": "oracle_lookup", "arguments": "{\"symbol\":\"ORCL\"}"}
                }]},
                {"role": "tool", "tool_call_id": "call-000", "content": "sunny result"},
                {"role": "user", "content": "thanks"}
            ]
        });
        let built = crate::adapter::build_gemini_body_from_chat(
            &replay_body,
            "gemini-oracle-flash",
            false,
            Some(&store2),
            "oracle-gemini",
        )
        .expect("build replay request");
        let body_str = serde_json::to_string(&built).unwrap();
        assert!(body_str.contains("sig-000"), "evicted signature replayed: {body_str}");
        assert!(body_str.contains("functionCall"));
        assert!(body_str.contains("functionResponse"));
    }
}
