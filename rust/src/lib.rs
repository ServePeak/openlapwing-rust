//! lapwingd library: M1 core (storage, catalog, control IPC, backup crypto).
//! The binary in `main.rs` wires these together; integration tests use this
//! library surface. Full HTTP API parity lands in M2+.
pub mod adapter;
pub mod agents;
pub mod signatures;

pub mod admin;
pub mod api;
pub mod backup;
pub mod catalog;
pub mod control;
pub mod device_config;
pub mod flock;
pub mod router;
pub mod metrics;
pub mod guard;
pub mod mcp;
pub mod media;
pub mod misc_api;
pub mod modality;
pub mod paths;
pub mod routes;
pub mod reclaim;
pub mod skills;
pub mod storage;
pub mod scores;
pub mod stream;
pub mod version;
