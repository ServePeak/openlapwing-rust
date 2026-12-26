//! OpenLapwing Rust gateway daemon library (`lapwingd`).
//!
//! Provides storage, arena-backed catalog snapshots, protocol translation,
//! routing, admin/MCP/skills/media HTTP APIs, coding-agent config patching,
//! backup crypto, and control-socket IPC.

pub mod adapter;
pub mod admin;
pub mod agents;
pub mod api;
pub mod backup;
pub mod catalog;
pub mod control;
pub mod device_config;
pub mod flock;
pub mod guard;
pub mod mcp;
pub mod media;
pub mod metrics;
pub mod misc_api;
pub mod modality;
pub mod paths;
pub mod reclaim;
pub mod router;
pub mod routes;
pub mod scores;
pub mod signatures;
pub mod skills;
pub mod storage;
pub mod stream;
pub mod version;
pub mod web_ui;
