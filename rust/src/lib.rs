//! lapwingd library: M1 core (storage, catalog, control IPC, backup crypto).
//! The binary in `main.rs` wires these together; integration tests use this
//! library surface. Full HTTP API parity lands in M2+.

pub mod api;
pub mod backup;
pub mod catalog;
pub mod control;
pub mod device_config;
pub mod flock;
pub mod guard;
pub mod modality;
pub mod paths;
pub mod routes;
pub mod reclaim;
pub mod storage;
pub mod version;
