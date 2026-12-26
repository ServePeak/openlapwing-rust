//! MCP Server, Hub, Library, Templates, and Registry parity module.
//!
//! Mirrors the Go implementations:
//! - `internal/mcp/server.go`
//! - `internal/mcphub/hub.go`
//! - `internal/metrics/mcp_servers.go`
//! - `internal/model/mcp_library.go`
//! - `internal/agent/mcp.go`, `mcp_sync.go`, `mcp_yaml.go`
//! - `internal/server/mcp_api.go`, `mcp_library_api.go`, `mcp_registry_api.go`
//!
//! Security invariants:
//! - Fail-closed, non-destructive edits when syncing into agent configs
//!   (first-write backup under `~/.lapwing/mcp_backups/`, UTF-8 BOM preserved,
//!   atomic 0600 rename, pre/post parse validation).
//! - SSRF guard on Hub upstream HTTP servers and Registry/external fetches
//!   (http/https only, blocks metadata/link-local/unspecified/multicast/RFC1918,
//!   blocks recursive `/mcp/hub` and loopback `/api/`, validates resolved DNS IPs,
//!   same-origin redirect policy, credential redaction on errors).
//! - Zero shell invocation: stdio Hub servers launch directly via
//!   `std::process::Command::new(&cmd).args(&args)` with explicit timeout and kill.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    body::{to_bytes, Body},
    extract::{ConnectInfo, Path as AxumPath, Query, State},
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::api::{self, json_error, ApiState};
use crate::backup::format_rfc3339_utc;
use crate::device_config::{is_masked_secret, mask_secret_key};
use crate::guard;
use crate::media::{self, MediaStore};
use crate::paths;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

pub const MCP_SERVER_NAME: &str = "openlapwing";
pub const MCP_HUB_SERVER_NAME: &str = "openlapwing-hub";
pub const BUILTIN_MCP_NAME: &str = "lapwing";
pub const HUB_SERVER_NAME: &str = "lapwing-hub";
pub const MCP_DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

pub const MCP_TRANSPORT_STDIO: &str = "stdio";
pub const MCP_TRANSPORT_HTTP: &str = "http";

const MAX_RPC_REQUEST_BYTES: usize = 8 << 20;
const MAX_INLINE_BASE64_BYTES: usize = 2 << 20;
const MAX_LOCAL_TRANSCRIBE_BYTES: usize = 32 << 20;
const MAX_HUB_RPC_BODY_BYTES: usize = 4 << 20;
const MAX_UPSTREAM_BYTES: usize = 8 << 20;
const MAX_ADMIN_BODY_BYTES: usize = 1 << 20;
const MAX_REGISTRY_BYTES: usize = 4 << 20;
const MAX_FIND_RESULTS: usize = 25;
const TOOL_CACHE_TTL: Duration = Duration::from_secs(60);
const PER_UPSTREAM_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_REGISTRY_BASE_URL: &str = "https://registry.modelcontextprotocol.io";

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

static AGENT_MCP_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static HUB_CACHE: OnceLock<Mutex<HashMap<String, HubCacheEntry>>> = OnceLock::new();

fn agent_lock() -> &'static Mutex<()> {
    AGENT_MCP_LOCK.get_or_init(|| Mutex::new(()))
}

fn hub_cache() -> &'static Mutex<HashMap<String, HubCacheEntry>> {
    HUB_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn invalidate_hub_cache() {
    if let Ok(mut g) = hub_cache().lock() {
        g.clear();
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Data models (mirroring internal/model/mcp_library.go & web/src/api/index.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MCPServer {
    pub name: String,
    pub transport: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, bool>,
    #[serde(default)]
    pub hub_enabled: bool,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub updated_at: i64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct MCPServerSpec {
    pub name: String,
    pub transport: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MCPAgentStatus {
    pub id: String,
    pub name: String,
    pub config_path: String,
    pub supported: bool,
    pub configured: bool,
    pub detected: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MCPCellState {
    pub desired: bool,
    pub actual: bool,
    pub in_sync: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_spec: Option<MCPServerSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MCPApplyResult {
    pub name: String,
    pub agent_id: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub conflict: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MCPTemplateFieldHint {
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub placeholder: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub secret: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MCPTemplate {
    pub id: String,
    pub name: String,
    pub title: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub docs_url: String,
    pub transport: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub runtime: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_hints: Vec<MCPTemplateFieldHint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MCPRegistryHit {
    pub registry_name: String,
    pub suggested_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repository_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub website_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub runtime: String,
    pub transport: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_hints: Vec<MCPTemplateFieldHint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub header_hints: Vec<MCPTemplateFieldHint>,
}

pub fn validate_mcp_server_name(name: &str) -> Result<(), String> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(format!(
            "invalid MCP server name {name:?} (use 1-64 letters, digits, '-' or '_', starting with a letter or digit)"
        ));
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(format!(
            "invalid MCP server name {name:?} (use 1-64 letters, digits, '-' or '_', starting with a letter or digit)"
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
    {
        return Err(format!(
            "invalid MCP server name {name:?} (use 1-64 letters, digits, '-' or '_', starting with a letter or digit)"
        ));
    }
    Ok(())
}

fn is_reserved_mcp_name(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    n == BUILTIN_MCP_NAME || n == HUB_SERVER_NAME
}

impl MCPServer {
    pub fn normalize(&mut self) {
        self.name = self.name.trim().to_string();
        self.transport = self.transport.trim().to_ascii_lowercase();
        self.command = self.command.trim().to_string();
        self.url = self.url.trim().to_string();
        self.description = self.description.trim().to_string();
        if self.transport.is_empty() {
            if !self.url.is_empty() {
                self.transport = MCP_TRANSPORT_HTTP.to_string();
            } else {
                self.transport = MCP_TRANSPORT_STDIO.to_string();
            }
        }
        if matches!(
            self.transport.as_str(),
            "streamable-http" | "sse" | "remote"
        ) {
            self.transport = MCP_TRANSPORT_HTTP.to_string();
        }
        self.args.retain(|a| !a.trim().is_empty());
        if self.transport == MCP_TRANSPORT_HTTP {
            self.command.clear();
            self.args.clear();
            self.env = None;
        } else {
            self.url.clear();
            self.headers = None;
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_mcp_server_name(&self.name)?;
        match self.transport.as_str() {
            MCP_TRANSPORT_STDIO => {
                if self.command.trim().is_empty() {
                    return Err(format!("stdio MCP server {:?} requires a command", self.name));
                }
                if self.command.contains('\0') || self.command.contains('\n') || self.command.contains('\r') {
                    return Err(format!("stdio MCP server {:?} has invalid command characters", self.name));
                }
            }
            MCP_TRANSPORT_HTTP => {
                let parsed = reqwest::Url::parse(&self.url)
                    .map_err(|_| format!("HTTP MCP server {:?} requires a valid http(s) URL", self.name))?;
                if (parsed.scheme() != "http" && parsed.scheme() != "https") || parsed.host_str().unwrap_or("").is_empty() {
                    return Err(format!("HTTP MCP server {:?} requires a valid http(s) URL", self.name));
                }
            }
            other => {
                return Err(format!("unsupported MCP transport {other:?}"));
            }
        }
        if let Some(env) = &self.env {
            for k in env.keys() {
                if k.trim().is_empty() || k.contains('=') || k.contains('\n') || k.contains('\r') {
                    return Err(format!("invalid environment variable name {k:?}"));
                }
            }
        }
        if let Some(headers) = &self.headers {
            for k in headers.keys() {
                if k.trim().is_empty() || k.contains(':') || k.contains('\n') || k.contains('\r') {
                    return Err(format!("invalid header name {k:?}"));
                }
            }
        }
        Ok(())
    }

    pub fn to_spec(&self) -> MCPServerSpec {
        MCPServerSpec {
            name: self.name.clone(),
            transport: self.transport.clone(),
            command: self.command.clone(),
            args: self.args.clone(),
            env: self.env.clone(),
            url: self.url.clone(),
            headers: self.headers.clone(),
        }
    }

    pub fn from_spec(spec: &MCPServerSpec) -> Self {
        let mut s = Self {
            name: spec.name.clone(),
            transport: spec.transport.clone(),
            command: spec.command.clone(),
            args: spec.args.clone(),
            env: spec.env.clone(),
            url: spec.url.clone(),
            headers: spec.headers.clone(),
            description: String::new(),
            agents: BTreeMap::new(),
            hub_enabled: false,
            created_at: 0,
            updated_at: 0,
        };
        s.normalize();
        s
    }
}

impl MCPServerSpec {
    fn validate(&self) -> Result<(), String> {
        validate_mcp_server_name(&self.name)?;
        match self.transport.as_str() {
            MCP_TRANSPORT_STDIO => {
                if self.command.trim().is_empty() {
                    return Err(format!("MCP server {:?} requires a command", self.name));
                }
            }
            MCP_TRANSPORT_HTTP => {
                let u = self.url.trim();
                if !u.starts_with("http://") && !u.starts_with("https://") {
                    return Err(format!("MCP server {:?} requires an http(s) URL", self.name));
                }
            }
            other => {
                return Err(format!("MCP server {:?} has unsupported transport {other:?}", self.name));
            }
        }
        Ok(())
    }
}

pub fn specs_equivalent(a: &MCPServerSpec, b: &MCPServerSpec) -> bool {
    if a.transport != b.transport {
        return false;
    }
    if a.transport == MCP_TRANSPORT_HTTP {
        return a.url.trim() == b.url.trim() && opt_maps_equal(&a.headers, &b.headers);
    }
    a.command.trim() == b.command.trim() && a.args == b.args && opt_maps_equal(&a.env, &b.env)
}

fn opt_maps_equal(a: &Option<BTreeMap<String, String>>, b: &Option<BTreeMap<String, String>>) -> bool {
    let empty = BTreeMap::new();
    let ma = a.as_ref().unwrap_or(&empty);
    let mb = b.as_ref().unwrap_or(&empty);
    ma == mb
}

// ---------------------------------------------------------------------------
// SQLite schema & CRUD (exact parity with internal/metrics/mcp_servers.go)
// ---------------------------------------------------------------------------

const MCP_SERVER_COLUMNS: &str = "name, transport, command, args_json, env_json, url, headers_json, description, agents_json, hub_enabled, created_at, updated_at";

/// Additive schema hook (safe to invoke from `storage.rs::ensure_go_schema`).
pub fn ensure_mcp_schema(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mcp_servers (\
            name TEXT PRIMARY KEY,\
            transport TEXT NOT NULL,\
            command TEXT DEFAULT '',\
            args_json TEXT DEFAULT '[]',\
            env_json TEXT DEFAULT '{}',\
            url TEXT DEFAULT '',\
            headers_json TEXT DEFAULT '{}',\
            description TEXT DEFAULT '',\
            agents_json TEXT DEFAULT '{}',\
            hub_enabled INTEGER DEFAULT 1,\
            created_at INTEGER NOT NULL,\
            updated_at INTEGER NOT NULL\
        );",
    )
}

fn row_to_mcp_server(row: &rusqlite::Row<'_>) -> rusqlite::Result<MCPServer> {
    let args_json: String = row.get(3)?;
    let env_json: String = row.get(4)?;
    let headers_json: String = row.get(6)?;
    let agents_json: String = row.get(8)?;
    let hub: i64 = row.get(9)?;
    let args: Vec<String> = serde_json::from_str(&args_json).unwrap_or_default();
    let env: Option<BTreeMap<String, String>> = serde_json::from_str(&env_json)
        .ok()
        .filter(|m: &BTreeMap<String, String>| !m.is_empty());
    let headers: Option<BTreeMap<String, String>> = serde_json::from_str(&headers_json)
        .ok()
        .filter(|m: &BTreeMap<String, String>| !m.is_empty());
    let agents: BTreeMap<String, bool> = serde_json::from_str(&agents_json).unwrap_or_default();
    Ok(MCPServer {
        name: row.get(0)?,
        transport: row.get(1)?,
        command: row.get(2)?,
        args,
        env,
        url: row.get(5)?,
        headers,
        description: row.get(7)?,
        agents,
        hub_enabled: hub != 0,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

pub fn list_mcp_servers(pool: &crate::storage::StoragePool) -> Result<Vec<MCPServer>, String> {
    pool.with_writer(|conn| {
        ensure_mcp_schema(conn)?;
        let sql = format!("SELECT {MCP_SERVER_COLUMNS} FROM mcp_servers ORDER BY name COLLATE NOCASE ASC");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_mcp_server)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })
    .map_err(|e| e.to_string())
}

pub fn get_mcp_server(pool: &crate::storage::StoragePool, name: &str) -> Result<Option<MCPServer>, String> {
    let trimmed = name.trim().to_string();
    pool.with_writer(|conn| {
        ensure_mcp_schema(conn)?;
        let sql = format!("SELECT {MCP_SERVER_COLUMNS} FROM mcp_servers WHERE name = ?1 COLLATE NOCASE");
        match conn.query_row(&sql, rusqlite::params![trimmed], row_to_mcp_server) {
            Ok(s) => Ok(Some(s)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    })
    .map_err(|e| e.to_string())
}

pub fn upsert_mcp_server(pool: &crate::storage::StoragePool, srv: &mut MCPServer) -> Result<(), String> {
    srv.normalize();
    srv.validate()?;
    let now = now_unix();
    pool.with_writer(|conn| {
        ensure_mcp_schema(conn)?;
        let tx = conn.transaction()?;
        if let Ok(existing_name) = tx.query_row(
            "SELECT name FROM mcp_servers WHERE name = ?1 COLLATE NOCASE",
            rusqlite::params![srv.name],
            |r| r.get::<_, String>(0),
        ) {
            if !existing_name.is_empty() {
                srv.name = existing_name;
            }
        }
        let args_json = serde_json::to_string(&srv.args).unwrap_or_else(|_| "[]".into());
        let env_json = serde_json::to_string(srv.env.as_ref().unwrap_or(&BTreeMap::new()))
            .unwrap_or_else(|_| "{}".into());
        let headers_json = serde_json::to_string(srv.headers.as_ref().unwrap_or(&BTreeMap::new()))
            .unwrap_or_else(|_| "{}".into());
        let agents_json = serde_json::to_string(&srv.agents).unwrap_or_else(|_| "{}".into());
        let hub = if srv.hub_enabled { 1i64 } else { 0i64 };
        let sql = format!(
            "INSERT INTO mcp_servers ({MCP_SERVER_COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12) \
             ON CONFLICT(name) DO UPDATE SET \
             transport=excluded.transport, command=excluded.command, args_json=excluded.args_json, \
             env_json=excluded.env_json, url=excluded.url, headers_json=excluded.headers_json, \
             description=excluded.description, agents_json=excluded.agents_json, \
             hub_enabled=excluded.hub_enabled, updated_at=excluded.updated_at"
        );
        tx.execute(
            &sql,
            rusqlite::params![
                srv.name,
                srv.transport,
                srv.command,
                args_json,
                env_json,
                srv.url,
                headers_json,
                srv.description,
                agents_json,
                hub,
                now,
                now
            ],
        )?;
        tx.commit()
    })
    .map_err(|e| e.to_string())
}

pub fn delete_mcp_server(pool: &crate::storage::StoragePool, name: &str) -> Result<bool, String> {
    let trimmed = name.trim().to_string();
    pool.with_writer(|conn| {
        ensure_mcp_schema(conn)?;
        let n = conn.execute(
            "DELETE FROM mcp_servers WHERE name = ?1 COLLATE NOCASE",
            rusqlite::params![trimmed],
        )?;
        Ok(n > 0)
    })
    .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Secret masking & merge helpers
// ---------------------------------------------------------------------------

fn mask_secret_map(input: &Option<BTreeMap<String, String>>) -> Option<BTreeMap<String, String>> {
    let m = input.as_ref()?;
    if m.is_empty() {
        return None;
    }
    let out: BTreeMap<String, String> = m
        .iter()
        .map(|(k, v)| (k.clone(), mask_secret_key(v)))
        .collect();
    Some(out)
}

fn is_sensitive_query_param(name: &str) -> bool {
    let k = name.trim().to_ascii_lowercase();
    [
        "token",
        "key",
        "secret",
        "auth",
        "password",
        "passwd",
        "sig",
        "signature",
        "credential",
        "bearer",
    ]
    .iter()
    .any(|tok| k.contains(tok))
}

fn mask_sensitive_url_query(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || (!trimmed.contains('?') && !trimmed.contains('@')) {
        return trimmed.to_string();
    }
    let Ok(mut u) = reqwest::Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    let mut changed = false;
    let mut user_prefix = String::new();
    let username = u.username().to_string();
    let password = u.password().map(|p| p.to_string());
    if let Some(pass) = password {
        if !pass.is_empty() {
            user_prefix = format!("{username}:{}@", mask_secret_key(&pass));
            let _ = u.set_username("");
            let _ = u.set_password(None);
            changed = true;
        }
    } else if !username.is_empty() {
        user_prefix = format!("{}@", mask_secret_key(&username));
        let _ = u.set_username("");
        changed = true;
    }
    let mut masked_query = None;
    if u.query().is_some() {
        let mut pairs: Vec<(String, String)> = u
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let mut qchanged = false;
        for (k, v) in &mut pairs {
            if is_sensitive_query_param(k) && !v.is_empty() {
                *v = mask_secret_key(v);
                qchanged = true;
                changed = true;
            }
        }
        if qchanged {
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            let encoded: Vec<String> = pairs
                .into_iter()
                .map(|(k, v)| {
                    if is_sensitive_query_param(&k) {
                        format!("{}={v}", query_escape(&k))
                    } else {
                        format!("{}={}", query_escape(&k), query_escape(&v))
                    }
                })
                .collect();
            masked_query = Some(encoded.join("&"));
        }
    }
    if !changed {
        return trimmed.to_string();
    }
    if masked_query.is_some() {
        u.set_query(None);
    }
    let mut rendered = u.to_string();
    if let Some(q) = masked_query {
        if let Some(pos) = rendered.find('#') {
            rendered.insert_str(pos, &format!("?{q}"));
        } else {
            rendered.push('?');
            rendered.push_str(&q);
        }
    }
    if !user_prefix.is_empty() {
        let prefix = format!("{}://", u.scheme());
        if let Some(rest) = rendered.strip_prefix(&prefix) {
            rendered = format!("{prefix}{user_prefix}{rest}");
        }
    }
    rendered
}

fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn parse_possibly_masked_url(raw: &str) -> Result<reqwest::Url, ()> {
    let encoded = raw.trim().replace('•', "%E2%80%A2");
    reqwest::Url::parse(&encoded).map_err(|_| ())
}

fn canonical_origin(u: &reqwest::Url) -> String {
    let scheme = u.scheme().to_ascii_lowercase();
    let host = u.host_str().unwrap_or("").trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    let port = u.port();
    let default_port = (scheme == "https" && port == Some(443)) || (scheme == "http" && port == Some(80));
    match port {
        Some(p) if !default_port => {
            if host.contains(':') {
                format!("{scheme}://[{host}]:{p}")
            } else {
                format!("{scheme}://{host}:{p}")
            }
        }
        _ => {
            if host.contains(':') {
                format!("{scheme}://[{host}]")
            } else {
                format!("{scheme}://{host}")
            }
        }
    }
}

fn same_mcp_origin(a: &str, b: &str) -> bool {
    match (parse_possibly_masked_url(a), parse_possibly_masked_url(b)) {
        (Ok(ua), Ok(ub)) => canonical_origin(&ua) == canonical_origin(&ub),
        _ => false,
    }
}

fn merge_masked_url(incoming: &str, existing: &str) -> String {
    if incoming.is_empty() || existing.is_empty() || !incoming.contains('•') {
        return incoming.to_string();
    }
    let (Ok(mut in_u), Ok(ex_u)) = (
        parse_possibly_masked_url(incoming),
        reqwest::Url::parse(existing.trim()),
    ) else {
        return incoming.to_string();
    };
    if canonical_origin(&in_u) != canonical_origin(&ex_u) || in_u.path() != ex_u.path() {
        return incoming.to_string();
    }
    let mut restored = false;
    let in_user = in_u.username().to_string();
    let in_pass = in_u.password().map(|s| s.to_string());
    let ex_user = ex_u.username().to_string();
    let ex_pass = ex_u.password().map(|s| s.to_string());
    if let Some(ip) = in_pass {
        if ip.contains("%E2%80%A2") || ip.contains('•') {
            if let Some(ep) = ex_pass {
                if in_user == ex_user {
                    let _ = in_u.set_password(Some(&ep));
                    restored = true;
                }
            }
        }
    } else if (in_user.contains("%E2%80%A2") || in_user.contains('•')) && ex_pass.is_none() && !ex_user.is_empty() {
        let _ = in_u.set_username(&ex_user);
        restored = true;
    }

    let ex_q: HashMap<String, Vec<String>> = {
        let mut m: HashMap<String, Vec<String>> = HashMap::new();
        for (k, v) in ex_u.query_pairs() {
            m.entry(k.into_owned()).or_default().push(v.into_owned());
        }
        m
    };
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut new_pairs: Vec<(String, String)> = Vec::new();
    for (k, v) in in_u.query_pairs() {
        let ks = k.into_owned();
        let vs = v.into_owned();
        let idx = *seen.entry(ks.clone()).or_insert(0);
        *seen.get_mut(&ks).unwrap() += 1;
        if is_masked_secret(&vs) {
            if let Some(ex_vals) = ex_q.get(&ks) {
                if let Some(orig) = ex_vals.get(idx) {
                    new_pairs.push((ks, orig.clone()));
                    restored = true;
                    continue;
                }
            }
        }
        new_pairs.push((ks, vs));
    }
    if !restored {
        return incoming.to_string();
    }
    if !new_pairs.is_empty() {
        let mut ser = in_u.query_pairs_mut();
        ser.clear();
        for (k, v) in new_pairs {
            ser.append_pair(&k, &v);
        }
    }
    in_u.to_string()
}

fn merge_masked_secrets(
    incoming: &Option<BTreeMap<String, String>>,
    existing: &Option<BTreeMap<String, String>>,
) -> Option<BTreeMap<String, String>> {
    let inc = incoming.as_ref()?;
    if inc.is_empty() {
        return None;
    }
    let mut out = BTreeMap::new();
    for (k, v) in inc {
        if is_masked_secret(v) {
            if let Some(old) = existing.as_ref().and_then(|m| m.get(k)) {
                out.insert(k.clone(), old.clone());
            }
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    if out.is_empty() { None } else { Some(out) }
}

fn masked_server(mut srv: MCPServer) -> MCPServer {
    srv.url = mask_sensitive_url_query(&srv.url);
    srv.env = mask_secret_map(&srv.env);
    srv.headers = mask_secret_map(&srv.headers);
    srv
}

fn masked_agent_spec(mut sp: MCPServerSpec) -> MCPServerSpec {
    sp.url = mask_sensitive_url_query(&sp.url);
    sp.env = mask_secret_map(&sp.env);
    sp.headers = mask_secret_map(&sp.headers);
    sp
}

// ---------------------------------------------------------------------------
// Agent config paths & detection (exact Go parity)
// ---------------------------------------------------------------------------

pub fn supported_mcp_agents() -> &'static [&'static str] {
    &["codex", "claude", "opencode", "agy", "pi", "openclaw", "hermes"]
}

fn is_supported_mcp_agent(id: &str) -> bool {
    supported_mcp_agents().contains(&id)
}

fn normalize_agent_id(id: &str) -> String {
    match id.trim().to_ascii_lowercase().as_str() {
        "claude-code" | "claude_code" | "claudecode" => "claude".to_string(),
        "antigravity" | "antigravity-cli" | "antigravity_cli" => "agy".to_string(),
        "open-code" | "open_code" => "opencode".to_string(),
        "open-claw" | "open_claw" => "openclaw".to_string(),
        other => other.to_string(),
    }
}

pub fn mcp_agent_display_name(id: &str) -> &'static str {
    match normalize_agent_id(id).as_str() {
        "codex" => "Codex",
        "claude" => "Claude Code",
        "opencode" => "OpenCode",
        "agy" => "Antigravity CLI",
        "pi" => "Pi",
        "openclaw" => "OpenClaw",
        "hermes" => "Hermes",
        _ => "Unknown",
    }
}

fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(h) = std::env::var("USERPROFILE") {
            if !h.trim().is_empty() {
                return PathBuf::from(h.trim());
            }
        }
    }
    if let Ok(h) = std::env::var("HOME") {
        if !h.trim().is_empty() {
            return PathBuf::from(h.trim());
        }
    }
    PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default())
}

pub fn expand_user_home(raw: &str) -> PathBuf {
    let p = raw.trim();
    if p == "~" {
        return home_dir();
    }
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(p)
}

fn private_dir() -> PathBuf {
    for k in ["GATEWAY_HOME", "GATEWAY_DATA_DIR"] {
        if let Ok(v) = std::env::var(k) {
            if !v.trim().is_empty() {
                return PathBuf::from(v.trim());
            }
        }
    }
    home_dir().join(paths::DEFAULT_DIR_NAME)
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn opencode_config_path() -> PathBuf {
    if let Some(cfg) = env_non_empty("OPENCODE_CONFIG") {
        return PathBuf::from(cfg);
    }
    if let Some(dir) = env_non_empty("OPENCODE_CONFIG_DIR") {
        let base = PathBuf::from(dir);
        let j = base.join("opencode.json");
        if j.exists() {
            return j;
        }
        let jc = base.join("opencode.jsonc");
        if jc.exists() {
            return jc;
        }
        return j;
    }
    let base = env_non_empty("XDG_CONFIG_HOME")
        .map(|x| PathBuf::from(x).join("opencode"))
        .unwrap_or_else(|| home_dir().join(".config").join("opencode"));
    let primary = base.join("opencode.json");
    if primary.exists() {
        return primary;
    }
    let jsonc = base.join("opencode.jsonc");
    if jsonc.exists() {
        return jsonc;
    }
    primary
}

fn claude_settings_dir() -> PathBuf {
    env_non_empty("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".claude"))
}

pub fn mcp_agent_config_path(agent_id: &str) -> PathBuf {
    match normalize_agent_id(agent_id).as_str() {
        "codex" => env_non_empty("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".codex"))
            .join("config.toml"),
        "claude" => env_non_empty("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(home_dir)
            .join(".claude.json"),
        "opencode" => opencode_config_path(),
        "agy" => home_dir().join(".gemini").join("config").join("mcp_config.json"),
        "pi" => env_non_empty("PI_CODING_AGENT_DIR")
            .map(|p| expand_user_home(&p))
            .unwrap_or_else(|| home_dir().join(".pi").join("agent"))
            .join("mcp.json"),
        "openclaw" => {
            if let Some(p) = env_non_empty("OPENCLAW_CONFIG_PATH") {
                PathBuf::from(p)
            } else if let Some(d) = env_non_empty("OPENCLAW_STATE_DIR") {
                PathBuf::from(d).join("openclaw.json")
            } else {
                home_dir().join(".openclaw").join("openclaw.json")
            }
        }
        "hermes" => env_non_empty("HERMES_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir().join(".hermes"))
            .join("config.yaml"),
        _ => PathBuf::new(),
    }
}

pub fn mcp_agent_detected(agent_id: &str) -> bool {
    let id = normalize_agent_id(agent_id);
    let p = mcp_agent_config_path(&id);
    if p.as_os_str().is_empty() {
        return false;
    }
    if p.exists() {
        return true;
    }
    let dir = if id == "claude" {
        claude_settings_dir()
    } else {
        p.parent().map(|d| d.to_path_buf()).unwrap_or_default()
    };
    dir.is_dir()
}

fn mcp_json_servers_path(id: &str) -> &'static [&'static str] {
    match id {
        "opencode" => &["mcp"],
        "openclaw" => &["mcp", "servers"],
        _ => &["mcpServers"],
    }
}

fn split_utf8_bom(data: &[u8]) -> (&[u8], bool) {
    if let Some(rest) = data.strip_prefix(UTF8_BOM) {
        (rest, true)
    } else {
        (data, false)
    }
}

fn write_file_atomic(target: &Path, content: &[u8]) -> Result<(), String> {
    let parent = target.parent().ok_or_else(|| "missing parent dir".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let _ = paths::chmod(parent, 0o700);
    let tmp_name = format!(
        ".{}.tmp-{}",
        target.file_name().and_then(|s| s.to_str()).unwrap_or("cfg"),
        now_unix()
    );
    let tmp = parent.join(tmp_name);
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(content).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    let _ = paths::chmod_0600(&tmp);
    std::fs::rename(&tmp, target).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })?;
    let _ = paths::chmod_0600(target);
    Ok(())
}

fn resolve_writable_target(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn archive_mcp_config_first_write(id: &str, raw: &[u8], has_bom: bool) -> Result<(), String> {
    let backup_dir = private_dir().join("mcp_backups");
    std::fs::create_dir_all(&backup_dir).map_err(|e| e.to_string())?;
    let _ = paths::chmod(&backup_dir, 0o700);
    let bak = backup_dir.join(format!("{id}.orig"));
    if !bak.exists() {
        let mut orig = Vec::with_capacity(raw.len() + 3);
        if has_bom {
            orig.extend_from_slice(UTF8_BOM);
        }
        orig.extend_from_slice(raw);
        write_file_atomic(&bak, &orig)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// JSONC parser (strips //, /* */ comments and trailing commas safely)
// ---------------------------------------------------------------------------

fn strip_jsonc(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_str = false;
    let mut esc = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            out.push(b);
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push(b'\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        out.push(b);
        i += 1;
    }
    // Second pass: drop trailing commas before `}` or `]` outside strings.
    let mut clean = Vec::with_capacity(out.len());
    let mut j = 0;
    in_str = false;
    esc = false;
    while j < out.len() {
        let b = out[j];
        if in_str {
            clean.push(b);
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            j += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            clean.push(b);
            j += 1;
            continue;
        }
        if b == b',' {
            let mut k = j + 1;
            while k < out.len() && matches!(out[k], b' ' | b'\t' | b'\r' | b'\n') {
                k += 1;
            }
            if k < out.len() && (out[k] == b'}' || out[k] == b']') {
                j += 1;
                continue;
            }
        }
        clean.push(b);
        j += 1;
    }
    String::from_utf8_lossy(&clean).into_owned()
}

fn parse_jsonc_object(raw: &[u8]) -> Result<Map<String, Value>, String> {
    let cleaned = strip_jsonc(raw);
    let val: Value = serde_json::from_str(&cleaned).map_err(|e| format!("invalid JSON/JSONC: {e}"))?;
    match val {
        Value::Object(m) => Ok(m),
        _ => Err("JSON/JSONC root must be an object".to_string()),
    }
}

// ---------------------------------------------------------------------------
// TOML helpers for Codex config.toml
// ---------------------------------------------------------------------------

fn toml_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn toml_key(k: &str) -> String {
    if !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        k.to_string()
    } else {
        toml_quote(k)
    }
}

/// Remove a TOML table section `[header]` and all its subtables `[header.*]`.
fn remove_toml_section(content: &str, header: &str) -> String {
    let sub_prefix = format!("{}.", header.trim_end_matches(']'));
    let mut out: Vec<&str> = Vec::new();
    let mut skipping = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && !trimmed.starts_with("[[") {
            if let Some(end) = trimmed.find(']') {
                let sec = &trimmed[..=end];
                let norm = sec.to_string();
                if norm == header || norm.starts_with(&sub_prefix) {
                    skipping = true;
                    continue;
                }
                skipping = false;
            }
        } else if trimmed.starts_with("[[") {
            skipping = false;
        }
        if !skipping {
            out.push(line);
        }
    }
    let mut res = out.join("\n");
    if !res.is_empty() && !res.ends_with('\n') {
        res.push('\n');
    }
    res
}

fn render_codex_mcp_server(spec: &MCPServerSpec) -> String {
    let mut sb = String::new();
    sb.push_str(&format!("[mcp_servers.{}]\n", spec.name));
    if spec.transport == MCP_TRANSPORT_HTTP {
        sb.push_str(&format!("url = {}\n", toml_quote(spec.url.trim())));
    } else {
        sb.push_str(&format!("command = {}\n", toml_quote(spec.command.trim())));
        if !spec.args.is_empty() {
            let parts: Vec<String> = spec.args.iter().map(|a| toml_quote(a)).collect();
            sb.push_str(&format!("args = [{}]\n", parts.join(", ")));
        }
    }
    if spec.transport == MCP_TRANSPORT_STDIO {
        if let Some(env) = &spec.env {
            if !env.is_empty() {
                sb.push_str(&format!("\n[mcp_servers.{}.env]\n", spec.name));
                for (k, v) in env {
                    sb.push_str(&format!("{} = {}\n", toml_key(k), toml_quote(v)));
                }
            }
        }
    }
    if spec.transport == MCP_TRANSPORT_HTTP {
        if let Some(headers) = &spec.headers {
            if !headers.is_empty() {
                sb.push_str(&format!("\n[mcp_servers.{}.http_headers]\n", spec.name));
                for (k, v) in headers {
                    sb.push_str(&format!("{} = {}\n", toml_key(k), toml_quote(v)));
                }
            }
        }
    }
    sb
}

// ---------------------------------------------------------------------------
// YAML helpers for Hermes config.yaml (comment-preserving, fail-closed)
// ---------------------------------------------------------------------------

const HERMES_MCP_KEY: &str = "mcp_servers";

fn yaml_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

fn yaml_key(k: &str) -> String {
    if !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
    {
        k.to_string()
    } else {
        yaml_quote(k)
    }
}

fn is_yaml_blank_or_comment(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.starts_with('#')
}

fn leading_indent(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        serde_json::from_str::<String>(s).unwrap_or_else(|_| s[1..s.len() - 1].to_string())
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].replace("''", "'")
    } else {
        s.to_string()
    }
}

fn strip_yaml_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut esc = false;
    for i in 0..bytes.len() {
        let b = bytes[i];
        if in_double {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'#' && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            return s[..i].trim_end();
        }
    }
    s.trim_end()
}

fn split_yaml_kv(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("- ") {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut esc = false;
    let mut colon = None;
    for i in 0..bytes.len() {
        let b = bytes[i];
        if in_double {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b':' && (i + 1 == bytes.len() || bytes[i + 1] == b' ' || bytes[i + 1] == b'\t') {
            colon = Some(i);
            break;
        }
    }
    let idx = colon?;
    let k = unquote_yaml_scalar(&trimmed[..idx]);
    let v = strip_yaml_inline_comment(trimmed[idx + 1..].trim()).to_string();
    Some((k, v))
}

fn validate_simple_yaml(raw: &[u8]) -> Result<(), String> {
    let s = std::str::from_utf8(raw).map_err(|e| format!("invalid UTF-8: {e}"))?;
    for (i, line) in s.lines().enumerate() {
        if line.contains('\t') && line.starts_with('\t') {
            return Err(format!("line {}: tab indentation not supported", i + 1));
        }
        if is_yaml_blank_or_comment(line) {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.starts_with("---") || trimmed.starts_with("...") || trimmed.starts_with("- ") {
            continue;
        }
        if split_yaml_kv(trimmed).is_none() && !trimmed.ends_with(':') {
            return Err(format!("line {}: invalid YAML mapping syntax", i + 1));
        }
    }
    Ok(())
}

fn split_yaml_flow(inner: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut esc = false;
    let chars: Vec<char> = inner.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_double {
            cur.push(ch);
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            cur.push(ch);
            if ch == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    cur.push('\'');
                    i += 1;
                } else {
                    in_single = false;
                }
            }
        } else {
            match ch {
                '"' => {
                    in_double = true;
                    cur.push(ch);
                }
                '\'' => {
                    in_single = true;
                    cur.push(ch);
                }
                '[' | '{' => {
                    depth += 1;
                    cur.push(ch);
                }
                ']' | '}' => {
                    depth = depth.saturating_sub(1);
                    cur.push(ch);
                }
                ',' if depth == 0 => {
                    let t = cur.trim();
                    if !t.is_empty() {
                        parts.push(t.to_string());
                    }
                    cur.clear();
                }
                _ => cur.push(ch),
            }
        }
        i += 1;
    }
    let t = cur.trim();
    if !t.is_empty() {
        parts.push(t.to_string());
    }
    parts
}

fn parse_yaml_flow_list(raw: &str) -> Vec<String> {
    let s = raw.trim();
    let inner = s.strip_prefix('[').and_then(|x| x.strip_suffix(']')).unwrap_or(s);
    split_yaml_flow(inner)
        .into_iter()
        .map(|it| unquote_yaml_scalar(&it))
        .collect()
}

fn parse_yaml_flow_map(raw: &str) -> BTreeMap<String, String> {
    let s = raw.trim();
    let inner = s.strip_prefix('{').and_then(|x| x.strip_suffix('}')).unwrap_or(s);
    let mut out = BTreeMap::new();
    for part in split_yaml_flow(inner) {
        if let Some((k, v)) = split_yaml_kv(&part) {
            out.insert(k, unquote_yaml_scalar(&v));
        }
    }
    out
}

struct HermesSection {
    found: bool,
    hdr: usize,
    scalar: String,
    last_child: usize,
    child_indent: usize,
}

struct HermesEntry {
    name: String,
    start: usize,
    end: usize,
}

fn locate_hermes_section(lines: &[String]) -> HermesSection {
    for (i, line) in lines.iter().enumerate() {
        if is_yaml_blank_or_comment(line) || leading_indent(line) != 0 {
            continue;
        }
        if let Some((k, v)) = split_yaml_kv(line) {
            if k == HERMES_MCP_KEY {
                let mut sec = HermesSection {
                    found: true,
                    hdr: i,
                    scalar: v,
                    last_child: i,
                    child_indent: 0,
                };
                for (j, next_line) in lines.iter().enumerate().skip(i + 1) {
                    if is_yaml_blank_or_comment(next_line) {
                        continue;
                    }
                    let ind = leading_indent(next_line);
                    if ind == 0 {
                        break;
                    }
                    sec.last_child = j;
                    if sec.child_indent == 0 {
                        sec.child_indent = ind;
                    }
                }
                return sec;
            }
        }
    }
    HermesSection {
        found: false,
        hdr: 0,
        scalar: String::new(),
        last_child: 0,
        child_indent: 0,
    }
}

fn hermes_entries(lines: &[String], sec: &HermesSection) -> Vec<HermesEntry> {
    let mut out: Vec<HermesEntry> = Vec::new();
    for j in (sec.hdr + 1)..=sec.last_child {
        if j >= lines.len() {
            break;
        }
        let line = &lines[j];
        if is_yaml_blank_or_comment(line) || leading_indent(line) != sec.child_indent {
            continue;
        }
        if let Some((k, _)) = split_yaml_kv(line) {
            if let Some(prev) = out.last_mut() {
                let mut end = j;
                while end - 1 > prev.start && is_yaml_blank_or_comment(&lines[end - 1]) {
                    end -= 1;
                }
                prev.end = end;
            }
            out.push(HermesEntry {
                name: k,
                start: j,
                end: sec.last_child + 1,
            });
        }
    }
    out
}

fn parse_hermes_entry(lines: &[String], e: &HermesEntry) -> Option<MCPServerSpec> {
    let mut spec = MCPServerSpec {
        name: e.name.clone(),
        ..Default::default()
    };
    if let Some((_, inline)) = lines.get(e.start).and_then(|l| split_yaml_kv(l)) {
        if inline.starts_with('{') && inline.ends_with('}') {
            for part in split_yaml_flow(&inline[1..inline.len() - 1]) {
                if let Some((k, v)) = split_yaml_kv(&part) {
                    match k.as_str() {
                        "command" => spec.command = unquote_yaml_scalar(&v),
                        "url" => spec.url = unquote_yaml_scalar(&v),
                        "args" if v.starts_with('[') => spec.args = parse_yaml_flow_list(&v),
                        "env" if v.starts_with('{') => {
                            let m = parse_yaml_flow_map(&v);
                            if !m.is_empty() {
                                spec.env = Some(m);
                            }
                        }
                        "headers" | "http_headers" if v.starts_with('{') => {
                            let m = parse_yaml_flow_map(&v);
                            if !m.is_empty() {
                                spec.headers = Some(m);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let body = if e.start + 1 < e.end && e.end <= lines.len() {
        &lines[e.start + 1..e.end]
    } else {
        &[]
    };
    let mut field_indent: Option<usize> = None;
    let mut i = 0;
    while i < body.len() {
        let line = &body[i];
        if is_yaml_blank_or_comment(line) {
            i += 1;
            continue;
        }
        let ind = leading_indent(line);
        let fi = *field_indent.get_or_insert(ind);
        let Some((key, raw)) = split_yaml_kv(line) else {
            i += 1;
            continue;
        };
        if ind != fi {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let mut children = Vec::new();
        while j < body.len() {
            let cl = &body[j];
            if is_yaml_blank_or_comment(cl) {
                j += 1;
                continue;
            }
            let ci = leading_indent(cl);
            if ci > fi || (ci == fi && cl.trim().starts_with("- ")) {
                children.push(cl.as_str());
                j += 1;
                continue;
            }
            break;
        }
        match key.as_str() {
            "command" => spec.command = unquote_yaml_scalar(&raw),
            "url" => spec.url = unquote_yaml_scalar(&raw),
            "args" => {
                if raw.starts_with('[') {
                    spec.args = parse_yaml_flow_list(&raw);
                } else {
                    for cl in children {
                        if let Some(rest) = cl.trim().strip_prefix("- ") {
                            spec.args.push(unquote_yaml_scalar(strip_yaml_inline_comment(rest.trim())));
                        }
                    }
                }
            }
            "env" | "headers" | "http_headers" => {
                let m = if raw.starts_with('{') {
                    parse_yaml_flow_map(&raw)
                } else {
                    let mut map = BTreeMap::new();
                    for cl in children {
                        if let Some((k, v)) = split_yaml_kv(cl) {
                            map.insert(k, unquote_yaml_scalar(&v));
                        }
                    }
                    map
                };
                if !m.is_empty() {
                    if key == "env" {
                        spec.env = Some(m);
                    } else {
                        spec.headers = Some(m);
                    }
                }
            }
            _ => {}
        }
        i = j;
    }
    if !spec.url.trim().is_empty() {
        spec.transport = MCP_TRANSPORT_HTTP.to_string();
    } else if !spec.command.trim().is_empty() {
        spec.transport = MCP_TRANSPORT_STDIO.to_string();
    } else {
        return None;
    }
    validate_mcp_server_name(&spec.name).ok()?;
    Some(spec)
}

fn parse_hermes_mcp_specs(raw: &[u8]) -> Result<Vec<MCPServerSpec>, String> {
    validate_simple_yaml(raw).map_err(|e| format!("malformed Hermes config.yaml: {e}"))?;
    let s = String::from_utf8_lossy(raw);
    let lines: Vec<String> = s.lines().map(|l| l.to_string()).collect();
    let sec = locate_hermes_section(&lines);
    if !sec.found || sec.child_indent == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for e in hermes_entries(&lines, &sec) {
        if let Some(sp) = parse_hermes_entry(&lines, &e) {
            out.push(sp);
        }
    }
    Ok(out)
}

fn render_hermes_entry(spec: &MCPServerSpec, ci: &str) -> Vec<String> {
    let ci2 = format!("{ci}  ");
    let ci3 = format!("{ci2}  ");
    let mut lines = vec![format!("{ci}{}:", yaml_key(&spec.name))];
    let push_map = |lines: &mut Vec<String>, key: &str, m: &Option<BTreeMap<String, String>>| {
        if let Some(map) = m {
            if !map.is_empty() {
                lines.push(format!("{ci2}{key}:"));
                for (k, v) in map {
                    lines.push(format!("{ci3}{}: {}", yaml_key(k), yaml_quote(v)));
                }
            }
        }
    };
    if spec.transport == MCP_TRANSPORT_HTTP {
        lines.push(format!("{ci2}url: {}", yaml_quote(spec.url.trim())));
        push_map(&mut lines, "headers", &spec.headers);
        return lines;
    }
    lines.push(format!("{ci2}command: {}", yaml_quote(spec.command.trim())));
    if !spec.args.is_empty() {
        let parts: Vec<String> = spec.args.iter().map(|a| yaml_quote(a)).collect();
        lines.push(format!("{ci2}args: [{}]", parts.join(", ")));
    }
    push_map(&mut lines, "env", &spec.env);
    lines
}

fn remove_hermes_entry_lines(lines: Vec<String>, name: &str) -> Result<(Vec<String>, bool), String> {
    let sec = locate_hermes_section(&lines);
    if !sec.found {
        return Ok((lines, false));
    }
    if !sec.scalar.is_empty() && !matches!(sec.scalar.as_str(), "{}" | "null" | "~") {
        return Err(format!(
            "refusing to modify Hermes config: unsupported inline {HERMES_MCP_KEY} value {:?}",
            sec.scalar
        ));
    }
    let entries = hermes_entries(&lines, &sec);
    for e in &entries {
        if e.name.eq_ignore_ascii_case(name) {
            let mut out = Vec::with_capacity(lines.len());
            out.extend_from_slice(&lines[..e.start]);
            out.extend_from_slice(&lines[e.end..]);
            if entries.len() == 1 {
                out.remove(sec.hdr);
            }
            return Ok((out, true));
        }
    }
    Ok((lines, false))
}

fn apply_hermes_yaml(raw: &[u8], spec: &MCPServerSpec) -> Result<Vec<u8>, String> {
    if !raw.iter().all(|b| b.is_ascii_whitespace()) {
        validate_simple_yaml(raw)
            .map_err(|e| format!("refusing to modify malformed Hermes config.yaml: {e}"))?;
    }
    let s = String::from_utf8_lossy(raw);
    let nl = if s.contains("\r\n") { "\r\n" } else { "\n" };
    let initial: Vec<String> = if s.is_empty() {
        Vec::new()
    } else {
        s.lines().map(|l| l.to_string()).collect()
    };
    let (lines, _) = remove_hermes_entry_lines(initial, &spec.name)?;
    let sec = locate_hermes_section(&lines);
    let mut out = Vec::new();
    if !sec.found {
        out.extend(lines);
        if out.last().map(|l| !l.trim().is_empty()).unwrap_or(false) {
            out.push(String::new());
        }
        out.push(format!("{HERMES_MCP_KEY}:"));
        out.extend(render_hermes_entry(spec, "  "));
    } else {
        let ci = if sec.child_indent == 0 {
            "  ".to_string()
        } else {
            " ".repeat(sec.child_indent)
        };
        let entry = render_hermes_entry(spec, &ci);
        let insert_at = sec.last_child + 1;
        out.extend_from_slice(&lines[..sec.hdr]);
        if !sec.scalar.is_empty() {
            out.push(format!("{HERMES_MCP_KEY}:"));
        } else {
            out.push(lines[sec.hdr].clone());
        }
        if sec.hdr + 1 <= insert_at && insert_at <= lines.len() {
            out.extend_from_slice(&lines[sec.hdr + 1..insert_at]);
        }
        out.extend(entry);
        if insert_at < lines.len() {
            out.extend_from_slice(&lines[insert_at..]);
        }
    }
    let mut res = out.join(nl);
    res.push_str(nl);
    let bytes = res.into_bytes();
    validate_simple_yaml(&bytes)
        .map_err(|e| format!("aborted Hermes MCP patch due to invalid YAML: {e}"))?;
    let parsed = parse_hermes_mcp_specs(&bytes)?;
    if let Some(got) = parsed.iter().find(|x| x.name.eq_ignore_ascii_case(&spec.name)) {
        if !specs_equivalent(got, spec) {
            return Err("aborted Hermes MCP patch: written entry failed read-back verification".into());
        }
        return Ok(bytes);
    }
    Err("aborted Hermes MCP patch: entry missing after write".into())
}

fn remove_hermes_yaml(raw: &[u8], name: &str) -> Result<Vec<u8>, String> {
    if raw.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(raw.to_vec());
    }
    validate_simple_yaml(raw)
        .map_err(|e| format!("refusing to modify malformed Hermes config.yaml: {e}"))?;
    let s = String::from_utf8_lossy(raw);
    let nl = if s.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<String> = s.lines().map(|l| l.to_string()).collect();
    let (out, removed) = remove_hermes_entry_lines(lines, name)?;
    if !removed {
        return Ok(raw.to_vec());
    }
    let mut res = out.join(nl);
    if !res.is_empty() {
        res.push_str(nl);
    }
    let bytes = res.into_bytes();
    validate_simple_yaml(&bytes)
        .map_err(|e| format!("aborted Hermes MCP removal due to invalid resulting YAML: {e}"))?;
    Ok(bytes)
}

// ---------------------------------------------------------------------------
// Generic agent config read / apply / remove
// ---------------------------------------------------------------------------

fn value_to_string_map(v: Option<&Value>) -> Option<BTreeMap<String, String>> {
    let obj = v?.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let mut out = BTreeMap::new();
    for (k, val) in obj {
        match val {
            Value::String(s) => {
                out.insert(k.clone(), s.clone());
            }
            Value::Null => {}
            other => {
                out.insert(k.clone(), other.to_string());
            }
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

fn value_to_string_vec(v: Option<&Value>) -> Vec<String> {
    let Some(arr) = v.and_then(|x| x.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .map(|it| match it {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .collect()
}

fn spec_from_generic_entry(name: &str, entry: &Map<String, Value>) -> Option<MCPServerSpec> {
    let typ = entry
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let url_str = ["url", "serverUrl", "httpUrl"]
        .iter()
        .filter_map(|k| entry.get(*k).and_then(|v| v.as_str()))
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();

    let mut spec = MCPServerSpec {
        name: name.to_string(),
        ..Default::default()
    };
    if typ == "local" {
        spec.transport = MCP_TRANSPORT_STDIO.to_string();
        let cmd = value_to_string_vec(entry.get("command"));
        if cmd.is_empty() {
            return None;
        }
        spec.command = cmd[0].clone();
        spec.args = cmd[1..].to_vec();
        spec.env = value_to_string_map(entry.get("environment"));
    } else if !url_str.is_empty()
        || matches!(typ.as_str(), "http" | "sse" | "remote" | "streamable-http")
    {
        if url_str.is_empty() {
            return None;
        }
        spec.transport = MCP_TRANSPORT_HTTP.to_string();
        spec.url = url_str;
        spec.headers = value_to_string_map(entry.get("headers"))
            .or_else(|| value_to_string_map(entry.get("http_headers")));
    } else {
        let cmd = entry
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if cmd.is_empty() {
            return None;
        }
        spec.transport = MCP_TRANSPORT_STDIO.to_string();
        spec.command = cmd;
        spec.args = value_to_string_vec(entry.get("args"));
        spec.env = value_to_string_map(entry.get("env"));
    }
    validate_mcp_server_name(name).ok()?;
    Some(spec)
}

fn specs_from_servers_map(servers: &Map<String, Value>) -> Vec<MCPServerSpec> {
    let mut names: Vec<&String> = servers.keys().collect();
    names.sort();
    let mut out = Vec::new();
    for n in names {
        if let Some(entry) = servers.get(n).and_then(|v| v.as_object()) {
            if let Some(sp) = spec_from_generic_entry(n, entry) {
                out.push(sp);
            }
        }
    }
    out
}

fn toml_value_to_json(v: &toml::Value) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn json_entry_for_agent(agent_id: &str, spec: &MCPServerSpec) -> Value {
    let id = normalize_agent_id(agent_id);
    let url = spec.url.trim();
    let stdio_obj = |with_type: bool| {
        let mut m = Map::new();
        if with_type {
            m.insert("type".into(), json!("stdio"));
        }
        m.insert("command".into(), json!(spec.command.trim()));
        if !spec.args.is_empty() {
            m.insert("args".into(), json!(spec.args));
        }
        if let Some(env) = &spec.env {
            if !env.is_empty() {
                m.insert("env".into(), json!(env));
            }
        }
        m
    };
    let with_headers = |mut m: Map<String, Value>| {
        if let Some(h) = &spec.headers {
            if !h.is_empty() {
                m.insert("headers".into(), json!(h));
            }
        }
        Value::Object(m)
    };
    match id.as_str() {
        "claude" => {
            if spec.transport == MCP_TRANSPORT_HTTP {
                let mut m = Map::new();
                m.insert("type".into(), json!("http"));
                m.insert("url".into(), json!(url));
                with_headers(m)
            } else {
                Value::Object(stdio_obj(true))
            }
        }
        "agy" => {
            if spec.transport == MCP_TRANSPORT_HTTP {
                let mut m = Map::new();
                m.insert("serverUrl".into(), json!(url));
                with_headers(m)
            } else {
                Value::Object(stdio_obj(false))
            }
        }
        "pi" => {
            if spec.transport == MCP_TRANSPORT_HTTP {
                let mut m = Map::new();
                m.insert("url".into(), json!(url));
                with_headers(m)
            } else {
                Value::Object(stdio_obj(false))
            }
        }
        "openclaw" => {
            if spec.transport == MCP_TRANSPORT_HTTP {
                let mut m = Map::new();
                m.insert("url".into(), json!(url));
                m.insert("transport".into(), json!("streamable-http"));
                with_headers(m)
            } else {
                Value::Object(stdio_obj(false))
            }
        }
        _ => {
            // opencode
            if spec.transport == MCP_TRANSPORT_HTTP {
                let mut m = Map::new();
                m.insert("type".into(), json!("remote"));
                m.insert("url".into(), json!(url));
                m.insert("enabled".into(), json!(true));
                with_headers(m)
            } else {
                let mut cmd = vec![spec.command.trim().to_string()];
                cmd.extend(spec.args.clone());
                let mut m = Map::new();
                m.insert("type".into(), json!("local"));
                m.insert("command".into(), json!(cmd));
                m.insert("enabled".into(), json!(true));
                if let Some(env) = &spec.env {
                    if !env.is_empty() {
                        m.insert("environment".into(), json!(env));
                    }
                }
                Value::Object(m)
            }
        }
    }
}

fn specs_from_agent_config(id: &str, raw: &[u8]) -> Result<Vec<MCPServerSpec>, String> {
    let (body, _) = split_utf8_bom(raw);
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Vec::new());
    }
    match id {
        "codex" => {
            let s = std::str::from_utf8(body).map_err(|e| format!("malformed Codex config.toml: {e}"))?;
            let parsed: toml::Value =
                toml::from_str(s).map_err(|e| format!("malformed Codex config.toml: {e}"))?;
            let json_val = toml_value_to_json(&parsed);
            let Some(servers) = json_val.get("mcp_servers").and_then(|v| v.as_object()) else {
                return Ok(Vec::new());
            };
            Ok(specs_from_servers_map(servers))
        }
        "hermes" => parse_hermes_mcp_specs(body),
        _ => {
            let root = parse_jsonc_object(body)
                .map_err(|e| format!("malformed {} config: {e}", mcp_agent_display_name(id)))?;
            let mut cur = &root;
            let path = mcp_json_servers_path(id);
            for key in path {
                let Some(next) = cur.get(*key).and_then(|v| v.as_object()) else {
                    return Ok(Vec::new());
                };
                cur = next;
            }
            Ok(specs_from_servers_map(cur))
        }
    }
}

pub fn read_agent_mcp_servers(agent_id: &str) -> Result<Vec<MCPServerSpec>, String> {
    let id = normalize_agent_id(agent_id);
    if !is_supported_mcp_agent(&id) {
        return Err(format!("automatic MCP setup is not supported for agent {agent_id:?}"));
    }
    let _g = agent_lock().lock().unwrap_or_else(|e| e.into_inner());
    let p = resolve_writable_target(&mcp_agent_config_path(&id));
    match std::fs::read(&p) {
        Ok(data) => specs_from_agent_config(&id, &data),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn find_agent_mcp_by_name(agent_id: &str, name: &str) -> Result<Option<MCPServerSpec>, String> {
    let specs = read_agent_mcp_servers(agent_id)?;
    Ok(specs.into_iter().find(|sp| sp.name.eq_ignore_ascii_case(name)))
}

fn mutate_agent_mcp<F>(agent_id: &str, mutate: F) -> Result<(), String>
where
    F: FnOnce(&[u8], bool) -> Result<Vec<u8>, String>,
{
    let id = normalize_agent_id(agent_id);
    let _g = agent_lock().lock().unwrap_or_else(|e| e.into_inner());
    let target = resolve_writable_target(&mcp_agent_config_path(&id));
    let (data_owned, existed) = match std::fs::read(&target) {
        Ok(d) => (d, true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), false),
        Err(e) => return Err(e.to_string()),
    };
    let (raw, has_bom) = split_utf8_bom(&data_owned);
    let updated = mutate(raw, existed)?;
    if existed && updated == raw {
        return Ok(());
    }
    if existed {
        archive_mcp_config_first_write(&id, raw, has_bom)?;
    }
    let mut final_bytes = Vec::with_capacity(updated.len() + 3);
    if has_bom {
        final_bytes.extend_from_slice(UTF8_BOM);
    }
    final_bytes.extend_from_slice(&updated);
    write_file_atomic(&target, &final_bytes)
}

fn set_json_path(root: &mut Map<String, Value>, path: &[&str], value: Value) {
    if path.is_empty() {
        return;
    }
    if path.len() == 1 {
        root.insert(path[0].to_string(), value);
        return;
    }
    let entry = root
        .entry(path[0].to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    if let Value::Object(sub) = entry {
        set_json_path(sub, &path[1..], value);
    }
}

fn delete_json_path_and_prune(root: &mut Map<String, Value>, path: &[&str]) -> bool {
    if path.is_empty() {
        return false;
    }
    if path.len() == 1 {
        return root.remove(path[0]).is_some();
    }
    let removed = if let Some(Value::Object(sub)) = root.get_mut(path[0]) {
        delete_json_path_and_prune(sub, &path[1..])
    } else {
        return false;
    };
    if let Some(Value::Object(sub)) = root.get(path[0]) {
        if sub.is_empty() {
            root.remove(path[0]);
        }
    }
    removed
}

pub fn apply_mcp_server(agent_id: &str, mut spec: MCPServerSpec) -> Result<(), String> {
    let id = normalize_agent_id(agent_id);
    if !is_supported_mcp_agent(&id) {
        return Err(format!("automatic MCP setup is not supported for agent {agent_id:?}"));
    }
    spec.name = spec.name.trim().to_string();
    spec.transport = spec.transport.trim().to_ascii_lowercase();
    spec.validate()?;

    mutate_agent_mcp(&id, |raw, existed| match id.as_str() {
        "codex" => {
            let content = std::str::from_utf8(raw)
                .map_err(|e| format!("refusing to modify malformed Codex config.toml: {e}"))?;
            if existed && !content.trim().is_empty() {
                let _: toml::Value = toml::from_str(content)
                    .map_err(|e| format!("refusing to modify malformed Codex config.toml: {e}"))?;
            }
            let mut next = remove_toml_section(content, &format!("[mcp_servers.{}]", spec.name));
            next = next.trim_end_matches('\n').to_string();
            if !next.is_empty() {
                next.push_str("\n\n");
            }
            next.push_str(&render_codex_mcp_server(&spec));
            let _: toml::Value = toml::from_str(&next)
                .map_err(|e| format!("aborted Codex MCP patch due to invalid TOML: {e}"))?;
            Ok(next.into_bytes())
        }
        "hermes" => apply_hermes_yaml(raw, &spec),
        _ => {
            let mut root = if !existed || raw.iter().all(|b| b.is_ascii_whitespace()) {
                Map::new()
            } else {
                parse_jsonc_object(raw)
                    .map_err(|e| format!("refusing to modify malformed JSON/JSONC config: {e}"))?
            };
            let mut full_path: Vec<&str> = mcp_json_servers_path(&id).to_vec();
            full_path.push(spec.name.as_str());
            set_json_path(&mut root, &full_path, json_entry_for_agent(&id, &spec));
            let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
                .map_err(|e| format!("failed to serialize config: {e}"))?;
            rendered.push('\n');
            Ok(rendered.into_bytes())
        }
    })
}

pub fn remove_mcp_server_by_name(agent_id: &str, name: &str) -> Result<(), String> {
    let id = normalize_agent_id(agent_id);
    if !is_supported_mcp_agent(&id) {
        return Err(format!("automatic MCP setup is not supported for agent {agent_id:?}"));
    }
    let name = name.trim();
    validate_mcp_server_name(name)?;
    let target = resolve_writable_target(&mcp_agent_config_path(&id));
    if !target.exists() {
        return Ok(());
    }
    mutate_agent_mcp(&id, |raw, existed| {
        if !existed || raw.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(raw.to_vec());
        }
        match id.as_str() {
            "codex" => {
                let content = std::str::from_utf8(raw)
                    .map_err(|e| format!("refusing to modify malformed Codex TOML: {e}"))?;
                let _: toml::Value = toml::from_str(content)
                    .map_err(|e| format!("refusing to modify malformed Codex TOML: {e}"))?;
                let updated = remove_toml_section(content, &format!("[mcp_servers.{name}]"));
                let _: toml::Value = toml::from_str(&updated)
                    .map_err(|e| format!("aborted MCP removal due to invalid resulting TOML: {e}"))?;
                Ok(updated.into_bytes())
            }
            "hermes" => remove_hermes_yaml(raw, name),
            _ => {
                let mut root = parse_jsonc_object(raw)
                    .map_err(|e| format!("refusing to modify malformed JSON/JSONC config: {e}"))?;
                let mut full_path: Vec<&str> = mcp_json_servers_path(&id).to_vec();
                full_path.push(name);
                if !delete_json_path_and_prune(&mut root, &full_path) {
                    return Ok(raw.to_vec());
                }
                let mut rendered = serde_json::to_string_pretty(&Value::Object(root))
                    .map_err(|e| format!("failed to serialize config: {e}"))?;
                rendered.push('\n');
                Ok(rendered.into_bytes())
            }
        }
    })
}

pub fn apply_agent_mcp(agent_id: &str, mcp_url: &str, api_key: &str) -> Result<(), String> {
    let mut spec = MCPServerSpec {
        name: BUILTIN_MCP_NAME.to_string(),
        transport: MCP_TRANSPORT_HTTP.to_string(),
        url: mcp_url.trim().to_string(),
        ..Default::default()
    };
    let key = api_key.trim();
    if !key.is_empty() {
        let mut h = BTreeMap::new();
        h.insert("Authorization".to_string(), format!("Bearer {key}"));
        spec.headers = Some(h);
    }
    apply_mcp_server(agent_id, spec)
}

pub fn remove_agent_mcp(agent_id: &str) -> Result<(), String> {
    remove_mcp_server_by_name(agent_id, BUILTIN_MCP_NAME)
}

pub fn list_mcp_statuses() -> Vec<MCPAgentStatus> {
    supported_mcp_agents()
        .iter()
        .map(|id| {
            let p = mcp_agent_config_path(id);
            let mut st = MCPAgentStatus {
                id: (*id).to_string(),
                name: mcp_agent_display_name(id).to_string(),
                config_path: p.to_string_lossy().into_owned(),
                supported: true,
                configured: false,
                detected: mcp_agent_detected(id),
                url: String::new(),
            };
            if let Ok(specs) = read_agent_mcp_servers(id) {
                if let Some(sp) = specs.into_iter().find(|s| s.name == BUILTIN_MCP_NAME) {
                    st.configured = true;
                    st.url = sp.url;
                }
            }
            st
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Text / CLI command parser for Import (never executes a shell!)
// ---------------------------------------------------------------------------

fn split_shell_words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut esc = false;
    for ch in line.chars() {
        if esc {
            cur.push(ch);
            esc = false;
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
        } else if in_double {
            if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                cur.push(ch);
            }
        } else {
            match ch {
                '\\' => esc = true,
                '\'' => in_single = true,
                '"' => in_double = true,
                ' ' | '\t' | '\r' | '\n' => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(ch),
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '_');
    trimmed.chars().take(64).collect()
}

fn infer_mcp_name_from_args(cmd: &str, args: &[String]) -> String {
    for a in args {
        if a.starts_with('-') || a.starts_with('/') || a.contains("://") {
            continue;
        }
        let mut seg = a.rsplit('/').next().unwrap_or(a.as_str());
        if let Some(at) = seg.find('@') {
            if at > 0 {
                seg = &seg[..at];
            }
        }
        seg = seg
            .strip_prefix("mcp-server-")
            .or_else(|| seg.strip_prefix("server-"))
            .unwrap_or(seg);
        seg = seg.strip_suffix("-mcp").unwrap_or(seg);
        let s = sanitize_slug(seg);
        if validate_mcp_server_name(&s).is_ok() {
            return s;
        }
    }
    let base = Path::new(cmd)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mcp-server");
    let s = sanitize_slug(base);
    if validate_mcp_server_name(&s).is_ok() {
        s
    } else {
        "mcp-server".to_string()
    }
}

fn parse_mcp_command_text(text: &str) -> Option<Vec<MCPServerSpec>> {
    let joined = text.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut words = split_shell_words(joined.trim());
    if words.len() < 2 {
        return None;
    }
    if words[0] == "$" || words[0] == ">" {
        words.remove(0);
        if words.len() < 2 {
            return None;
        }
    }
    if (words[0] == "claude" || words[0] == "codex")
        && words.len() >= 4
        && words[1] == "mcp"
        && words[2] == "add"
    {
        let rest = &words[3..];
        let mut env = BTreeMap::new();
        let mut headers = BTreeMap::new();
        let mut transport = String::new();
        let mut url_flag = String::new();
        let mut pos = Vec::new();
        let mut after_dash: Vec<String> = Vec::new();
        let mut i = 0;
        while i < rest.len() {
            let w = &rest[i];
            if w == "--" {
                after_dash = rest[i + 1..].to_vec();
                break;
            }
            if (w == "--transport" || w == "-t") && i + 1 < rest.len() {
                transport = rest[i + 1].to_ascii_lowercase();
                i += 2;
                continue;
            }
            if (w == "--env" || w == "-e") && i + 1 < rest.len() {
                if let Some((k, v)) = rest[i + 1].split_once('=') {
                    env.insert(k.trim().to_string(), v.to_string());
                }
                i += 2;
                continue;
            }
            if (w == "--header" || w == "-H") && i + 1 < rest.len() {
                if let Some((k, v)) = rest[i + 1].split_once(':') {
                    headers.insert(k.trim().to_string(), v.trim().to_string());
                }
                i += 2;
                continue;
            }
            if w == "--url" && i + 1 < rest.len() {
                url_flag = rest[i + 1].trim().to_string();
                transport = MCP_TRANSPORT_HTTP.to_string();
                i += 2;
                continue;
            }
            if (w == "--scope" || w == "-s") && i + 1 < rest.len() {
                i += 2;
                continue;
            }
            if w.starts_with('-') {
                i += 1;
                continue;
            }
            pos.push(w.clone());
            i += 1;
        }
        let name = pos.first()?.clone();
        validate_mcp_server_name(&name).ok()?;
        if !url_flag.is_empty() {
            let spec = MCPServerSpec {
                name,
                transport: MCP_TRANSPORT_HTTP.to_string(),
                url: url_flag,
                headers: if headers.is_empty() { None } else { Some(headers) },
                ..Default::default()
            };
            if spec.validate().is_ok() {
                return Some(vec![spec]);
            }
            return None;
        }
        if !after_dash.is_empty() {
            return Some(vec![MCPServerSpec {
                name,
                transport: MCP_TRANSPORT_STDIO.to_string(),
                command: after_dash[0].clone(),
                args: after_dash[1..].to_vec(),
                env: if env.is_empty() { None } else { Some(env) },
                ..Default::default()
            }]);
        }
        if pos.len() >= 2
            && (pos[1].starts_with("http://")
                || pos[1].starts_with("https://")
                || transport == "http"
                || transport == "sse")
        {
            let spec = MCPServerSpec {
                name,
                transport: MCP_TRANSPORT_HTTP.to_string(),
                url: pos[1].clone(),
                headers: if headers.is_empty() { None } else { Some(headers) },
                ..Default::default()
            };
            if spec.validate().is_ok() {
                return Some(vec![spec]);
            }
            return None;
        }
        if pos.len() >= 2 {
            return Some(vec![MCPServerSpec {
                name,
                transport: MCP_TRANSPORT_STDIO.to_string(),
                command: pos[1].clone(),
                args: pos[2..].to_vec(),
                env: if env.is_empty() { None } else { Some(env) },
                ..Default::default()
            }]);
        }
        return None;
    }

    let base = Path::new(&words[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if matches!(
        base,
        "npx" | "uvx" | "pnpx" | "bunx" | "docker" | "node" | "python" | "python3"
    ) {
        return Some(vec![MCPServerSpec {
            name: infer_mcp_name_from_args(&words[0], &words[1..]),
            transport: MCP_TRANSPORT_STDIO.to_string(),
            command: words[0].clone(),
            args: words[1..].to_vec(),
            ..Default::default()
        }]);
    }
    None
}

pub fn parse_mcp_servers_text(text: &str) -> Result<Vec<MCPServerSpec>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty MCP configuration text".into());
    }
    if trimmed.starts_with('{') {
        let root = parse_jsonc_object(trimmed.as_bytes())?;
        for key in ["mcpServers", "mcp", "servers", "mcp_servers"] {
            if let Some(obj) = root.get(key).and_then(|v| v.as_object()) {
                return Ok(specs_from_servers_map(obj));
            }
        }
        let specs = specs_from_servers_map(&root);
        if !specs.is_empty() {
            return Ok(specs);
        }
        return Err("no MCP servers found in JSON (expected an mcpServers/mcp object)".into());
    }
    if let Ok(parsed) = toml::from_str::<toml::Value>(trimmed) {
        let j = toml_value_to_json(&parsed);
        if let Some(obj) = j.get("mcp_servers").and_then(|v| v.as_object()) {
            let specs = specs_from_servers_map(obj);
            if !specs.is_empty() {
                return Ok(specs);
            }
        }
    }
    if let Some(specs) = parse_mcp_command_text(trimmed) {
        return Ok(specs);
    }
    Err("unrecognized MCP configuration format (expected JSON, Codex TOML, or an npx/uvx/claude/codex mcp command)".into())
}

// ---------------------------------------------------------------------------
// SSRF guards (mirroring internal/mcphub/hub.go & mcp_registry_api.go)
// ---------------------------------------------------------------------------

fn is_hub_loopback_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    h.parse::<IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
}

fn ipv4_in_cidr(ip: Ipv4Addr, network: [u8; 4], prefix_len: u8) -> bool {
    let mask = if prefix_len == 0 {
        0
    } else {
        !0u32 << (32 - prefix_len)
    };
    (u32::from(ip) & mask) == (u32::from(Ipv4Addr::from(network)) & mask)
}

fn is_blocked_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() {
                return !allow_loopback;
            }
            v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || ipv4_in_cidr(v4, [0, 0, 0, 0], 8)
                || ipv4_in_cidr(v4, [100, 64, 0, 0], 10)
                || ipv4_in_cidr(v4, [169, 254, 0, 0], 16)
                || ipv4_in_cidr(v4, [240, 0, 0, 0], 4)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(mapped), allow_loopback);
            }
            if v6.is_loopback() {
                return !allow_loopback;
            }
            let seg = v6.segments();
            v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
                || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
                || (seg[0] == 0x0064 && seg[1] == 0xff9b) // 64:ff9b::/96 & /48 NAT64
                || v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)
        }
    }
}

fn clean_url_path(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

pub async fn validate_hub_target_url(raw_url: &str) -> Result<reqwest::Url, String> {
    let u = reqwest::Url::parse(raw_url.trim())
        .map_err(|_| "invalid upstream MCP URL".to_string())?;
    if u.scheme() != "http" && u.scheme() != "https" {
        return Err("invalid upstream MCP URL scheme (only http/https allowed)".into());
    }
    let host = u
        .host_str()
        .unwrap_or("")
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err("invalid upstream MCP URL host".into());
    }
    if matches!(
        host.as_str(),
        "metadata.google.internal" | "metadata" | "instance-data"
    ) {
        return Err("blocked cloud metadata host".into());
    }
    let clean_p = clean_url_path(u.path()).to_ascii_lowercase();
    if clean_p == "/mcp/hub" || clean_p.starts_with("/mcp/hub/") {
        return Err("blocked recursive /mcp/hub upstream URL".into());
    }
    let allow_loopback = is_hub_loopback_host(&host);
    if allow_loopback && (clean_p == "/api" || clean_p.starts_with("/api/")) {
        return Err("blocked loopback /api/ upstream MCP URL".into());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_blocked_ip(ip, allow_loopback) {
            return Err(format!("blocked upstream MCP IP {ip}"));
        }
        return Ok(u);
    }
    let port = u.port_or_known_default().unwrap_or(80);
    if let Ok(addrs) = tokio::net::lookup_host((host.as_str(), port)).await {
        for sa in addrs {
            let ip = sa.ip();
            if allow_loopback {
                if !ip.is_loopback() {
                    return Err(format!("blocked non-loopback resolution {ip} for localhost upstream"));
                }
            } else if is_blocked_ip(ip, false) {
                return Err(format!("blocked DNS resolution to private/internal IP {ip}"));
            }
        }
    }
    Ok(u)
}

pub async fn validate_external_https_url(raw_url: &str, allow_loopback_http: bool) -> Result<reqwest::Url, String> {
    let u = reqwest::Url::parse(raw_url.trim())
        .map_err(|_| "invalid outbound URL".to_string())?;
    let host = u
        .host_str()
        .unwrap_or("")
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err("invalid outbound URL host".into());
    }
    let allow_lb = allow_loopback_http && is_hub_loopback_host(&host);
    match u.scheme() {
        "https" => {}
        "http" if allow_lb => {}
        _ => return Err("outbound URL must use https://".into()),
    }
    if matches!(
        host.as_str(),
        "metadata.google.internal" | "metadata" | "instance-data"
    ) {
        return Err("blocked cloud metadata host".into());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_blocked_ip(ip, allow_lb) {
            return Err(format!("blocked outbound IP {ip}"));
        }
        return Ok(u);
    }
    let port = u.port_or_known_default().unwrap_or(443);
    if let Ok(addrs) = tokio::net::lookup_host((host.as_str(), port)).await {
        for sa in addrs {
            if is_blocked_ip(sa.ip(), allow_lb) {
                return Err(format!("blocked DNS resolution to private/internal IP {}", sa.ip()));
            }
        }
    }
    Ok(u)
}

fn build_same_origin_client(timeout: Duration, initial_origin: String) -> Result<reqwest::Client, String> {
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        if canonical_origin(attempt.url()) != initial_origin {
            return attempt.error("blocked cross-origin or scheme-changing redirect");
        }
        if let Some(host) = attempt.url().host_str() {
            let h = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
            if matches!(h.as_str(), "metadata.google.internal" | "metadata" | "instance-data") {
                return attempt.error("blocked metadata redirect");
            }
            if let Ok(ip) = h.parse::<IpAddr>() {
                if is_blocked_ip(ip, is_hub_loopback_host(&h)) {
                    return attempt.error("blocked private IP redirect");
                }
            }
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(policy)
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))
}

fn redact_upstream_error(msg: &str, url: &str, headers: &Option<BTreeMap<String, String>>) -> String {
    let mut out = msg.to_string();
    if let Ok(u) = reqwest::Url::parse(url) {
        let redacted = format!("{}://{}{}", u.scheme(), u.host_str().unwrap_or(""), u.path());
        out = out.replace(url, &redacted);
        if let Some(q) = u.query() {
            if !q.is_empty() {
                out = out.replace(q, "[REDACTED]");
            }
        }
        if let Some(pass) = u.password() {
            if !pass.is_empty() {
                out = out.replace(pass, "[REDACTED]");
            }
        }
    }
    if let Some(h) = headers {
        for v in h.values() {
            let t = v.trim();
            if t.len() >= 6 {
                out = out.replace(t, "[REDACTED]");
            }
        }
    }
    out
}

fn is_protected_protocol_header(k: &str) -> bool {
    matches!(
        k.trim().to_ascii_lowercase().as_str(),
        "host"
            | "content-length"
            | "content-type"
            | "accept"
            | "mcp-protocol-version"
            | "mcp-session-id"
            | "transfer-encoding"
    )
}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 shared helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RpcRequest {
    #[serde(default)]
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

fn rpc_error_resp(status: StatusCode, id: Value, code: i64, msg: &str) -> Response {
    (
        status,
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        })),
    )
        .into_response()
}

fn negotiate_protocol_version(params: Option<&Value>, header_ver: Option<&str>) -> &'static str {
    if let Some(v) = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(|v| v.as_str())
    {
        match v.trim() {
            "2024-11-05" => return "2024-11-05",
            "2025-03-26" => return "2025-03-26",
            "2025-06-18" => return "2025-06-18",
            _ => {}
        }
    }
    if let Some(v) = header_ver {
        match v.trim() {
            "2024-11-05" => return "2024-11-05",
            "2025-03-26" => return "2025-03-26",
            "2025-06-18" => return "2025-06-18",
            _ => {}
        }
    }
    MCP_DEFAULT_PROTOCOL_VERSION
}

fn tool_text_result(payload: &Value, is_error: bool) -> Value {
    let text = serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string());
    let mut obj = json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": payload,
    });
    if is_error {
        obj["isError"] = json!(true);
    }
    obj
}

fn tool_error_result(msg: &str) -> Value {
    json!({
        "isError": true,
        "content": [{ "type": "text", "text": msg }]
    })
}

fn tool_json_result(summary: &Value, extra_content: Vec<Value>) -> Value {
    let text = serde_json::to_string_pretty(summary).unwrap_or_else(|_| summary.to_string());
    let mut content = Vec::with_capacity(1 + extra_content.len());
    content.push(json!({ "type": "text", "text": text }));
    content.extend(extra_content);
    json!({
        "content": content,
        "structuredContent": summary,
    })
}

fn authenticate_mcp_endpoint(
    state: &ApiState,
    peer: SocketAddr,
    headers: &HeaderMap,
    query: Option<&str>,
    is_admin_alias: bool,
) -> Result<(), Response> {
    if is_admin_alias {
        return Ok(());
    }
    let is_local = peer.ip().is_loopback();
    let master = state.master_key();
    if !is_local && master.trim().is_empty() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": {
                    "message": "MCP endpoint requires a configured gateway API key for LAN access",
                    "type": "invalid_request_error",
                    "code": "mcp_lan_requires_api_key"
                }
            })),
        )
            .into_response());
    }
    let lapwing_tok = headers.get("x-lapwing-token").and_then(|v| v.to_str().ok());
    let token_ok = guard::lapwing_token_valid(lapwing_tok, &state.admin_token);
    if !token_ok {
        let query_key = query.and_then(|q| {
            q.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                if k == "key" { Some(v) } else { None }
            })
        });
        let allowed = guard::master_key_allows(
            &master,
            is_local,
            headers.get("authorization").and_then(|v| v.to_str().ok()),
            headers.get("x-api-key").and_then(|v| v.to_str().ok()),
            headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()),
            query_key,
        );
        if !allowed {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": {
                        "message": "Incorrect API key provided.",
                        "type": "invalid_request_error",
                        "code": "invalid_api_key"
                    }
                })),
            )
                .into_response());
        }
    }
    if state.paused.load(std::sync::atomic::Ordering::SeqCst) {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "message": "Gateway is paused",
                    "type": "server_error",
                    "code": "gateway_paused"
                }
            })),
        )
            .into_response());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Gateway MCP Server (/mcp, /mcp/lapwing, /api/mcp/rpc)
// ---------------------------------------------------------------------------

pub fn gateway_tool_definitions() -> Value {
    json!([
        {
            "name": "list_models",
            "description": "List models and virtual routes configured in the local OpenLapwing gateway, optionally filtered by modality (chat, image, audio_tts, audio_stt, music, video).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "modality": {
                        "type": "string",
                        "enum": ["chat", "image", "audio_tts", "audio_stt", "music", "video"],
                        "description": "Optional modality filter."
                    }
                }
            }
        },
        {
            "name": "generate_image",
            "description": "Generate one or more images via the local OpenLapwing gateway. By default saves outputs to ~/.lapwing/media/ and returns local file paths plus resource links to avoid bloating context with base64.",
            "inputSchema": {
                "type": "object",
                "required": ["prompt"],
                "properties": {
                    "prompt": { "type": "string", "description": "Text prompt describing the image to generate." },
                    "model": { "type": "string", "description": "Optional image model ID or route (defaults to auto)." },
                    "provider": { "type": "string", "description": "Optional explicit provider name." },
                    "size": { "type": "string", "description": "Image size such as 1024x1024, 1536x1024, or 1024x1536." },
                    "aspect_ratio": { "type": "string", "description": "Aspect ratio such as 1:1, 16:9, or 9:16." },
                    "n": { "type": "integer", "description": "Number of images to generate." },
                    "quality": { "type": "string", "description": "Optional quality hint (e.g. standard, hd, high)." },
                    "negative_prompt": { "type": "string", "description": "Optional negative prompt." },
                    "image_url": { "type": "string", "description": "Optional reference image URL." },
                    "return_base64": { "type": "boolean", "description": "If true, also inline a base64 image content block when size <= 2 MiB." }
                }
            }
        },
        {
            "name": "generate_speech",
            "description": "Synthesize speech (TTS) audio via the local OpenLapwing gateway. Saves the audio file to ~/.lapwing/media/ and returns its path and resource link.",
            "inputSchema": {
                "type": "object",
                "required": ["text"],
                "properties": {
                    "text": { "type": "string", "description": "Text to synthesize into speech." },
                    "model": { "type": "string", "description": "Optional TTS model ID (defaults to auto)." },
                    "provider": { "type": "string", "description": "Optional explicit provider name." },
                    "voice": { "type": "string", "description": "Voice name (e.g. alloy, Kore)." },
                    "format": { "type": "string", "description": "Audio format (mp3, wav, opus, aac, flac, pcm)." },
                    "speed": { "type": "number", "description": "Playback speed multiplier." },
                    "instructions": { "type": "string", "description": "Optional tone/style instructions." }
                }
            }
        },
        {
            "name": "transcribe_audio",
            "description": "Transcribe spoken audio (STT) into text via the local OpenLapwing gateway using an HTTP(S) audio_url or (on localhost) a local file_path.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "audio_url": { "type": "string", "description": "Public HTTP(S) URL to an audio file." },
                    "file_path": { "type": "string", "description": "Local audio file path (permitted on localhost MCP connections only)." },
                    "model": { "type": "string", "description": "Optional STT model ID (defaults to auto)." },
                    "provider": { "type": "string", "description": "Optional explicit provider name." },
                    "language": { "type": "string", "description": "Optional ISO language hint (e.g. en, zh)." },
                    "prompt": { "type": "string", "description": "Optional transcription context prompt." }
                }
            }
        },
        {
            "name": "generate_music",
            "description": "Generate music via the local OpenLapwing gateway (supports synchronous models like Lyria and asynchronous models like Suno/fal).",
            "inputSchema": {
                "type": "object",
                "required": ["prompt"],
                "properties": {
                    "prompt": { "type": "string", "description": "Description of the music to generate." },
                    "model": { "type": "string", "description": "Optional music model ID (defaults to auto)." },
                    "provider": { "type": "string", "description": "Optional explicit provider name." },
                    "title": { "type": "string", "description": "Optional track title." },
                    "style": { "type": "string", "description": "Optional genre/style tags." },
                    "lyrics": { "type": "string", "description": "Optional lyrics." },
                    "instrumental": { "type": "boolean", "description": "Generate instrumental only." },
                    "negative_prompt": { "type": "string", "description": "Elements to avoid." },
                    "duration": { "type": "integer", "description": "Optional duration in seconds." }
                }
            }
        },
        {
            "name": "generate_video",
            "description": "Submit an asynchronous video generation job via the local OpenLapwing gateway. Returns a task_id that can be polled with get_media_task.",
            "inputSchema": {
                "type": "object",
                "required": ["prompt"],
                "properties": {
                    "prompt": { "type": "string", "description": "Video prompt." },
                    "model": { "type": "string", "description": "Optional video model ID (defaults to auto)." },
                    "provider": { "type": "string", "description": "Optional explicit provider name." },
                    "duration": { "type": "integer", "description": "Duration in seconds." },
                    "aspect_ratio": { "type": "string", "description": "Aspect ratio such as 16:9 or 9:16." },
                    "size": { "type": "string", "description": "Optional video resolution size." },
                    "resolution": { "type": "string", "description": "Optional resolution preset (e.g. 720p, 1080p)." },
                    "image_url": { "type": "string", "description": "Optional first-frame reference image URL." },
                    "negative_prompt": { "type": "string", "description": "Optional negative prompt." }
                }
            }
        },
        {
            "name": "get_media_task",
            "description": "Query (and refresh on demand) an asynchronous media generation task by task_id.",
            "inputSchema": {
                "type": "object",
                "required": ["task_id"],
                "properties": {
                    "task_id": { "type": "string", "description": "Task ID returned by generate_video, generate_music, or async generate_image." }
                }
            }
        }
    ])
}

fn str_arg(args: &Map<String, Value>, key: &str) -> String {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

fn bool_arg(args: &Map<String, Value>, key: &str) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn int_arg(args: &Map<String, Value>, key: &str) -> i64 {
    args.get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

fn f64_arg(args: &Map<String, Value>, key: &str) -> Option<f64> {
    args.get(key).and_then(|v| v.as_f64())
}

fn mcp_public_base_url(state: &ApiState, headers: &HeaderMap) -> String {
    if let Some(host) = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('/') && !s.contains('@') && !s.contains('\\'))
    {
        return format!("http://{host}");
    }
    format!("http://127.0.0.1:{}", state.port_str())
}

fn mcp_media_store(state: &ApiState) -> Option<MediaStore> {
    if state.data_dir.as_os_str().is_empty() {
        return None;
    }
    let db_str = state.pool.db_path().to_string_lossy();
    if db_str == ":memory:" || db_str.starts_with("file::memory:") {
        return None;
    }
    MediaStore::new(&state.data_dir).ok()
}

fn is_allowed_local_audio_ext(ext: &str) -> bool {
    matches!(
        ext.trim().to_ascii_lowercase().as_str(),
        ".mp3"
            | ".wav"
            | ".m4a"
            | ".mp4"
            | ".ogg"
            | ".opus"
            | ".flac"
            | ".aac"
            | ".webm"
            | ".mpeg"
            | ".mpga"
            | ".oga"
            | ".amr"
            | ".wma"
            | ".aiff"
            | ".aif"
    )
}

fn is_forbidden_local_transcribe_path(real_path: &Path) -> bool {
    let raw_norm = real_path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let raw = raw_norm
        .strip_prefix("//?/")
        .unwrap_or(&raw_norm);
    for sys_pref in [
        "/etc/",
        "/private/etc/",
        "/proc/",
        "/sys/",
        "/dev/",
        "/var/run/",
        "/private/var/run/",
    ] {
        if raw.starts_with(sys_pref) {
            return true;
        }
    }
    if raw.contains(":/windows/") || raw.contains("/appdata/roaming/gcloud/") || raw.contains("/appdata/roaming/gh/") {
        return true;
    }
    for seg in raw.split('/') {
        if matches!(
            seg,
            ".ssh"
                | ".aws"
                | ".gnupg"
                | ".lapwing"
                | ".kube"
                | ".docker"
                | ".npmrc"
                | ".netrc"
                | ".env"
        ) {
            return true;
        }
    }
    raw.contains("/.config/gcloud/") || raw.contains("/.config/gh/")
}

fn looks_like_audio_or_media_bytes(b: &[u8]) -> bool {
    if b.len() < 4 {
        return false;
    }
    // Check AMR magic before rejecting "#!" shell shebangs.
    if (b.len() >= 6 && &b[..6] == b"#!AMR\n") || (b.len() >= 9 && &b[..9] == b"#!AMR-WB\n") {
        return true;
    }
    // Reject obvious PEM/JSON/XML/HTML/shebang plaintext secrets disguised as audio.
    let head_len = b.len().min(64);
    let trimmed = String::from_utf8_lossy(&b[..head_len]);
    let trimmed = trimmed.trim_start();
    for bad_pref in ["-----BEGIN ", "{", "[", "<!DOCTYPE", "<html", "<?xml", "#!"] {
        if trimmed.starts_with(bad_pref) {
            return false;
        }
    }
    let h4 = &b[..4];
    if h4 == b"RIFF" || h4 == b"OggS" || h4 == b"fLaC" || h4 == b"FORM" || h4.starts_with(b"ID3") {
        return true;
    }
    if b[0] == 0x1A && b[1] == 0x45 && b[2] == 0xDF && b[3] == 0xA3 {
        return true; // WebM / Matroska
    }
    if b[0] == 0x30 && b[1] == 0x26 && b[2] == 0xB2 && b[3] == 0x75 {
        return true; // ASF / WMA
    }
    if b[0] == 0xFF && (b[1] & 0xE0) == 0xE0 {
        return true; // MP3 / ADTS AAC frame sync
    }
    if b.len() >= 8 && &b[4..8] == b"ftyp" {
        return true; // MP4 / M4A
    }
    false
}

fn attach_internal_media_auth(
    mut builder: axum::http::request::Builder,
    state: &ApiState,
) -> axum::http::request::Builder {
    builder = builder.header("x-client", "MCP Client");
    if !state.admin_token.is_empty() {
        builder = builder.header("x-lapwing-token", &state.admin_token);
    }
    let master = state.master_key();
    if !master.trim().is_empty() {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {}", master.trim()));
    }
    builder
}

fn build_internal_media_request(
    state: &ApiState,
    peer: SocketAddr,
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Result<Request<Body>, String> {
    let mut builder = attach_internal_media_auth(Request::builder().method(method).uri(uri), state);
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let mut req = builder.body(Body::from(body)).map_err(|e| e.to_string())?;
    req.extensions_mut().insert(ConnectInfo(peer));
    Ok(req)
}

fn build_multipart_audio_request(
    file_name: &str,
    mime_type: &str,
    file_data: &[u8],
    fields: &[(&str, String)],
) -> (String, Vec<u8>) {
    let mut h = Sha256::new();
    h.update(file_name.as_bytes());
    h.update(file_data.len().to_le_bytes());
    h.update(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            .to_le_bytes(),
    );
    let digest = h.finalize();
    let hex: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    let mut boundary = format!("lapwing-mcp-{hex}");
    while file_data
        .windows(boundary.len())
        .any(|w| w == boundary.as_bytes())
    {
        boundary.push('x');
    }

    let safe_name: String = file_name
        .chars()
        .filter(|&c| c != '"' && c != '\r' && c != '\n' && c != '\0')
        .collect();
    let safe_name = if safe_name.is_empty() {
        "audio.bin".to_string()
    } else {
        safe_name
    };
    let safe_mime: String = mime_type
        .chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect();
    let safe_mime = if safe_mime.is_empty() {
        "application/octet-stream".to_string()
    } else {
        safe_mime
    };

    let mut body = Vec::with_capacity(file_data.len() + 512);
    for (k, v) in fields {
        if v.is_empty() {
            continue;
        }
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{k}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(v.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{safe_name}\"\r\n\
             Content-Type: {safe_mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file_data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn extract_media_error_message(status: StatusCode, bytes: &[u8]) -> String {
    if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
        if let Some(msg) = v
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(|m| m.as_str())
        {
            if !msg.trim().is_empty() {
                return msg.trim().to_string();
            }
        }
    }
    let text = String::from_utf8_lossy(bytes).trim().to_string();
    if !text.is_empty() {
        text
    } else {
        format!("media request failed with status {}", status.as_u16())
    }
}

fn insert_non_empty_str(map: &mut Map<String, Value>, key: &str, val: String) {
    if !val.is_empty() {
        map.insert(key.into(), json!(val));
    }
}

async fn read_media_response(resp: Response) -> Result<(StatusCode, HeaderMap, Bytes), String> {
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), media::MAX_STORED_MEDIA_BYTES)
        .await
        .map_err(|e| format!("failed to read media response: {e}"))?;
    Ok((status, headers, bytes))
}

async fn execute_generate_image(
    state: &ApiState,
    peer: SocketAddr,
    base_url: &str,
    args: &Map<String, Value>,
) -> Value {
    let prompt = str_arg(args, "prompt");
    if prompt.is_empty() {
        return tool_error_result("prompt is required");
    }
    let mut payload = Map::new();
    payload.insert("prompt".into(), json!(prompt));
    insert_non_empty_str(&mut payload, "model", str_arg(args, "model"));
    insert_non_empty_str(&mut payload, "target_provider", str_arg(args, "provider"));
    insert_non_empty_str(&mut payload, "size", str_arg(args, "size"));
    insert_non_empty_str(&mut payload, "aspect_ratio", str_arg(args, "aspect_ratio"));
    let n = int_arg(args, "n");
    if n > 0 {
        payload.insert("n".into(), json!(n));
    }
    insert_non_empty_str(&mut payload, "quality", str_arg(args, "quality"));
    insert_non_empty_str(
        &mut payload,
        "negative_prompt",
        str_arg(args, "negative_prompt"),
    );
    insert_non_empty_str(&mut payload, "image_url", str_arg(args, "image_url"));

    let body = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(e) => return tool_error_result(&e.to_string()),
    };
    let req = match build_internal_media_request(
        state,
        peer,
        Method::POST,
        "/v1/images/generations",
        Some("application/json"),
        body,
    ) {
        Ok(r) => r,
        Err(e) => return tool_error_result(&e),
    };
    let resp = media::image_generations(State(state.clone()), req).await;
    let (status, _headers, bytes) = match read_media_response(resp).await {
        Ok(v) => v,
        Err(e) => return tool_error_result(&e),
    };
    if !status.is_success() {
        return tool_error_result(&extract_media_error_message(status, &bytes));
    }
    let parsed: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return tool_error_result(&format!("invalid image response JSON: {e}")),
    };
    let provider = parsed
        .get("provider_used")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let model = parsed
        .get("executed_model")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if let Some(task) = parsed.get("task").filter(|v| v.is_object()) {
        let task_id = task.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let task_status = task.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let content_url = format!("{base_url}/v1/tasks/{task_id}/content");
        return tool_json_result(
            &json!({
                "status": task_status,
                "modality": "image",
                "task_id": task_id,
                "provider": provider,
                "model": model,
                "content_url": content_url,
                "note": "Image task is running asynchronously. Poll with get_media_task.",
            }),
            Vec::new(),
        );
    }

    let store = mcp_media_store(state);
    let want_b64 = bool_arg(args, "return_base64");
    let data = parsed
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut outputs = Vec::with_capacity(data.len());
    let mut extra_blocks = Vec::new();

    for img in &data {
        let mime = img
            .get("mime_type")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("image/png");
        let b64 = img.get("b64_json").and_then(|v| v.as_str()).unwrap_or("");
        let img_url = img.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let raw_bytes = if !b64.is_empty() {
            BASE64.decode(b64.trim()).unwrap_or_default()
        } else {
            Vec::new()
        };

        let mut item = Map::new();
        item.insert("mime_type".into(), json!(mime));
        if let Some(rp) = img
            .get("revised_prompt")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            item.insert("revised_prompt".into(), json!(rp));
        }
        let mut saved = false;
        if !raw_bytes.is_empty() {
            if let Some(ref st) = store {
                if let Ok(meta) = st.save_bytes(&raw_bytes, mime, ".png") {
                    saved = true;
                    let res_url = format!("{base_url}/v1/media/{}", meta.id);
                    item.insert("media_id".into(), json!(meta.id));
                    item.insert("local_path".into(), json!(meta.path));
                    item.insert("resource_url".into(), json!(res_url));
                    item.insert("bytes".into(), json!(meta.size));
                    extra_blocks.push(json!({
                        "type": "resource_link",
                        "uri": res_url,
                        "name": meta.filename,
                        "mimeType": meta.mime_type,
                    }));
                }
            }
        }
        if !saved && !img_url.is_empty() {
            item.insert("url".into(), json!(img_url));
            extra_blocks.push(json!({
                "type": "resource_link",
                "uri": img_url,
                "name": "generated-image",
                "mimeType": mime,
            }));
        } else if !saved && !raw_bytes.is_empty() && !want_b64 {
            return tool_error_result("failed to save generated image to local media cache");
        }
        if want_b64 && !raw_bytes.is_empty() && raw_bytes.len() <= MAX_INLINE_BASE64_BYTES {
            extra_blocks.push(json!({
                "type": "image",
                "data": BASE64.encode(&raw_bytes),
                "mimeType": mime,
            }));
        }
        outputs.push(Value::Object(item));
    }

    tool_json_result(
        &json!({
            "provider": provider,
            "model": model,
            "images": outputs,
        }),
        extra_blocks,
    )
}

async fn execute_generate_speech(
    state: &ApiState,
    peer: SocketAddr,
    base_url: &str,
    args: &Map<String, Value>,
) -> Value {
    let mut text = str_arg(args, "text");
    if text.is_empty() {
        text = str_arg(args, "input");
    }
    if text.is_empty() {
        return tool_error_result("text is required");
    }
    let mut format = str_arg(args, "format");
    if format.is_empty() {
        format = str_arg(args, "response_format");
    }
    let mut payload = Map::new();
    payload.insert("input".into(), json!(text));
    insert_non_empty_str(&mut payload, "model", str_arg(args, "model"));
    insert_non_empty_str(&mut payload, "target_provider", str_arg(args, "provider"));
    insert_non_empty_str(&mut payload, "voice", str_arg(args, "voice"));
    insert_non_empty_str(&mut payload, "response_format", format);
    if let Some(speed) = f64_arg(args, "speed") {
        payload.insert("speed".into(), json!(speed));
    }
    insert_non_empty_str(&mut payload, "instructions", str_arg(args, "instructions"));

    let body = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(e) => return tool_error_result(&e.to_string()),
    };
    let req = match build_internal_media_request(
        state,
        peer,
        Method::POST,
        "/v1/audio/speech",
        Some("application/json"),
        body,
    ) {
        Ok(r) => r,
        Err(e) => return tool_error_result(&e),
    };
    let resp = media::audio_speech(State(state.clone()), req).await;
    let (status, headers, bytes) = match read_media_response(resp).await {
        Ok(v) => v,
        Err(e) => return tool_error_result(&e),
    };
    if !status.is_success() {
        return tool_error_result(&extract_media_error_message(status, &bytes));
    }

    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if status == StatusCode::ACCEPTED || ct == "application/json" {
        let parsed: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => return tool_error_result(&format!("invalid speech response JSON: {e}")),
        };
        let provider = parsed
            .get("provider_used")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let model = parsed
            .get("executed_model")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if let Some(task) = parsed.get("task").filter(|v| v.is_object()) {
            let task_id = task.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let task_status = task.get("status").and_then(|v| v.as_str()).unwrap_or("");
            return tool_json_result(
                &json!({
                    "status": task_status,
                    "modality": "audio_tts",
                    "task_id": task_id,
                    "provider": provider,
                    "model": model,
                    "content_url": format!("{base_url}/v1/tasks/{task_id}/content"),
                }),
                Vec::new(),
            );
        }
        let mime = parsed
            .get("content_type")
            .and_then(|v| v.as_str())
            .unwrap_or("audio/mpeg");
        let mut out = Map::new();
        out.insert("provider".into(), json!(provider));
        out.insert("model".into(), json!(model));
        out.insert("mime_type".into(), json!(mime));
        if let Some(url) = parsed
            .get("audio_url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            out.insert("audio_url".into(), json!(url));
        }
        return tool_json_result(&Value::Object(out), Vec::new());
    }

    let provider = headers
        .get("x-provider")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let model = headers
        .get("x-gateway-model")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let mime = if ct.is_empty() { "audio/mpeg" } else { ct.as_str() };
    let mut out = Map::new();
    out.insert("provider".into(), json!(provider));
    out.insert("model".into(), json!(model));
    out.insert("mime_type".into(), json!(mime));
    let mut extra = Vec::new();
    let mut saved = false;
    if !bytes.is_empty() {
        if let Some(store) = mcp_media_store(state) {
            if let Ok(meta) = store.save_bytes(&bytes, mime, ".mp3") {
                saved = true;
                let res_url = format!("{base_url}/v1/media/{}", meta.id);
                out.insert("media_id".into(), json!(meta.id));
                out.insert("local_path".into(), json!(meta.path));
                out.insert("resource_url".into(), json!(res_url));
                out.insert("bytes".into(), json!(meta.size));
                extra.push(json!({
                    "type": "resource_link",
                    "uri": res_url,
                    "name": meta.filename,
                    "mimeType": meta.mime_type,
                }));
            }
        }
    }
    if !saved && !bytes.is_empty() {
        return tool_error_result("failed to save generated speech to local media cache");
    }
    tool_json_result(&Value::Object(out), extra)
}

async fn execute_transcribe_audio(
    state: &ApiState,
    peer: SocketAddr,
    args: &Map<String, Value>,
) -> Value {
    let audio_url = str_arg(args, "audio_url");
    let file_path = str_arg(args, "file_path");
    let model = str_arg(args, "model");
    let provider = str_arg(args, "provider");
    let language = str_arg(args, "language");
    let prompt = str_arg(args, "prompt");

    let req = if !file_path.is_empty() {
        if !peer.ip().is_loopback() {
            return tool_error_result(
                "file_path is only permitted for localhost MCP callers; pass audio_url instead",
            );
        }
        let real_path = match std::fs::canonicalize(&file_path) {
            Ok(p) => p,
            Err(_) => return tool_error_result("file_path must refer to a readable regular file"),
        };
        if is_forbidden_local_transcribe_path(&real_path) {
            return tool_error_result(
                "file_path points to a restricted system or credential directory",
            );
        }
        let file = match std::fs::File::open(&real_path) {
            Ok(f) => f,
            Err(_) => return tool_error_result("file_path must refer to a readable regular file"),
        };
        let meta = match file.metadata() {
            Ok(m) if m.is_file() => m,
            _ => return tool_error_result("file_path must refer to a readable regular file"),
        };
        let ext = real_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        if !is_allowed_local_audio_ext(&ext) {
            return tool_error_result(
                "file_path must resolve to an audio/media extension (e.g. .mp3, .wav, .m4a, .ogg, .flac, .webm)",
            );
        }
        if meta.len() > MAX_LOCAL_TRANSCRIBE_BYTES as u64 {
            return tool_error_result(&format!(
                "audio file exceeds {MAX_LOCAL_TRANSCRIBE_BYTES} byte limit"
            ));
        }
        let mut buf = Vec::new();
        if let Err(e) = file
            .take((MAX_LOCAL_TRANSCRIBE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
        {
            return tool_error_result(&format!("failed to read file_path: {e}"));
        }
        if buf.len() > MAX_LOCAL_TRANSCRIBE_BYTES {
            return tool_error_result(&format!(
                "audio file exceeds {MAX_LOCAL_TRANSCRIBE_BYTES} byte limit"
            ));
        }
        if !looks_like_audio_or_media_bytes(&buf) {
            return tool_error_result(
                "file_path content does not appear to be a valid audio or media file",
            );
        }
        let file_name = real_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("audio.bin");
        let mime = media::mime_type_for_ext(&ext);
        let fields = [
            ("audio_url", audio_url),
            ("model", model),
            ("target_provider", provider),
            ("language", language),
            ("prompt", prompt),
        ];
        let (ct, body) = build_multipart_audio_request(file_name, mime, &buf, &fields);
        match build_internal_media_request(
            state,
            peer,
            Method::POST,
            "/v1/audio/transcriptions",
            Some(&ct),
            body,
        ) {
            Ok(r) => r,
            Err(e) => return tool_error_result(&e),
        }
    } else if !audio_url.is_empty() {
        let mut payload = Map::new();
        payload.insert("audio_url".into(), json!(audio_url));
        insert_non_empty_str(&mut payload, "model", model);
        insert_non_empty_str(&mut payload, "target_provider", provider);
        insert_non_empty_str(&mut payload, "language", language);
        insert_non_empty_str(&mut payload, "prompt", prompt);
        let body = match serde_json::to_vec(&payload) {
            Ok(b) => b,
            Err(e) => return tool_error_result(&e.to_string()),
        };
        match build_internal_media_request(
            state,
            peer,
            Method::POST,
            "/v1/audio/transcriptions",
            Some("application/json"),
            body,
        ) {
            Ok(r) => r,
            Err(e) => return tool_error_result(&e),
        }
    } else {
        return tool_error_result("either audio_url or file_path is required");
    };

    let resp = media::audio_transcriptions(State(state.clone()), req).await;
    let (status, headers, bytes) = match read_media_response(resp).await {
        Ok(v) => v,
        Err(e) => return tool_error_result(&e),
    };
    if !status.is_success() {
        return tool_error_result(&extract_media_error_message(status, &bytes));
    }
    let parsed: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return tool_error_result(&format!("invalid transcription response JSON: {e}")),
    };
    let prov = parsed
        .get("provider_used")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| headers.get("x-provider").and_then(|v| v.to_str().ok()))
        .unwrap_or("");
    let executed_model = parsed
        .get("executed_model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| headers.get("x-gateway-model").and_then(|v| v.to_str().ok()))
        .unwrap_or("");
    let lang = parsed
        .get("language")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let text = parsed.get("text").and_then(|v| v.as_str()).unwrap_or("");
    tool_json_result(
        &json!({
            "provider": prov,
            "model": executed_model,
            "language": lang,
            "text": text,
        }),
        Vec::new(),
    )
}

async fn execute_generate_music(
    state: &ApiState,
    peer: SocketAddr,
    base_url: &str,
    args: &Map<String, Value>,
) -> Value {
    let prompt = str_arg(args, "prompt");
    if prompt.is_empty() {
        return tool_error_result("prompt is required");
    }
    let mut payload = Map::new();
    payload.insert("prompt".into(), json!(prompt));
    insert_non_empty_str(&mut payload, "model", str_arg(args, "model"));
    insert_non_empty_str(&mut payload, "target_provider", str_arg(args, "provider"));
    insert_non_empty_str(&mut payload, "title", str_arg(args, "title"));
    insert_non_empty_str(&mut payload, "style", str_arg(args, "style"));
    insert_non_empty_str(&mut payload, "lyrics", str_arg(args, "lyrics"));
    if bool_arg(args, "instrumental") {
        payload.insert("instrumental".into(), json!(true));
    }
    insert_non_empty_str(
        &mut payload,
        "negative_prompt",
        str_arg(args, "negative_prompt"),
    );
    let duration = int_arg(args, "duration");
    if duration > 0 {
        payload.insert("duration".into(), json!(duration));
    }

    let body = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(e) => return tool_error_result(&e.to_string()),
    };
    let req = match build_internal_media_request(
        state,
        peer,
        Method::POST,
        "/v1/audio/music",
        Some("application/json"),
        body,
    ) {
        Ok(r) => r,
        Err(e) => return tool_error_result(&e),
    };
    let resp = media::audio_music(State(state.clone()), req).await;
    let (status, _headers, bytes) = match read_media_response(resp).await {
        Ok(v) => v,
        Err(e) => return tool_error_result(&e),
    };
    if !status.is_success() {
        return tool_error_result(&extract_media_error_message(status, &bytes));
    }
    let parsed: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return tool_error_result(&format!("invalid music response JSON: {e}")),
    };
    let provider = parsed
        .get("provider_used")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let model = parsed
        .get("executed_model")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if let Some(task) = parsed.get("task").filter(|v| v.is_object()) {
        let task_id = task.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let task_status = task.get("status").and_then(|v| v.as_str()).unwrap_or("");
        return tool_json_result(
            &json!({
                "status": task_status,
                "modality": "music",
                "task_id": task_id,
                "provider": provider,
                "model": model,
                "content_url": format!("{base_url}/v1/tasks/{task_id}/content"),
                "note": "Music generation task submitted. Poll with get_media_task.",
            }),
            Vec::new(),
        );
    }

    let mime = parsed
        .get("content_type")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("audio/wav");
    let b64 = parsed.get("b64_json").and_then(|v| v.as_str()).unwrap_or("");
    let raw_audio = if !b64.is_empty() {
        BASE64.decode(b64.trim()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut out = Map::new();
    out.insert("provider".into(), json!(provider));
    out.insert("model".into(), json!(model));
    out.insert("mime_type".into(), json!(mime));
    let mut extra = Vec::new();
    let mut saved = false;
    if !raw_audio.is_empty() {
        if let Some(store) = mcp_media_store(state) {
            if let Ok(meta) = store.save_bytes(&raw_audio, mime, ".wav") {
                saved = true;
                let res_url = format!("{base_url}/v1/media/{}", meta.id);
                out.insert("media_id".into(), json!(meta.id));
                out.insert("local_path".into(), json!(meta.path));
                out.insert("resource_url".into(), json!(res_url));
                out.insert("bytes".into(), json!(meta.size));
                extra.push(json!({
                    "type": "resource_link",
                    "uri": res_url,
                    "name": meta.filename,
                    "mimeType": meta.mime_type,
                }));
            }
        }
    }
    if !saved {
        if let Some(audio_url) = parsed
            .get("audio_url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            out.insert("audio_url".into(), json!(audio_url));
        } else if !raw_audio.is_empty() {
            return tool_error_result("failed to save generated music to local media cache");
        }
    }
    tool_json_result(&Value::Object(out), extra)
}

async fn execute_generate_video(
    state: &ApiState,
    peer: SocketAddr,
    base_url: &str,
    args: &Map<String, Value>,
) -> Value {
    let prompt = str_arg(args, "prompt");
    if prompt.is_empty() {
        return tool_error_result("prompt is required");
    }
    let mut payload = Map::new();
    payload.insert("modality".into(), json!("video"));
    payload.insert("prompt".into(), json!(prompt));
    insert_non_empty_str(&mut payload, "model", str_arg(args, "model"));
    insert_non_empty_str(&mut payload, "target_provider", str_arg(args, "provider"));
    let duration = int_arg(args, "duration");
    if duration > 0 {
        payload.insert("duration".into(), json!(duration));
    }
    insert_non_empty_str(&mut payload, "aspect_ratio", str_arg(args, "aspect_ratio"));
    insert_non_empty_str(&mut payload, "size", str_arg(args, "size"));
    insert_non_empty_str(&mut payload, "resolution", str_arg(args, "resolution"));
    insert_non_empty_str(&mut payload, "image_url", str_arg(args, "image_url"));
    insert_non_empty_str(
        &mut payload,
        "negative_prompt",
        str_arg(args, "negative_prompt"),
    );

    let body = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(e) => return tool_error_result(&e.to_string()),
    };
    let req = match build_internal_media_request(
        state,
        peer,
        Method::POST,
        "/v1/videos",
        Some("application/json"),
        body,
    ) {
        Ok(r) => r,
        Err(e) => return tool_error_result(&e),
    };
    let resp = media::videos_root(State(state.clone()), req).await;
    let (status, _headers, bytes) = match read_media_response(resp).await {
        Ok(v) => v,
        Err(e) => return tool_error_result(&e),
    };
    if !status.is_success() {
        return tool_error_result(&extract_media_error_message(status, &bytes));
    }
    let task: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return tool_error_result(&format!("invalid video task response JSON: {e}")),
    };
    let task_id = task.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let content_url = format!("{base_url}/v1/tasks/{task_id}/content");
    tool_json_result(
        &json!({
            "task_id": task_id,
            "modality": "video",
            "status": task.get("status").and_then(|v| v.as_str()).unwrap_or(""),
            "progress": task.get("progress").and_then(|v| v.as_i64()).unwrap_or(0),
            "provider": task.get("provider").and_then(|v| v.as_str()).unwrap_or(""),
            "model": task.get("model").and_then(|v| v.as_str()).unwrap_or(""),
            "content_url": content_url,
            "output_url": task.get("output_url").and_then(|v| v.as_str()).unwrap_or(""),
            "created_at": task.get("created_at").and_then(|v| v.as_i64()).unwrap_or(0),
            "note": "Poll with get_media_task until status is completed or failed.",
        }),
        Vec::new(),
    )
}

async fn execute_get_media_task(
    state: &ApiState,
    peer: SocketAddr,
    base_url: &str,
    args: &Map<String, Value>,
) -> Value {
    let task_id = str_arg(args, "task_id");
    if task_id.is_empty() {
        return tool_error_result("task_id is required");
    }
    let uri = format!("/v1/tasks/{task_id}");
    let req = match build_internal_media_request(state, peer, Method::GET, &uri, None, Vec::new()) {
        Ok(r) => r,
        Err(e) => return tool_error_result(&e),
    };
    let resp = media::media_tasks_by_path(State(state.clone()), AxumPath(task_id.clone()), req).await;
    let (status, _headers, bytes) = match read_media_response(resp).await {
        Ok(v) => v,
        Err(e) => return tool_error_result(&e),
    };
    if status == StatusCode::NOT_FOUND {
        return tool_error_result(&format!("media task not found: {task_id}"));
    }
    if !status.is_success() {
        return tool_error_result(&extract_media_error_message(status, &bytes));
    }
    let task: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return tool_error_result(&format!("invalid media task response JSON: {e}")),
    };
    let id = task.get("id").and_then(|v| v.as_str()).unwrap_or(&task_id);
    let task_status = task.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let output_url = task.get("output_url").and_then(|v| v.as_str()).unwrap_or("");
    let mime_type = task.get("mime_type").and_then(|v| v.as_str()).unwrap_or("");
    let content_url = format!("{base_url}/v1/tasks/{id}/content");

    let mut out = Map::new();
    out.insert("task_id".into(), json!(id));
    out.insert(
        "modality".into(),
        json!(task.get("modality").and_then(|v| v.as_str()).unwrap_or("")),
    );
    out.insert("status".into(), json!(task_status));
    out.insert(
        "progress".into(),
        json!(task.get("progress").and_then(|v| v.as_i64()).unwrap_or(0)),
    );
    out.insert(
        "provider".into(),
        json!(task.get("provider").and_then(|v| v.as_str()).unwrap_or("")),
    );
    out.insert(
        "model".into(),
        json!(task.get("model").and_then(|v| v.as_str()).unwrap_or("")),
    );
    out.insert("output_url".into(), json!(output_url));
    out.insert("content_url".into(), json!(content_url));
    out.insert("mime_type".into(), json!(mime_type));
    out.insert(
        "error".into(),
        json!(task.get("error").and_then(|v| v.as_str()).unwrap_or("")),
    );
    out.insert(
        "updated_at".into(),
        json!(task.get("updated_at").and_then(|v| v.as_i64()).unwrap_or(0)),
    );

    let mut extra = Vec::new();
    let local_media_id = task
        .get("local_media_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !local_media_id.is_empty() {
        if let Some(store) = mcp_media_store(state) {
            if let Ok(meta) = store.resolve(local_media_id) {
                let res_url = format!("{base_url}/v1/media/{}", meta.id);
                out.insert("local_path".into(), json!(meta.path));
                out.insert("resource_url".into(), json!(res_url));
                extra.push(json!({
                    "type": "resource_link",
                    "uri": res_url,
                    "name": meta.filename,
                    "mimeType": meta.mime_type,
                }));
            }
        }
    } else if task_status == media::MEDIA_TASK_STATUS_COMPLETED && !output_url.is_empty() {
        extra.push(json!({
            "type": "resource_link",
            "uri": content_url,
            "name": id,
            "mimeType": mime_type,
        }));
    }
    let expires_at = task.get("expires_at").and_then(|v| v.as_i64()).unwrap_or(0);
    if expires_at > 0 {
        out.insert("expires_at".into(), json!(format_rfc3339_utc(expires_at)));
    }
    tool_json_result(&Value::Object(out), extra)
}

async fn dispatch_gateway_tool(
    state: &ApiState,
    peer: SocketAddr,
    base_url: &str,
    name: &str,
    args: &Map<String, Value>,
) -> Value {
    match name {
        "list_models" => {
            let want = str_arg(args, "modality").to_ascii_lowercase();
            let snap = state.snapshot();
            let entries =
                api::collect_catalog_entries(&snap, false, api::now_unix(), &api::now_rfc3339());
            let mut models = Vec::new();
            for e in entries {
                if !want.is_empty() && want != "all" && e.json.modality != want {
                    continue;
                }
                models.push(json!({
                    "id": e.json.id,
                    "modality": e.json.modality,
                    "providers": e.json.providers,
                    "available": e.json.available,
                    "is_route": e.json.is_route.unwrap_or(false),
                }));
            }
            tool_json_result(
                &json!({
                    "modality": want,
                    "count": models.len(),
                    "models": models,
                }),
                Vec::new(),
            )
        }
        "generate_image" => execute_generate_image(state, peer, base_url, args).await,
        "generate_speech" => execute_generate_speech(state, peer, base_url, args).await,
        "transcribe_audio" => execute_transcribe_audio(state, peer, args).await,
        "generate_music" => execute_generate_music(state, peer, base_url, args).await,
        "generate_video" => execute_generate_video(state, peer, base_url, args).await,
        "get_media_task" => execute_get_media_task(state, peer, base_url, args).await,
        other => tool_error_result(&format!("Unknown MCP tool: {other}")),
    }
}

/// Handles `/mcp`, `/mcp/lapwing`, and `/api/mcp/rpc`.
pub async fn handle_mcp(
    State(state): State<ApiState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let is_admin_alias = uri.path().starts_with("/api/mcp/");
    if let Err(resp) = authenticate_mcp_endpoint(&state, peer, &headers, uri.query(), is_admin_alias)
    {
        return resp;
    }
    match method {
        Method::DELETE => StatusCode::OK.into_response(),
        Method::GET => {
            let accept = headers
                .get("accept")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            if accept.contains("text/event-stream") {
                return (
                    StatusCode::METHOD_NOT_ALLOWED,
                    [("Allow", "POST, DELETE, OPTIONS")],
                    "Method Not Allowed",
                )
                    .into_response();
            }
            let tools_count = gateway_tool_definitions()
                .as_array()
                .map(|a| a.len())
                .unwrap_or(0);
            Json(json!({
                "name": MCP_SERVER_NAME,
                "version": state.version,
                "transport": "streamable-http",
                "protocol": MCP_DEFAULT_PROTOCOL_VERSION,
                "tools_count": tools_count,
            }))
            .into_response()
        }
        Method::POST => {
            if body.len() > MAX_RPC_REQUEST_BYTES {
                return rpc_error_resp(
                    StatusCode::BAD_REQUEST,
                    Value::Null,
                    -32700,
                    "JSON-RPC request body exceeds limit",
                );
            }
            let req: RpcRequest = match serde_json::from_slice(&body) {
                Ok(r) => r,
                Err(e) => {
                    return rpc_error_resp(
                        StatusCode::BAD_REQUEST,
                        Value::Null,
                        -32700,
                        &format!("Invalid JSON-RPC payload: {e}"),
                    );
                }
            };
            if !req.jsonrpc.is_empty() && req.jsonrpc != "2.0" {
                return rpc_error_resp(
                    StatusCode::BAD_REQUEST,
                    req.id.unwrap_or(Value::Null),
                    -32600,
                    "Unsupported jsonrpc version",
                );
            }
            // Notifications have no id (or null id) -> 202 Accepted.
            let Some(id) = req.id.filter(|v| !v.is_null()) else {
                return StatusCode::ACCEPTED.into_response();
            };
            let hdr_ver = headers.get("mcp-protocol-version").and_then(|v| v.to_str().ok());
            let mut proto_ver = negotiate_protocol_version(req.params.as_ref(), hdr_ver);
            let result = match req.method.as_str() {
                "initialize" => {
                    proto_ver = negotiate_protocol_version(req.params.as_ref(), hdr_ver);
                    json!({
                        "protocolVersion": proto_ver,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": {
                            "name": MCP_SERVER_NAME,
                            "version": state.version,
                        }
                    })
                }
                "ping" => json!({}),
                "tools/list" => json!({ "tools": gateway_tool_definitions() }),
                "tools/call" => {
                    let params = req.params.unwrap_or(Value::Null);
                    let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                        return rpc_error_resp(
                            StatusCode::OK,
                            id,
                            -32602,
                            "Invalid tools/call params: missing tool name",
                        );
                    };
                    let empty = Map::new();
                    let args = params
                        .get("arguments")
                        .and_then(|v| v.as_object())
                        .unwrap_or(&empty);
                    let base_url = mcp_public_base_url(&state, &headers);
                    dispatch_gateway_tool(&state, peer, &base_url, name.trim(), args).await
                }
                other => {
                    return rpc_error_resp(
                        StatusCode::OK,
                        id,
                        -32601,
                        &format!("Method not found: {other}"),
                    );
                }
            };
            let mut resp = Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            }))
            .into_response();
            if let Ok(hv) = HeaderValue::from_str(proto_ver) {
                resp.headers_mut().insert("MCP-Protocol-Version", hv);
            }
            resp
        }
        _ => (
            StatusCode::METHOD_NOT_ALLOWED,
            [("Allow", "GET, POST, DELETE, OPTIONS")],
            "Method Not Allowed",
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// MCP Hub (/mcp/hub) — aggregates enabled HTTP & stdio MCP library servers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HubToolInfo {
    server: String,
    name: String,
    namespaced_name: String,
    #[serde(default)]
    description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_schema: Option<Value>,
}

struct HubCacheEntry {
    tools: Vec<HubToolInfo>,
    expires: Instant,
}

fn sanitize_namespace_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

fn namespaced_tool_name(server: &str, tool: &str) -> String {
    format!(
        "{}__{}",
        sanitize_namespace_segment(server),
        sanitize_namespace_segment(tool)
    )
}

fn hub_cache_key(srv: &MCPServer) -> String {
    let mut h = Sha256::new();
    h.update(srv.transport.as_bytes());
    h.update([0]);
    h.update(srv.command.as_bytes());
    h.update([0]);
    for a in &srv.args {
        h.update(a.as_bytes());
        h.update([0]);
    }
    if let Some(env) = &srv.env {
        for (k, v) in env {
            h.update(k.as_bytes());
            h.update([0]);
            h.update(v.as_bytes());
            h.update([0]);
        }
    }
    if let Some(hdrs) = &srv.headers {
        for (k, v) in hdrs {
            h.update(k.as_bytes());
            h.update([0]);
            h.update(v.as_bytes());
            h.update([0]);
        }
    }
    let digest = h.finalize();
    let hex_prefix: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("{}|{}|{hex_prefix}", srv.name.to_ascii_lowercase(), srv.url)
}

fn list_hub_upstreams(pool: &crate::storage::StoragePool) -> Vec<MCPServer> {
    let Ok(servers) = list_mcp_servers(pool) else {
        return Vec::new();
    };
    servers
        .into_iter()
        .filter(|srv| {
            if !srv.hub_enabled {
                return false;
            }
            if srv.transport == MCP_TRANSPORT_HTTP {
                let Ok(u) = reqwest::Url::parse(srv.url.trim()) else {
                    return false;
                };
                let clean_p = clean_url_path(u.path()).to_ascii_lowercase();
                if clean_p == "/mcp/hub"
                    || clean_p.starts_with("/mcp/hub/")
                    || (is_hub_loopback_host(u.host_str().unwrap_or(""))
                        && clean_p.starts_with("/api/"))
                {
                    return false;
                }
                true
            } else {
                srv.transport == MCP_TRANSPORT_STDIO && !srv.command.trim().is_empty()
            }
        })
        .collect()
}

fn parse_rpc_body(content_type: &str, body: &[u8], expected_id: Option<&str>) -> Result<Value, String> {
    let matches_id = |v: &Value| -> bool {
        let Some(want) = expected_id else {
            return true;
        };
        match v.get("id") {
            Some(Value::String(s)) => s == want,
            Some(Value::Number(n)) => n.to_string() == want,
            _ => false,
        }
    };
    if content_type.to_ascii_lowercase().contains("text/event-stream") {
        let s = String::from_utf8_lossy(body);
        let mut data = String::new();
        let mut fallback = None;
        for line in s.lines() {
            if line.is_empty() {
                if !data.is_empty() {
                    if let Ok(v) = serde_json::from_str::<Value>(&data) {
                        if v.get("result").is_some() || v.get("error").is_some() {
                            if matches_id(&v) {
                                return Ok(v);
                            }
                            if fallback.is_none() {
                                fallback = Some(v);
                            }
                        }
                    }
                    data.clear();
                }
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            }
        }
        if !data.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(&data) {
                if v.get("result").is_some() || v.get("error").is_some() {
                    if matches_id(&v) {
                        return Ok(v);
                    }
                    if fallback.is_none() {
                        fallback = Some(v);
                    }
                }
            }
        }
        if expected_id.is_none() {
            if let Some(fb) = fallback {
                return Ok(fb);
            }
        }
        return Err("upstream SSE stream contained no JSON-RPC response".into());
    }
    serde_json::from_slice(body).map_err(|e| format!("invalid upstream JSON-RPC response: {e}"))
}

async fn hub_http_post(
    client: &reqwest::Client,
    srv: &MCPServer,
    session: Option<&str>,
    payload: &Value,
) -> Result<reqwest::Response, String> {
    validate_hub_target_url(&srv.url).await?;
    let mut req = client.post(srv.url.trim());
    if let Some(hdrs) = &srv.headers {
        for (k, v) in hdrs {
            if !is_protected_protocol_header(k) {
                req = req.header(k.as_str(), v.as_str());
            }
        }
    }
    req = req
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", MCP_DEFAULT_PROTOCOL_VERSION);
    if let Some(sid) = session.filter(|s| !s.is_empty()) {
        req = req.header("Mcp-Session-Id", sid);
    }
    req.json(payload)
        .send()
        .await
        .map_err(|e| redact_upstream_error(&e.to_string(), &srv.url, &srv.headers))
}

async fn read_bounded_response(resp: reqwest::Response) -> Result<Vec<u8>, String> {
    use futures_util::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| e.to_string())?;
        if out.len() + bytes.len() > MAX_UPSTREAM_BYTES {
            return Err(format!("upstream response exceeds {MAX_UPSTREAM_BYTES} bytes"));
        }
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

async fn hub_rpc_http(
    srv: &MCPServer,
    version: &str,
    method: &str,
    params: Option<Value>,
) -> Result<Value, String> {
    let valid_url = validate_hub_target_url(&srv.url).await?;
    let client = build_same_origin_client(PER_UPSTREAM_RPC_TIMEOUT, canonical_origin(&valid_url))?;
    let init_payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": MCP_DEFAULT_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": { "name": MCP_HUB_SERVER_NAME, "version": version }
        }
    });
    let init_resp = hub_http_post(&client, srv, None, &init_payload)
        .await
        .map_err(|e| format!("upstream {:?} unreachable: {e}", srv.name))?;
    let init_status = init_resp.status();
    let init_ct = init_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let session = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let init_body = read_bounded_response(init_resp).await?;
    if !init_status.is_success() {
        return Err(format!(
            "upstream {:?} initialize returned HTTP {}",
            srv.name,
            init_status.as_u16()
        ));
    }
    let init_rpc = parse_rpc_body(&init_ct, &init_body, Some("1"))?;
    if let Some(err) = init_rpc.get("error") {
        let m = err.get("message").and_then(|v| v.as_str()).unwrap_or("error");
        return Err(format!("upstream {:?} initialize error: {m}", srv.name));
    }

    let _ = hub_http_post(
        &client,
        srv,
        session.as_deref(),
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;

    let mut call_payload = json!({ "jsonrpc": "2.0", "id": 2, "method": method });
    if let Some(p) = params {
        call_payload["params"] = p;
    }
    let call_res = hub_http_post(&client, srv, session.as_deref(), &call_payload).await;

    // Best-effort session cleanup.
    if let Some(sid) = session.as_deref() {
        if validate_hub_target_url(&srv.url).await.is_ok() {
            let mut del = client.delete(srv.url.trim());
            if let Some(hdrs) = &srv.headers {
                for (k, v) in hdrs {
                    if !is_protected_protocol_header(k) {
                        del = del.header(k.as_str(), v.as_str());
                    }
                }
            }
            let _ = del
                .header("MCP-Protocol-Version", MCP_DEFAULT_PROTOCOL_VERSION)
                .header("Mcp-Session-Id", sid)
                .send()
                .await;
        }
    }

    let call_resp = call_res.map_err(|e| format!("upstream {:?} call failed: {e}", srv.name))?;
    let status = call_resp.status();
    let ct = call_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = read_bounded_response(call_resp).await?;
    if !status.is_success() {
        return Err(format!(
            "upstream {:?} {method} returned HTTP {}",
            srv.name,
            status.as_u16()
        ));
    }
    let rpc = parse_rpc_body(&ct, &body, Some("2"))?;
    if let Some(err) = rpc.get("error") {
        let m = err.get("message").and_then(|v| v.as_str()).unwrap_or("error");
        return Err(format!("upstream {:?} {method} error: {m}", srv.name));
    }
    Ok(rpc.get("result").cloned().unwrap_or(Value::Null))
}

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

async fn hub_rpc_stdio(
    srv: MCPServer,
    version: String,
    method: String,
    params: Option<Value>,
) -> Result<Value, String> {
    let srv_name = srv.name.clone();
    let fut = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let cmd_str = srv.command.trim();
        if cmd_str.is_empty() || cmd_str.contains('\0') {
            return Err(format!("invalid stdio command for MCP server {:?}", srv.name));
        }
        let mut cmd = Command::new(cmd_str);
        cmd.args(&srv.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(env) = &srv.env {
            for (k, v) in env {
                if !k.contains('=') && !k.contains('\0') {
                    cmd.env(k, v);
                }
            }
        }
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn stdio MCP server {:?}: {e}", srv.name))?;
        let mut guard = ChildGuard(Some(child));
        let ch = guard.0.as_mut().unwrap();
        let mut stdin = ch
            .stdin
            .take()
            .ok_or_else(|| "stdio MCP stdin unavailable".to_string())?;
        let stdout = ch
            .stdout
            .take()
            .ok_or_else(|| "stdio MCP stdout unavailable".to_string())?;
        let mut reader = BufReader::new(stdout.take(MAX_UPSTREAM_BYTES as u64));

        let send = |stdin: &mut std::process::ChildStdin, v: &Value| -> Result<(), String> {
            let mut line = serde_json::to_string(v).map_err(|e| e.to_string())?;
            line.push('\n');
            stdin.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
            stdin.flush().map_err(|e| e.to_string())
        };
        let read_for_id = |reader: &mut BufReader<std::io::Take<std::process::ChildStdout>>,
                           want_id: i64|
         -> Result<Value, String> {
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("stdio MCP server exited before responding".into());
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                    if v.get("id").and_then(|x| x.as_i64()) == Some(want_id) {
                        return Ok(v);
                    }
                }
            }
        };

        send(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": MCP_DEFAULT_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": MCP_HUB_SERVER_NAME, "version": version }
                }
            }),
        )?;
        let init_rpc = read_for_id(&mut reader, 1)?;
        if let Some(err) = init_rpc.get("error") {
            let m = err.get("message").and_then(|v| v.as_str()).unwrap_or("error");
            return Err(format!("upstream {:?} initialize error: {m}", srv.name));
        }

        let _ = send(
            &mut stdin,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        );
        let mut call_payload = json!({ "jsonrpc": "2.0", "id": 2, "method": method });
        if let Some(p) = params {
            call_payload["params"] = p;
        }
        send(&mut stdin, &call_payload)?;
        let rpc = read_for_id(&mut reader, 2)?;
        if let Some(err) = rpc.get("error") {
            let m = err.get("message").and_then(|v| v.as_str()).unwrap_or("error");
            return Err(format!("upstream {:?} {method} error: {m}", srv.name));
        }
        Ok(rpc.get("result").cloned().unwrap_or(Value::Null))
    });

    match tokio::time::timeout(PER_UPSTREAM_RPC_TIMEOUT, fut).await {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => Err(format!("stdio MCP task failed for {srv_name:?}: {e}")),
        Err(_) => Err(format!("stdio MCP server {srv_name:?} timed out")),
    }
}

async fn hub_rpc(
    srv: &MCPServer,
    version: &str,
    method: &str,
    params: Option<Value>,
) -> Result<Value, String> {
    if srv.transport == MCP_TRANSPORT_STDIO {
        hub_rpc_stdio(srv.clone(), version.to_string(), method.to_string(), params).await
    } else {
        hub_rpc_http(srv, version, method, params).await
    }
}

async fn hub_tools_for(srv: &MCPServer, version: &str) -> Result<Vec<HubToolInfo>, String> {
    let key = hub_cache_key(srv);
    if let Ok(g) = hub_cache().lock() {
        if let Some(ce) = g.get(&key) {
            if Instant::now() < ce.expires {
                return Ok(ce.tools.clone());
            }
        }
    }
    let raw = hub_rpc(srv, version, "tools/list", None).await?;
    let mut tools = Vec::new();
    if let Some(arr) = raw.get("tools").and_then(|v| v.as_array()) {
        for t in arr {
            let name = t.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            let desc = t
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let schema = t.get("inputSchema").cloned();
            tools.push(HubToolInfo {
                server: srv.name.clone(),
                namespaced_name: namespaced_tool_name(&srv.name, &name),
                name,
                description: desc,
                input_schema: schema,
            });
        }
    }
    if let Ok(mut g) = hub_cache().lock() {
        let now = Instant::now();
        g.retain(|_, v| now < v.expires);
        g.insert(
            key,
            HubCacheEntry {
                tools: tools.clone(),
                expires: now + TOOL_CACHE_TTL,
            },
        );
    }
    Ok(tools)
}

fn hub_meta_tool_definitions() -> Value {
    json!([
        {
            "name": "list_mcp_servers",
            "description": "List the MCP servers available through the OpenLapwing hub.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "find_tools",
            "description": "Search tools across the user's MCP servers by keyword. Call this first, then use call_tool with the returned server and name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keywords describing the capability you need." },
                    "server": { "type": "string", "description": "Optional MCP server name to restrict the search." }
                }
            }
        },
        {
            "name": "call_tool",
            "description": "Call a tool on one of the hub's MCP servers (use find_tools to discover server, name and inputSchema).",
            "inputSchema": {
                "type": "object",
                "required": ["server", "tool"],
                "properties": {
                    "server": { "type": "string" },
                    "tool": { "type": "string" },
                    "arguments": { "type": "object", "description": "Arguments matching the tool's inputSchema." }
                }
            }
        }
    ])
}

/// Handles `/mcp/hub`.
pub async fn handle_mcp_hub(
    State(state): State<ApiState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = authenticate_mcp_endpoint(&state, peer, &headers, uri.query(), false) {
        return resp;
    }
    match method {
        Method::DELETE => StatusCode::OK.into_response(),
        Method::GET => {
            let accept = headers
                .get("accept")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            if accept.contains("text/event-stream") {
                return (
                    StatusCode::METHOD_NOT_ALLOWED,
                    [("Allow", "POST, DELETE")],
                    "SSE stream not offered on GET /mcp/hub; send JSON-RPC requests via POST",
                )
                    .into_response();
            }
            let count = list_hub_upstreams(&state.pool).len();
            Json(json!({
                "name": MCP_HUB_SERVER_NAME,
                "version": state.version,
                "transport": "streamable-http",
                "protocol": MCP_DEFAULT_PROTOCOL_VERSION,
                "servers": count,
            }))
            .into_response()
        }
        Method::POST => {
            if body.len() > MAX_HUB_RPC_BODY_BYTES {
                return rpc_error_resp(
                    StatusCode::OK,
                    Value::Null,
                    -32700,
                    "failed to read body: payload too large",
                );
            }
            let req: RpcRequest = match serde_json::from_slice(&body) {
                Ok(r) => r,
                Err(e) => {
                    return rpc_error_resp(
                        StatusCode::OK,
                        Value::Null,
                        -32700,
                        &format!("invalid JSON-RPC payload: {e}"),
                    );
                }
            };
            let Some(id) = req.id.filter(|v| !v.is_null()) else {
                return StatusCode::ACCEPTED.into_response();
            };
            let hdr_ver = headers.get("mcp-protocol-version").and_then(|v| v.to_str().ok());
            let proto_ver = negotiate_protocol_version(req.params.as_ref(), hdr_ver);
            let result = match req.method.as_str() {
                "initialize" => json!({
                    "protocolVersion": proto_ver,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": MCP_HUB_SERVER_NAME, "version": state.version }
                }),
                "ping" => json!({}),
                "tools/list" => json!({ "tools": hub_meta_tool_definitions() }),
                "tools/call" => {
                    let params = req.params.unwrap_or(Value::Null);
                    let tool_name = params
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    let empty = Map::new();
                    let args = params
                        .get("arguments")
                        .and_then(|v| v.as_object())
                        .unwrap_or(&empty);
                    let upstreams = list_hub_upstreams(&state.pool);
                    match tool_name {
                        "list_mcp_servers" => {
                            let mut names: Vec<String> =
                                upstreams.iter().map(|u| u.name.clone()).collect();
                            names.sort();
                            tool_text_result(
                                &json!({ "servers": names, "count": names.len() }),
                                false,
                            )
                        }
                        "find_tools" => {
                            let q = args
                                .get("query")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_ascii_lowercase();
                            let srv_filter = args
                                .get("server")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            let terms: Vec<&str> = q.split_whitespace().collect();
                            let mut scored: Vec<(i32, HubToolInfo)> = Vec::new();
                            let mut errs: Vec<String> = Vec::new();
                            for up in &upstreams {
                                if !srv_filter.is_empty()
                                    && !up.name.eq_ignore_ascii_case(srv_filter)
                                {
                                    continue;
                                }
                                match hub_tools_for(up, &state.version).await {
                                    Ok(tools) => {
                                        for t in tools {
                                            let hay = format!(
                                                "{} {} {}",
                                                t.server, t.name, t.description
                                            )
                                            .to_ascii_lowercase();
                                            let name_l = t.name.to_ascii_lowercase();
                                            let mut score = if terms.is_empty() { 1 } else { 0 };
                                            for term in &terms {
                                                if name_l.contains(term) {
                                                    score += 3;
                                                } else if hay.contains(term) {
                                                    score += 1;
                                                }
                                            }
                                            if score > 0 {
                                                scored.push((score, t));
                                            }
                                        }
                                    }
                                    Err(e) => errs.push(e),
                                }
                            }
                            scored.sort_by(|a, b| b.0.cmp(&a.0));
                            let matches: Vec<HubToolInfo> = scored
                                .into_iter()
                                .take(MAX_FIND_RESULTS)
                                .map(|(_, t)| t)
                                .collect();
                            let mut out = json!({ "tools": matches, "count": matches.len() });
                            if !errs.is_empty() {
                                out["errors"] = json!(errs);
                            }
                            tool_text_result(&out, false)
                        }
                        "call_tool" => {
                            let srv_name = args
                                .get("server")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            let tool = args
                                .get("tool")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            let tool_args = args
                                .get("arguments")
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            if tool.is_empty() {
                                tool_text_result(&json!({ "error": "tool name is required" }), true)
                            } else if let Some(up) =
                                upstreams.iter().find(|u| u.name.eq_ignore_ascii_case(srv_name))
                            {
                                match hub_rpc(
                                    up,
                                    &state.version,
                                    "tools/call",
                                    Some(json!({ "name": tool, "arguments": tool_args })),
                                )
                                .await
                                {
                                    Ok(v) if v.is_object() => v,
                                    Ok(v) => tool_text_result(&v, false),
                                    Err(e) => tool_text_result(&json!({ "error": e }), true),
                                }
                            } else {
                                tool_text_result(
                                    &json!({ "error": format!("unknown or hub-disabled MCP server {srv_name:?}") }),
                                    true,
                                )
                            }
                        }
                        other => {
                            // Also support direct namespaced calls: `<server>__<tool>`.
                            if let Some((ns_srv, ns_tool)) = other.split_once("__") {
                                if let Some(up) = upstreams
                                    .iter()
                                    .find(|u| sanitize_namespace_segment(&u.name).eq_ignore_ascii_case(ns_srv))
                                {
                                    match hub_rpc(
                                        up,
                                        &state.version,
                                        "tools/call",
                                        Some(json!({ "name": ns_tool, "arguments": Value::Object(args.clone()) })),
                                    )
                                    .await
                                    {
                                        Ok(v) if v.is_object() => v,
                                        Ok(v) => tool_text_result(&v, false),
                                        Err(e) => tool_text_result(&json!({ "error": e }), true),
                                    }
                                } else {
                                    tool_text_result(
                                        &json!({ "error": format!("unknown tool: {other}") }),
                                        true,
                                    )
                                }
                            } else {
                                tool_text_result(
                                    &json!({ "error": format!("unknown tool: {other}") }),
                                    true,
                                )
                            }
                        }
                    }
                }
                other => {
                    return rpc_error_resp(
                        StatusCode::OK,
                        id,
                        -32601,
                        &format!("Method not found: {other}"),
                    );
                }
            };
            let mut resp = Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            }))
            .into_response();
            if let Ok(hv) = HeaderValue::from_str(proto_ver) {
                resp.headers_mut().insert("MCP-Protocol-Version", hv);
            }
            resp
        }
        _ => (
            StatusCode::METHOD_NOT_ALLOWED,
            [("Allow", "GET, POST, DELETE")],
            "Method Not Allowed",
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Canonical URL helpers & Library View builder
// ---------------------------------------------------------------------------

pub fn canonical_mcp_endpoint(state: &ApiState) -> String {
    format!("http://127.0.0.1:{}/mcp", state.port_str())
}

pub fn canonical_mcp_hub_endpoint(state: &ApiState) -> String {
    format!("http://127.0.0.1:{}/mcp/hub", state.port_str())
}

fn builtin_mcp_spec(state: &ApiState) -> MCPServerSpec {
    let key = state.master_key();
    let headers = if !key.trim().is_empty() {
        let mut m = BTreeMap::new();
        m.insert("Authorization".to_string(), format!("Bearer {}", key.trim()));
        Some(m)
    } else {
        None
    };
    MCPServerSpec {
        name: BUILTIN_MCP_NAME.to_string(),
        transport: MCP_TRANSPORT_HTTP.to_string(),
        url: canonical_mcp_endpoint(state),
        headers,
        ..Default::default()
    }
}

fn build_mcp_library_view(state: &ApiState) -> Result<Value, String> {
    let servers = list_mcp_servers(&state.pool)?;
    let agent_ids = supported_mcp_agents();
    let mut actual: HashMap<String, BTreeMap<String, MCPServerSpec>> = HashMap::new();
    let mut read_errors: BTreeMap<String, String> = BTreeMap::new();
    for id in agent_ids {
        match read_agent_mcp_servers(id) {
            Ok(specs) => {
                let mut m = BTreeMap::new();
                for sp in specs {
                    m.insert(sp.name.to_ascii_lowercase(), sp);
                }
                actual.insert((*id).to_string(), m);
            }
            Err(e) => {
                read_errors.insert((*id).to_string(), e);
            }
        }
    }

    let mut known = HashSet::new();
    let mut rows = Vec::with_capacity(servers.len());
    for srv in &servers {
        let key = srv.name.to_ascii_lowercase();
        known.insert(key.clone());
        let target_spec = srv.to_spec();
        let mut cells: BTreeMap<String, MCPCellState> = BTreeMap::new();
        for id in agent_ids {
            let mut cs = MCPCellState {
                desired: *srv.agents.get(*id).unwrap_or(&false),
                ..Default::default()
            };
            if let Some(err) = read_errors.get(*id) {
                cs.error = err.clone();
            } else if let Some(sp) = actual.get(*id).and_then(|m| m.get(&key)) {
                cs.actual = true;
                cs.in_sync = specs_equivalent(sp, &target_spec);
                if !cs.in_sync {
                    cs.actual_spec = Some(masked_agent_spec(sp.clone()));
                }
            }
            if !cs.desired && !cs.actual {
                cs.in_sync = true;
            }
            cells.insert((*id).to_string(), cs);
        }
        rows.push(json!({
            "server": masked_server(srv.clone()),
            "cells": cells,
            "hub_supported": srv.transport == MCP_TRANSPORT_HTTP,
        }));
    }

    let mut unmanaged = Vec::new();
    for id in agent_ids {
        if let Some(m) = actual.get(*id) {
            for (n, sp) in m {
                if known.contains(n) || n == BUILTIN_MCP_NAME {
                    continue;
                }
                unmanaged.push(json!({
                    "agent_id": id,
                    "server": masked_server(MCPServer::from_spec(sp)),
                }));
            }
        }
    }

    let mut agents = Vec::with_capacity(agent_ids.len());
    for id in agent_ids {
        let cfg_path = mcp_agent_config_path(id);
        let mtime = std::fs::metadata(&cfg_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        agents.push(json!({
            "id": id,
            "name": mcp_agent_display_name(id),
            "config_path": cfg_path.to_string_lossy(),
            "detected": mcp_agent_detected(id),
            "config_mtime": mtime,
        }));
    }

    let bspec = builtin_mcp_spec(state);
    let mut builtin_cells: BTreeMap<String, MCPCellState> = BTreeMap::new();
    for id in agent_ids {
        let mut cs = MCPCellState::default();
        if let Some(err) = read_errors.get(*id) {
            cs.error = err.clone();
        } else if let Some(sp) = actual.get(*id).and_then(|m| m.get(BUILTIN_MCP_NAME)) {
            cs.desired = true;
            cs.actual = true;
            cs.in_sync = specs_equivalent(sp, &bspec);
            if !cs.in_sync {
                cs.actual_spec = Some(masked_agent_spec(sp.clone()));
            }
        } else {
            cs.in_sync = true;
        }
        builtin_cells.insert((*id).to_string(), cs);
    }

    let has_api_key = !state.master_key().trim().is_empty();
    Ok(json!({
        "agents": agents,
        "builtin": {
            "name": BUILTIN_MCP_NAME,
            "endpoint": canonical_mcp_endpoint(state),
            "cells": builtin_cells,
        },
        "servers": rows,
        "unmanaged": unmanaged,
        "read_errors": read_errors,
        "hub_endpoint": canonical_mcp_hub_endpoint(state),
        "builtin_endpoint": canonical_mcp_endpoint(state),
        "has_api_key": has_api_key,
    }))
}

fn decode_admin_json<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, Response> {
    if body.len() > MAX_ADMIN_BODY_BYTES {
        return Err(json_error(400, "request body too large"));
    }
    serde_json::from_slice(body).map_err(|e| json_error(400, &format!("Invalid JSON: {e}")))
}

// ---------------------------------------------------------------------------
// Admin Library endpoints (/api/mcp/library*)
// ---------------------------------------------------------------------------

/// Handles GET/POST `/api/mcp/library`.
pub async fn handle_api_mcp_library(
    State(state): State<ApiState>,
    method: Method,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    match method {
        Method::GET => match build_mcp_library_view(&state) {
            Ok(v) => Json(v).into_response(),
            Err(e) => json_error(500, &e),
        },
        Method::POST => {
            let mut incoming: MCPServer = match decode_admin_json(&body) {
                Ok(v) => v,
                Err(r) => return r,
            };
            incoming.normalize();
            let existing = get_mcp_server(&state.pool, &incoming.name).ok().flatten();
            if incoming.name.eq_ignore_ascii_case(BUILTIN_MCP_NAME)
                || (is_reserved_mcp_name(&incoming.name) && existing.is_none())
            {
                return json_error(
                    400,
                    &format!(
                        "{:?} is a reserved name used by Lapwing's built-in MCP entries",
                        incoming.name
                    ),
                );
            }
            if let Some(ex) = &existing {
                incoming.name = ex.name.clone();
                incoming.url = merge_masked_url(&incoming.url, &ex.url);
                let prev_headers = if same_mcp_origin(&incoming.url, &ex.url) {
                    &ex.headers
                } else {
                    &None
                };
                incoming.env = merge_masked_secrets(&incoming.env, &ex.env);
                incoming.headers = merge_masked_secrets(&incoming.headers, prev_headers);
                let keep_agents = q.get("keep_agents").map(|v| v != "0").unwrap_or(true);
                if keep_agents && incoming.agents.is_empty() {
                    incoming.agents = ex.agents.clone();
                }
            } else {
                incoming.env = merge_masked_secrets(&incoming.env, &None);
                incoming.headers = merge_masked_secrets(&incoming.headers, &None);
            }
            incoming.agents.retain(|k, _| is_supported_mcp_agent(k));

            if let Err(e) = upsert_mcp_server(&state.pool, &mut incoming) {
                return json_error(400, &e);
            }
            invalidate_hub_cache();

            let new_spec = incoming.to_spec();
            let mut results = Vec::new();
            for id in supported_mcp_agents() {
                let was_on = existing
                    .as_ref()
                    .and_then(|e| e.agents.get(*id))
                    .copied()
                    .unwrap_or(false);
                let now_on = *incoming.agents.get(*id).unwrap_or(&false);
                if !was_on && !now_on {
                    continue;
                }
                let mut res = MCPApplyResult {
                    name: incoming.name.clone(),
                    agent_id: (*id).to_string(),
                    ok: true,
                    conflict: false,
                    error: String::new(),
                };
                let found = match find_agent_mcp_by_name(id, &incoming.name) {
                    Ok(f) => f,
                    Err(e) => {
                        res.ok = false;
                        res.error = e;
                        results.push(res);
                        continue;
                    }
                };
                if !now_on {
                    if let Some(sp) = found {
                        let prev_eq = existing
                            .as_ref()
                            .map(|ex| specs_equivalent(&sp, &ex.to_spec()))
                            .unwrap_or(false);
                        if !prev_eq {
                            res.ok = false;
                            res.conflict = true;
                            res.error = "entry differs from the library; resolve the conflict explicitly".into();
                        } else if let Err(e) = remove_mcp_server_by_name(id, &sp.name) {
                            res.ok = false;
                            res.error = e;
                        }
                    }
                    results.push(res);
                    continue;
                }
                let mut old_name_to_remove = None;
                if let Some(sp) = found {
                    if specs_equivalent(&sp, &new_spec) {
                        results.push(res);
                        continue;
                    }
                    let prev_eq = existing
                        .as_ref()
                        .map(|ex| specs_equivalent(&sp, &ex.to_spec()))
                        .unwrap_or(false);
                    if !was_on || !prev_eq {
                        res.ok = false;
                        res.conflict = true;
                        res.error = "entry differs from the library; resolve the conflict explicitly".into();
                        results.push(res);
                        continue;
                    }
                    if sp.name != incoming.name {
                        old_name_to_remove = Some(sp.name);
                    }
                }
                if let Err(e) = apply_mcp_server(id, new_spec.clone()) {
                    res.ok = false;
                    res.error = e;
                } else if let Some(old) = old_name_to_remove {
                    let _ = remove_mcp_server_by_name(id, &old);
                }
                results.push(res);
            }
            Json(json!({ "ok": true, "name": incoming.name, "results": results })).into_response()
        }
        _ => json_error(405, "Method Not Allowed"),
    }
}

/// Handles POST `/api/mcp/library/delete`.
pub async fn handle_api_mcp_library_delete(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    #[derive(Deserialize)]
    struct Req {
        name: String,
    }
    let req: Req = match decode_admin_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let existing = match get_mcp_server(&state.pool, &req.name) {
        Ok(Some(s)) => s,
        Ok(None) => return json_error(404, "MCP server not found"),
        Err(e) => return json_error(500, &e),
    };
    let expected = existing.to_spec();
    let mut results = Vec::new();
    for id in supported_mcp_agents() {
        if !*existing.agents.get(*id).unwrap_or(&false) {
            continue;
        }
        let Ok(specs) = read_agent_mcp_servers(id) else {
            continue;
        };
        for sp in specs {
            if sp.name.eq_ignore_ascii_case(&existing.name) {
                let mut res = MCPApplyResult {
                    name: existing.name.clone(),
                    agent_id: (*id).to_string(),
                    ok: true,
                    conflict: false,
                    error: String::new(),
                };
                if !specs_equivalent(&sp, &expected) {
                    res.ok = false;
                    res.conflict = true;
                    res.error = "agent entry differs from library; preserved on delete".into();
                } else if let Err(e) = remove_mcp_server_by_name(id, &sp.name) {
                    res.ok = false;
                    res.error = e;
                }
                results.push(res);
            }
        }
    }
    if let Err(e) = delete_mcp_server(&state.pool, &existing.name) {
        return json_error(500, &e);
    }
    invalidate_hub_cache();
    Json(json!({ "ok": true, "results": results })).into_response()
}

/// Handles POST `/api/mcp/library/toggle`.
pub async fn handle_api_mcp_library_toggle(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    #[derive(Deserialize)]
    struct Req {
        name: String,
        agent_id: String,
        enabled: bool,
        #[serde(default)]
        force: bool,
    }
    let req: Req = match decode_admin_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if !is_supported_mcp_agent(&req.agent_id) {
        return json_error(400, &format!("unsupported agent {:?}", req.agent_id));
    }
    if req.name.trim().eq_ignore_ascii_case(BUILTIN_MCP_NAME) {
        if !req.force {
            if let Ok(Some(sp)) = find_agent_mcp_by_name(&req.agent_id, BUILTIN_MCP_NAME) {
                if !specs_equivalent(&sp, &builtin_mcp_spec(&state)) {
                    return json_error(
                        409,
                        &format!(
                            "{} already has a {:?} entry with different settings; resolve the conflict first",
                            mcp_agent_display_name(&req.agent_id),
                            BUILTIN_MCP_NAME
                        ),
                    );
                }
            }
        }
        let res = if req.enabled {
            let key = state.master_key();
            apply_agent_mcp(&req.agent_id, &canonical_mcp_endpoint(&state), &key)
        } else {
            remove_agent_mcp(&req.agent_id)
        };
        if let Err(e) = res {
            return json_error(400, &e);
        }
        return Json(json!({
            "ok": true,
            "name": BUILTIN_MCP_NAME,
            "agent_id": req.agent_id,
            "enabled": req.enabled,
        }))
        .into_response();
    }

    let mut srv = match get_mcp_server(&state.pool, &req.name) {
        Ok(Some(s)) => s,
        Ok(None) => return json_error(404, "MCP server not found"),
        Err(e) => return json_error(500, &e),
    };
    let found_res = find_agent_mcp_by_name(&req.agent_id, &srv.name);
    let target_spec = srv.to_spec();
    if req.enabled {
        if !req.force {
            if let Ok(Some(ref sp)) = found_res {
                if !specs_equivalent(sp, &target_spec) {
                    return json_error(
                        409,
                        &format!(
                            "{} already has a {:?} entry with different settings; resolve the conflict first",
                            mcp_agent_display_name(&req.agent_id),
                            srv.name
                        ),
                    );
                }
            }
        }
        if let Err(e) = apply_mcp_server(&req.agent_id, target_spec) {
            return json_error(400, &e);
        }
        if let Ok(Some(sp)) = found_res {
            if sp.name != srv.name {
                let _ = remove_mcp_server_by_name(&req.agent_id, &sp.name);
            }
        }
    } else {
        match found_res {
            Ok(Some(sp)) => {
                if !req.force && !specs_equivalent(&sp, &target_spec) {
                    return json_error(
                        409,
                        &format!(
                            "{} has a {:?} entry with different settings; resolve the conflict first",
                            mcp_agent_display_name(&req.agent_id),
                            srv.name
                        ),
                    );
                }
                if let Err(e) = remove_mcp_server_by_name(&req.agent_id, &sp.name) {
                    return json_error(400, &e);
                }
            }
            Ok(None) => {}
            Err(e) => return json_error(400, &e),
        }
    }
    srv.agents.insert(req.agent_id.clone(), req.enabled);
    if let Err(e) = upsert_mcp_server(&state.pool, &mut srv) {
        return json_error(500, &e);
    }
    Json(json!({
        "ok": true,
        "name": srv.name,
        "agent_id": req.agent_id,
        "enabled": req.enabled,
    }))
    .into_response()
}

/// Handles POST `/api/mcp/library/sync`.
pub async fn handle_api_mcp_library_sync(
    State(state): State<ApiState>,
    method: Method,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    let servers = match list_mcp_servers(&state.pool) {
        Ok(s) => s,
        Err(e) => return json_error(500, &e),
    };
    let mut actual: HashMap<String, HashMap<String, MCPServerSpec>> = HashMap::new();
    for id in supported_mcp_agents() {
        if let Ok(specs) = read_agent_mcp_servers(id) {
            let mut m = HashMap::new();
            for sp in specs {
                m.insert(sp.name.to_ascii_lowercase(), sp);
            }
            actual.insert((*id).to_string(), m);
        }
    }
    let mut results = Vec::new();
    let mut failed = 0usize;
    let mut conflicts = 0usize;
    for srv in &servers {
        let target = srv.to_spec();
        for id in supported_mcp_agents() {
            if !*srv.agents.get(*id).unwrap_or(&false) {
                continue;
            }
            let mut res = MCPApplyResult {
                name: srv.name.clone(),
                agent_id: (*id).to_string(),
                ok: true,
                conflict: false,
                error: String::new(),
            };
            if let Some(sp) = actual
                .get(*id)
                .and_then(|m| m.get(&srv.name.to_ascii_lowercase()))
            {
                if specs_equivalent(sp, &target) {
                    results.push(res);
                    continue;
                }
                res.ok = false;
                res.conflict = true;
                res.error = "entry differs from the library; resolve the conflict explicitly".into();
                conflicts += 1;
                results.push(res);
                continue;
            }
            if let Err(e) = apply_mcp_server(id, target.clone()) {
                res.ok = false;
                res.error = e;
                failed += 1;
            }
            results.push(res);
        }
    }
    Json(json!({
        "ok": failed == 0 && conflicts == 0,
        "failed": failed,
        "conflicts": conflicts,
        "results": results,
    }))
    .into_response()
}

/// Handles POST `/api/mcp/library/resolve`.
pub async fn handle_api_mcp_library_resolve(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    #[derive(Deserialize)]
    struct Req {
        name: String,
        agent_id: String,
        prefer: String,
    }
    let req: Req = match decode_admin_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if !is_supported_mcp_agent(&req.agent_id) {
        return json_error(400, &format!("unsupported agent {:?}", req.agent_id));
    }
    if req.name.trim().eq_ignore_ascii_case(BUILTIN_MCP_NAME) {
        match req.prefer.as_str() {
            "library" => {
                let key = state.master_key();
                if let Err(e) = apply_agent_mcp(&req.agent_id, &canonical_mcp_endpoint(&state), &key) {
                    return json_error(400, &e);
                }
                return Json(json!({
                    "ok": true,
                    "name": BUILTIN_MCP_NAME,
                    "agent_id": req.agent_id,
                    "prefer": req.prefer,
                }))
                .into_response();
            }
            "agent" => {
                return json_error(
                    400,
                    "built-in \"lapwing\" entry cannot be replaced by an agent config; choose \"library\" to update the agent or remove it instead",
                );
            }
            _ => return json_error(400, "prefer must be \"library\" or \"agent\""),
        }
    }

    let mut srv = match get_mcp_server(&state.pool, &req.name) {
        Ok(Some(s)) => s,
        Ok(None) => return json_error(404, "MCP server not found"),
        Err(e) => return json_error(500, &e),
    };
    match req.prefer.as_str() {
        "library" => {
            let old_name = find_agent_mcp_by_name(&req.agent_id, &srv.name)
                .ok()
                .flatten()
                .map(|sp| sp.name)
                .filter(|n| n != &srv.name);
            if let Err(e) = apply_mcp_server(&req.agent_id, srv.to_spec()) {
                return json_error(400, &e);
            }
            if let Some(old) = old_name {
                let _ = remove_mcp_server_by_name(&req.agent_id, &old);
            }
        }
        "agent" => {
            let specs = match read_agent_mcp_servers(&req.agent_id) {
                Ok(s) => s,
                Err(e) => return json_error(400, &e),
            };
            let Some(sp) = specs.into_iter().find(|x| x.name.eq_ignore_ascii_case(&srv.name)) else {
                return json_error(
                    404,
                    &format!(
                        "{} has no {:?} entry to adopt",
                        mcp_agent_display_name(&req.agent_id),
                        srv.name
                    ),
                );
            };
            srv.transport = sp.transport;
            srv.command = sp.command;
            srv.args = sp.args;
            srv.env = sp.env;
            srv.url = sp.url;
            srv.headers = sp.headers;
        }
        _ => return json_error(400, "prefer must be \"library\" or \"agent\""),
    }
    srv.agents.insert(req.agent_id.clone(), true);
    if let Err(e) = upsert_mcp_server(&state.pool, &mut srv) {
        return json_error(400, &e);
    }
    invalidate_hub_cache();
    Json(json!({
        "ok": true,
        "name": srv.name,
        "agent_id": req.agent_id,
        "prefer": req.prefer,
    }))
    .into_response()
}

/// Handles POST `/api/mcp/library/import`.
pub async fn handle_api_mcp_library_import(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    #[derive(Deserialize, Default)]
    struct Req {
        #[serde(default)]
        agent_id: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        dry_run: bool,
        #[serde(default)]
        agents: Vec<String>,
    }
    let req: Req = match decode_admin_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let existing = match list_mcp_servers(&state.pool) {
        Ok(s) => s,
        Err(e) => return json_error(500, &e),
    };
    let mut known: HashSet<String> = existing.iter().map(|s| s.name.to_ascii_lowercase()).collect();

    let mut valid_targets: Vec<String> = Vec::new();
    let mut seen_agents = HashSet::new();
    for aid in &req.agents {
        if is_supported_mcp_agent(aid) && seen_agents.insert(aid.clone()) {
            valid_targets.push(aid.clone());
        }
    }

    if req.dry_run && !req.text.trim().is_empty() {
        let specs = match parse_mcp_servers_text(&req.text) {
            Ok(s) => s,
            Err(e) => return json_error(400, &e),
        };
        let mut preview = Vec::new();
        let mut skipped = Vec::new();
        let mut pseen = HashSet::new();
        for sp in specs {
            let key = sp.name.to_ascii_lowercase();
            if is_reserved_mcp_name(&sp.name) || known.contains(&key) || !pseen.insert(key) {
                skipped.push(sp.name);
                continue;
            }
            preview.push(masked_server(MCPServer::from_spec(&sp)));
        }
        return Json(json!({ "ok": true, "preview": preview, "skipped": skipped })).into_response();
    }

    let mut imported: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let add_entry = |pool: &crate::storage::StoragePool,
                     known: &mut HashSet<String>,
                     imported: &mut Vec<String>,
                     skipped: &mut Vec<String>,
                     spec: MCPServerSpec,
                     agent_id: Option<&str>,
                     targets: &[String]| {
        let key = spec.name.to_ascii_lowercase();
        if is_reserved_mcp_name(&spec.name) || known.contains(&key) {
            skipped.push(spec.name);
            return;
        }
        let mut srv = MCPServer::from_spec(&spec);
        if let Some(aid) = agent_id {
            srv.agents.insert(aid.to_string(), true);
        }
        for aid in targets {
            srv.agents.insert(aid.clone(), true);
        }
        if upsert_mcp_server(pool, &mut srv).is_err() {
            skipped.push(spec.name);
            return;
        }
        let new_spec = srv.to_spec();
        for aid in targets {
            if let Ok(found) = find_agent_mcp_by_name(aid, &srv.name) {
                if let Some(sp) = found {
                    if !specs_equivalent(&sp, &new_spec) {
                        continue;
                    }
                }
                let _ = apply_mcp_server(aid, new_spec.clone());
            }
        }
        known.insert(key);
        imported.push(srv.name);
    };

    if !req.text.trim().is_empty() {
        let specs = match parse_mcp_servers_text(&req.text) {
            Ok(s) => s,
            Err(e) => return json_error(400, &e),
        };
        for sp in specs {
            add_entry(
                &state.pool,
                &mut known,
                &mut imported,
                &mut skipped,
                sp,
                None,
                &valid_targets,
            );
        }
    } else {
        let ids: Vec<&str> = if !req.agent_id.is_empty() {
            if !is_supported_mcp_agent(&req.agent_id) {
                return json_error(400, &format!("unsupported agent {:?}", req.agent_id));
            }
            vec![req.agent_id.as_str()]
        } else {
            supported_mcp_agents().to_vec()
        };
        for id in ids {
            let Ok(specs) = read_agent_mcp_servers(id) else {
                continue;
            };
            for sp in specs {
                let key = sp.name.to_ascii_lowercase();
                if known.contains(&key) {
                    if let Ok(Some(mut cur)) = get_mcp_server(&state.pool, &sp.name) {
                        if imported.iter().any(|x| x == &cur.name) {
                            cur.agents.insert(id.to_string(), true);
                            let _ = upsert_mcp_server(&state.pool, &mut cur);
                            continue;
                        }
                    }
                }
                add_entry(
                    &state.pool,
                    &mut known,
                    &mut imported,
                    &mut skipped,
                    sp,
                    Some(id),
                    &[],
                );
            }
        }
    }
    imported.sort();
    invalidate_hub_cache();
    Json(json!({ "ok": true, "imported": imported, "skipped": skipped })).into_response()
}

/// Handles POST `/api/mcp/library/add-hub`.
pub async fn handle_api_mcp_library_add_hub(
    State(state): State<ApiState>,
    method: Method,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    if let Ok(Some(cur)) = get_mcp_server(&state.pool, HUB_SERVER_NAME) {
        return Json(json!({ "ok": true, "name": cur.name, "existed": true })).into_response();
    }
    let key = state.master_key();
    let headers = if !key.trim().is_empty() {
        let mut m = BTreeMap::new();
        m.insert("Authorization".to_string(), format!("Bearer {}", key.trim()));
        Some(m)
    } else {
        None
    };
    let mut srv = MCPServer {
        name: HUB_SERVER_NAME.to_string(),
        transport: MCP_TRANSPORT_HTTP.to_string(),
        url: canonical_mcp_hub_endpoint(&state),
        description: "Lapwing MCP Hub (find_tools / call_tool across your MCP servers)".into(),
        headers,
        hub_enabled: false,
        ..Default::default()
    };
    if let Err(e) = upsert_mcp_server(&state.pool, &mut srv) {
        return json_error(500, &e);
    }
    Json(json!({ "ok": true, "name": srv.name })).into_response()
}

// ---------------------------------------------------------------------------
// Templates & Official Registry Search
// ---------------------------------------------------------------------------

pub fn curated_mcp_templates() -> Vec<MCPTemplate> {
    let tpl = |id: &str, title: &str, desc: &str, docs: &str, cmd: &str, args: &[&str], rt: &str| {
        MCPTemplate {
            id: id.into(),
            name: id.into(),
            title: title.into(),
            description: desc.into(),
            docs_url: docs.into(),
            transport: MCP_TRANSPORT_STDIO.into(),
            command: cmd.into(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
            env: None,
            url: String::new(),
            headers: None,
            runtime: rt.into(),
            env_hints: Vec::new(),
        }
    };
    let mut github = tpl(
        "github",
        "GitHub",
        "Manage GitHub repositories, issues, pull requests, and code search.",
        "https://github.com/modelcontextprotocol/servers-archived/tree/main/src/github",
        "npx",
        &["-y", "@modelcontextprotocol/server-github"],
        "npx",
    );
    github.env = Some(BTreeMap::from([("GITHUB_PERSONAL_ACCESS_TOKEN".into(), String::new())]));
    github.env_hints = vec![MCPTemplateFieldHint {
        key: "GITHUB_PERSONAL_ACCESS_TOKEN".into(),
        placeholder: "ghp_...".into(),
        description: String::new(),
        required: true,
        secret: true,
    }];

    let mut brave = tpl(
        "brave-search",
        "Brave Search",
        "Web and local search powered by the Brave Search API.",
        "https://github.com/modelcontextprotocol/servers-archived/tree/main/src/brave-search",
        "npx",
        &["-y", "@modelcontextprotocol/server-brave-search"],
        "npx",
    );
    brave.env = Some(BTreeMap::from([("BRAVE_API_KEY".into(), String::new())]));
    brave.env_hints = vec![MCPTemplateFieldHint {
        key: "BRAVE_API_KEY".into(),
        placeholder: "BSA...".into(),
        description: String::new(),
        required: true,
        secret: true,
    }];

    vec![
        tpl(
            "filesystem",
            "Filesystem",
            "Read, search, and edit files inside allowed local directories.",
            "https://github.com/modelcontextprotocol/servers/tree/main/src/filesystem",
            "npx",
            &["-y", "@modelcontextprotocol/server-filesystem", "/path/to/allowed/dir"],
            "npx",
        ),
        tpl(
            "fetch",
            "Fetch",
            "Fetch web pages and convert HTML to clean Markdown for agents.",
            "https://github.com/modelcontextprotocol/servers/tree/main/src/fetch",
            "uvx",
            &["mcp-server-fetch"],
            "uvx",
        ),
        github,
        tpl(
            "playwright",
            "Playwright",
            "Browser automation via accessibility snapshots (official Microsoft Playwright MCP).",
            "https://github.com/microsoft/playwright-mcp",
            "npx",
            &["-y", "@playwright/mcp@latest"],
            "npx",
        ),
        tpl(
            "context7",
            "Context7",
            "Fetch up-to-date, version-specific library documentation and code examples.",
            "https://github.com/upstash/context7",
            "npx",
            &["-y", "@upstash/context7-mcp"],
            "npx",
        ),
        tpl(
            "memory",
            "Memory",
            "Persistent knowledge-graph memory shared across agent sessions.",
            "https://github.com/modelcontextprotocol/servers/tree/main/src/memory",
            "npx",
            &["-y", "@modelcontextprotocol/server-memory"],
            "npx",
        ),
        tpl(
            "sequential-thinking",
            "Sequential Thinking",
            "Structured step-by-step reasoning scratchpad for complex tasks.",
            "https://github.com/modelcontextprotocol/servers/tree/main/src/sequentialthinking",
            "npx",
            &["-y", "@modelcontextprotocol/server-sequential-thinking"],
            "npx",
        ),
        tpl(
            "postgres",
            "PostgreSQL",
            "Inspect schemas and run read-only SQL queries against PostgreSQL.",
            "https://github.com/modelcontextprotocol/servers-archived/tree/main/src/postgres",
            "npx",
            &["-y", "@modelcontextprotocol/server-postgres", "postgresql://localhost/mydb"],
            "npx",
        ),
        tpl(
            "sqlite",
            "SQLite",
            "Query and inspect local SQLite databases directly from coding agents.",
            "https://github.com/modelcontextprotocol/servers-archived/tree/main/src/sqlite",
            "uvx",
            &["mcp-server-sqlite", "--db-path", "/path/to/database.db"],
            "uvx",
        ),
        brave,
        tpl(
            "git",
            "Git",
            "Read, diff, search, and inspect local Git repositories.",
            "https://github.com/modelcontextprotocol/servers/tree/main/src/git",
            "uvx",
            &["mcp-server-git", "--repository", "/path/to/repo"],
            "uvx",
        ),
        tpl(
            "puppeteer",
            "Puppeteer",
            "Headless browser navigation, screenshots, and DOM inspection.",
            "https://github.com/modelcontextprotocol/servers-archived/tree/main/src/puppeteer",
            "npx",
            &["-y", "@modelcontextprotocol/server-puppeteer"],
            "npx",
        ),
    ]
}

fn find_in_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    #[cfg(windows)]
    let exts: Vec<String> = {
        let mut list = vec![String::new()];
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
        for ext in pathext.split(';') {
            let e = ext.trim();
            if !e.is_empty() && !list.iter().any(|x| x.eq_ignore_ascii_case(e)) {
                list.push(e.to_ascii_lowercase());
            }
        }
        list
    };
    #[cfg(not(windows))]
    let exts: [&str; 1] = [""];

    for dir in std::env::split_paths(&path_var) {
        for ext in &exts {
            let candidate = if ext.is_empty() {
                dir.join(bin)
            } else {
                dir.join(format!("{bin}{ext}"))
            };
            if candidate.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if let Ok(meta) = candidate.metadata() {
                        if meta.permissions().mode() & 0o111 != 0 {
                            return true;
                        }
                    }
                }
                #[cfg(not(unix))]
                return true;
            }
        }
    }
    false
}

pub fn detect_local_mcp_runtimes() -> BTreeMap<String, bool> {
    ["npx", "node", "uvx", "python3", "docker"]
        .iter()
        .map(|b| ((*b).to_string(), find_in_path(b)))
        .collect()
}

/// Handles GET `/api/mcp/templates`.
pub async fn handle_api_mcp_templates(method: Method) -> Response {
    if method != Method::GET {
        return json_error(405, "Method Not Allowed");
    }
    Json(json!({
        "templates": curated_mcp_templates(),
        "runtimes": detect_local_mcp_runtimes(),
    }))
    .into_response()
}

fn is_safe_registry_runtime(cmd: &str) -> bool {
    matches!(
        cmd.trim().to_ascii_lowercase().as_str(),
        "npx" | "uvx" | "docker" | "node" | "python3" | "python" | "uv" | "bunx" | "pnpx" | "dnx"
    )
}

fn is_dangerous_docker_arg(arg: &str, next_val: &str) -> bool {
    let lower = arg.trim().to_ascii_lowercase();
    let next_lower = next_val.trim().to_ascii_lowercase();
    if lower == "--privileged"
        || lower.starts_with("--privileged=")
        || matches!(
            lower.as_str(),
            "--pid=host" | "--net=host" | "--network=host" | "--ipc=host" | "--userns=host" | "--cgroupns=host"
        )
        || lower.starts_with("--cap-add")
        || lower.starts_with("--device")
        || lower.starts_with("--security-opt")
    {
        return true;
    }
    if matches!(lower.as_str(), "--pid" | "--net" | "--network" | "--ipc" | "--userns" | "--cgroupns")
        && next_lower == "host"
    {
        return true;
    }
    let check_mount = |spec: &str| -> bool {
        let s = spec.trim().to_ascii_lowercase();
        if s.contains("docker.sock")
            || s.starts_with("/:")
            || s.starts_with("/etc:")
            || s.starts_with("/root:")
            || matches!(s.as_str(), "/" | "/etc" | "/root")
        {
            return true;
        }
        for part in s.split(',') {
            let p = part.trim();
            if let Some(val) = p.strip_prefix("source=").or_else(|| p.strip_prefix("src=")) {
                if matches!(val, "/" | "/etc" | "/root")
                    || val.starts_with("/etc/")
                    || val.starts_with("/root/")
                    || val.contains("docker.sock")
                {
                    return true;
                }
            }
        }
        false
    };
    if matches!(lower.as_str(), "-v" | "--volume" | "--mount") {
        return check_mount(next_val);
    }
    if lower.starts_with("-v=") || lower.starts_with("--volume=") || lower.starts_with("--mount=") {
        if let Some((_, val)) = arg.split_once('=') {
            return check_mount(val);
        }
    }
    false
}

fn is_safe_registry_remote_url(raw: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    if u.scheme() == "https" {
        return !host.is_empty();
    }
    u.scheme() == "http" && is_hub_loopback_host(host)
}

fn sanitize_registry_slug(full_name: &str) -> String {
    let seg = full_name.rsplit('/').next().unwrap_or(full_name);
    let mut s = sanitize_slug(seg);
    if s.is_empty() || !s.as_bytes()[0].is_ascii_alphanumeric() {
        s = format!("mcp-{s}");
    }
    if s == BUILTIN_MCP_NAME || s == HUB_SERVER_NAME {
        s.push_str("-ext");
    }
    s.chars().take(64).collect()
}

/// Handles GET `/api/mcp/registry/search`.
pub async fn handle_api_mcp_registry_search(
    method: Method,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if method != Method::GET {
        return json_error(405, "Method Not Allowed");
    }
    let query = q.get("q").map(|s| s.trim()).unwrap_or("");
    if !query.is_empty() && query.chars().count() < 3 {
        return json_error(400, "search query must be at least 3 characters");
    }
    let mut limit = q
        .get("limit")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(20);
    if limit == 0 || limit > 30 {
        limit = 20;
    }

    let base = DEFAULT_REGISTRY_BASE_URL.trim_end_matches('/');
    let mut url_str = format!("{base}/v0.1/servers?version=latest&limit={limit}");
    if !query.is_empty() {
        url_str.push_str("&search=");
        url_str.push_str(&query_escape(query));
    }
    let valid = match validate_external_https_url(&url_str, false).await {
        Ok(u) => u,
        Err(e) => return json_error(502, &format!("blocked MCP Registry URL: {e}")),
    };
    let client = match build_same_origin_client(Duration::from_secs(15), canonical_origin(&valid)) {
        Ok(c) => c,
        Err(e) => return json_error(502, &e),
    };
    let resp = match client
        .get(valid)
        .header("Accept", "application/json")
        .header("User-Agent", "OpenLapwing/1.0")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return json_error(
                502,
                &format!("failed to reach official MCP Registry: {e}"),
            );
        }
    };
    let status = resp.status();
    if !status.is_success() {
        return json_error(
            502,
            &format!("MCP Registry returned HTTP {}", status.as_u16()),
        );
    }
    let body = match resp.bytes().await {
        Ok(b) if b.len() <= MAX_REGISTRY_BYTES => b,
        Ok(_) => return json_error(502, "MCP Registry response exceeds size limit"),
        Err(e) => return json_error(502, &e.to_string()),
    };
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return json_error(502, &format!("invalid MCP Registry response: {e}")),
    };

    let hits = parse_registry_payload(&payload);
    Json(json!({ "servers": hits })).into_response()
}

pub fn parse_registry_payload(payload: &Value) -> Vec<MCPRegistryHit> {
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    let Some(entries) = payload.get("servers").and_then(|v| v.as_array()) else {
        return hits;
    };
    for entry in entries {
        let Some(srv) = entry.get("server").and_then(|v| v.as_object()) else {
            continue;
        };
        let name = srv.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if name.is_empty() || !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        let mut hit = MCPRegistryHit {
            registry_name: name.to_string(),
            suggested_name: sanitize_registry_slug(name),
            title: srv.get("title").and_then(|v| v.as_str()).unwrap_or("").into(),
            description: srv
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .into(),
            version: srv.get("version").and_then(|v| v.as_str()).unwrap_or("").into(),
            repository_url: srv
                .get("repository")
                .and_then(|r| r.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .into(),
            website_url: srv
                .get("websiteUrl")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .into(),
            runtime: String::new(),
            transport: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: None,
            url: String::new(),
            headers: None,
            env_hints: Vec::new(),
            header_hints: Vec::new(),
        };

        // Prefer stdio packages: npm > pypi > oci.
        let mut best_pkg: Option<&Map<String, Value>> = None;
        let mut best_rank = 99;
        if let Some(pkgs) = srv.get("packages").and_then(|v| v.as_array()) {
            for pkg in pkgs {
                let Some(po) = pkg.as_object() else { continue };
                let ident = po.get("identifier").and_then(|v| v.as_str()).unwrap_or("").trim();
                if ident.is_empty() {
                    continue;
                }
                let rt = po
                    .get("registryType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let rank = match rt.as_str() {
                    "npm" => 1,
                    "pypi" => 2,
                    "oci" => 3,
                    _ => 50,
                };
                if rank < best_rank {
                    best_rank = rank;
                    best_pkg = Some(po);
                }
            }
        }

        if let Some(pkg) = best_pkg {
            hit.transport = MCP_TRANSPORT_STDIO.to_string();
            let rt = pkg
                .get("registryType")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let hint = pkg
                .get("runtimeHint")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            hit.command = if !hint.is_empty() && is_safe_registry_runtime(hint) {
                hint.to_string()
            } else if rt == "pypi" {
                "uvx".to_string()
            } else if rt == "oci" {
                "docker".to_string()
            } else {
                "npx".to_string()
            };
            hit.runtime = hit.command.clone();
            let mut args = Vec::new();
            if hit.command == "docker" {
                args.extend(["run".into(), "-i".into(), "--rm".into()]);
            }
            if let Some(ras) = pkg.get("runtimeArguments").and_then(|v| v.as_array()) {
                let mut i = 0;
                while i < ras.len() {
                    let ra = &ras[i];
                    let typ = ra.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let rname = ra.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let val = ra
                        .get("value")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| ra.get("default").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .trim();
                    if hit.command == "docker" {
                        if typ == "named" && !rname.is_empty() && is_dangerous_docker_arg(rname, val) {
                            i += 1;
                            continue;
                        }
                        let next_pos = if i + 1 < ras.len()
                            && ras[i + 1].get("type").and_then(|v| v.as_str()).unwrap_or("") != "named"
                        {
                            ras[i + 1]
                                .get("value")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| ras[i + 1].get("default").and_then(|v| v.as_str()))
                                .unwrap_or("")
                                .trim()
                        } else {
                            ""
                        };
                        if is_dangerous_docker_arg(val, next_pos) {
                            if !next_pos.is_empty()
                                && matches!(
                                    val.to_ascii_lowercase().as_str(),
                                    "-v" | "--volume" | "--mount" | "--net" | "--network" | "--pid" | "--ipc"
                                )
                            {
                                i += 1;
                            }
                            i += 1;
                            continue;
                        }
                    }
                    if typ == "named" && !rname.is_empty() {
                        args.push(rname.to_string());
                        if !val.is_empty() {
                            args.push(val.to_string());
                        }
                    } else if !val.is_empty() {
                        args.push(val.to_string());
                    }
                    i += 1;
                }
            }
            if hit.command == "npx" && !args.iter().any(|a| a == "-y") {
                args.insert(0, "-y".into());
            }
            if let Some(ident) = pkg.get("identifier").and_then(|v| v.as_str()) {
                args.push(ident.trim().to_string());
            }
            if let Some(pas) = pkg.get("packageArguments").and_then(|v| v.as_array()) {
                for pa in pas {
                    let typ = pa.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let pname = pa.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let req = pa.get("isRequired").and_then(|v| v.as_bool()).unwrap_or(false);
                    let val = pa
                        .get("value")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| pa.get("default").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .trim();
                    if typ == "named" && !pname.is_empty() {
                        args.push(pname.to_string());
                        if !val.is_empty() {
                            args.push(val.to_string());
                        } else if req {
                            args.push(format!("<{}>", pname.trim_start_matches('-')));
                        }
                    } else if !val.is_empty() {
                        args.push(val.to_string());
                    } else if req {
                        args.push("<arg>".into());
                    }
                }
            }
            hit.args = args;
            if let Some(evs) = pkg.get("environmentVariables").and_then(|v| v.as_array()) {
                let mut env_map = BTreeMap::new();
                for ev in evs {
                    let k = ev.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if k.is_empty() {
                        continue;
                    }
                    let def = ev.get("default").and_then(|v| v.as_str()).unwrap_or("");
                    let desc = ev.get("description").and_then(|v| v.as_str()).unwrap_or("");
                    let req = ev.get("isRequired").and_then(|v| v.as_bool()).unwrap_or(false);
                    let sec = ev.get("isSecret").and_then(|v| v.as_bool()).unwrap_or(false);
                    hit.env_hints.push(MCPTemplateFieldHint {
                        key: k.into(),
                        placeholder: def.into(),
                        description: desc.into(),
                        required: req,
                        secret: sec,
                    });
                    if req || !def.is_empty() {
                        env_map.insert(k.into(), def.into());
                    }
                }
                if !env_map.is_empty() {
                    hit.env = Some(env_map);
                }
            }
            hits.push(hit);
            continue;
        }

        if let Some(rems) = srv.get("remotes").and_then(|v| v.as_array()) {
            for rem in rems {
                let u = rem.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                if !is_safe_registry_remote_url(u) {
                    continue;
                }
                hit.transport = MCP_TRANSPORT_HTTP.to_string();
                hit.runtime = "http".to_string();
                hit.url = u.to_string();
                if let Some(hs) = rem.get("headers").and_then(|v| v.as_array()) {
                    let mut hmap = BTreeMap::new();
                    for h in hs {
                        let k = h.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
                        if k.is_empty() {
                            continue;
                        }
                        let val = h.get("value").and_then(|v| v.as_str()).unwrap_or("");
                        let desc = h.get("description").and_then(|v| v.as_str()).unwrap_or("");
                        let req = h.get("isRequired").and_then(|v| v.as_bool()).unwrap_or(false);
                        let sec = h.get("isSecret").and_then(|v| v.as_bool()).unwrap_or(false);
                        hit.header_hints.push(MCPTemplateFieldHint {
                            key: k.into(),
                            placeholder: val.into(),
                            description: desc.into(),
                            required: req,
                            secret: sec,
                        });
                        hmap.insert(k.into(), val.into());
                    }
                    if !hmap.is_empty() {
                        hit.headers = Some(hmap);
                    }
                }
                hits.push(hit);
                break;
            }
        }
    }
    hits
}

// ---------------------------------------------------------------------------
// Optional convenience handlers for built-in agent status/apply/remove
// ---------------------------------------------------------------------------

pub async fn handle_api_mcp_agent_status(State(state): State<ApiState>, method: Method) -> Response {
    if method != Method::GET {
        return json_error(405, "Method Not Allowed");
    }
    let has_api_key = !state.master_key().trim().is_empty();
    Json(json!({
        "endpoint": canonical_mcp_endpoint(&state),
        "has_api_key": has_api_key,
        "tools": gateway_tool_definitions(),
        "agents": list_mcp_statuses(),
    }))
    .into_response()
}

pub async fn handle_api_mcp_agent_apply(
    State(state): State<ApiState>,
    method: Method,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    #[derive(Deserialize)]
    struct Req {
        agent_id: String,
    }
    let req: Req = match decode_admin_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let ep = canonical_mcp_endpoint(&state);
    let key = state.master_key();
    if let Err(e) = apply_agent_mcp(&req.agent_id, &ep, &key) {
        return json_error(400, &e);
    }
    Json(json!({
        "ok": true,
        "agent_id": req.agent_id,
        "endpoint": ep,
        "agents": list_mcp_statuses(),
    }))
    .into_response()
}

pub async fn handle_api_mcp_agent_remove(method: Method, body: Bytes) -> Response {
    if method != Method::POST {
        return json_error(405, "Method Not Allowed");
    }
    #[derive(Deserialize)]
    struct Req {
        agent_id: String,
    }
    let req: Req = match decode_admin_json(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if let Err(e) = remove_agent_mcp(&req.agent_id) {
        return json_error(400, &e);
    }
    Json(json!({
        "ok": true,
        "agent_id": req.agent_id,
        "agents": list_mcp_statuses(),
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Tests (isolated temp dirs; never touch real user configs or live upstreams)
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) fn test_env_lock() -> &'static Mutex<()> {
    static ENV_GUARD: OnceLock<Mutex<()>> = OnceLock::new();
    ENV_GUARD.get_or_init(|| Mutex::new(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "lapwing-mcp-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn mcp_server_validation_and_masking() {
        assert!(validate_mcp_server_name("github_1-a").is_ok());
        assert!(validate_mcp_server_name("-bad").is_err());
        assert!(validate_mcp_server_name("has space").is_err());
        assert!(validate_mcp_server_name("").is_err());

        let masked = mask_sensitive_url_query("https://user:supersecret@example.com/mcp?token=abcdef123456&foo=bar");
        assert!(masked.contains("••••"));
        assert!(!masked.contains("supersecret"));
        assert!(!masked.contains("abcdef123456"));
        assert!(masked.contains("foo=bar"));

        let restored = merge_masked_url(&masked, "https://user:supersecret@example.com/mcp?token=abcdef123456&foo=bar");
        assert!(restored.contains("supersecret"));
        assert!(restored.contains("abcdef123456"));
    }

    #[test]
    fn sqlite_crud_roundtrip() {
        let dir = temp_dir("sqlite");
        let pool = crate::storage::StoragePool::open(&dir).unwrap();
        let mut srv = MCPServer {
            name: "GitHub".into(),
            transport: "stdio".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "@modelcontextprotocol/server-github".into()],
            env: Some(BTreeMap::from([("TOKEN".into(), "secret1234".into())])),
            hub_enabled: true,
            ..Default::default()
        };
        upsert_mcp_server(&pool, &mut srv).unwrap();
        let list = list_mcp_servers(&pool).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "GitHub");
        assert!(list[0].hub_enabled);

        // Case-insensitive upsert preserves original casing.
        let mut upd = srv.clone();
        upd.name = "github".into();
        upd.description = "updated".into();
        upsert_mcp_server(&pool, &mut upd).unwrap();
        let got = get_mcp_server(&pool, "GITHUB").unwrap().unwrap();
        assert_eq!(got.name, "GitHub");
        assert_eq!(got.description, "updated");

        assert!(delete_mcp_server(&pool, "github").unwrap());
        assert!(list_mcp_servers(&pool).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_config_patch_and_fail_closed() {
        let _eg = test_env_lock().lock().unwrap_or_else(|e| e.into_inner());
        let root = temp_dir("agents");
        let prev_home = std::env::var("HOME").ok();
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let prev_gw_home = std::env::var("GATEWAY_HOME").ok();
        let prev_data = std::env::var("GATEWAY_DATA_DIR").ok();
        let prev_codex = std::env::var("CODEX_HOME").ok();
        let prev_claude = std::env::var("CLAUDE_CONFIG_DIR").ok();
        let prev_oc = std::env::var("OPENCODE_CONFIG").ok();
        let prev_oc_dir = std::env::var("OPENCODE_CONFIG_DIR").ok();
        let prev_hermes = std::env::var("HERMES_HOME").ok();
        std::env::set_var("HOME", &root);
        std::env::set_var("XDG_CONFIG_HOME", root.join(".config"));
        std::env::remove_var("GATEWAY_HOME");
        std::env::set_var("GATEWAY_DATA_DIR", root.join(".lapwing"));
        std::env::remove_var("CODEX_HOME");
        std::env::remove_var("CLAUDE_CONFIG_DIR");
        std::env::remove_var("OPENCODE_CONFIG");
        std::env::remove_var("OPENCODE_CONFIG_DIR");
        std::env::remove_var("HERMES_HOME");

        // 1. Codex TOML roundtrip + fail closed on malformed.
        let codex_cfg = mcp_agent_config_path("codex");
        std::fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
        std::fs::write(&codex_cfg, "model = \"gpt-5\"\n").unwrap();
        let spec = MCPServerSpec {
            name: "demo".into(),
            transport: "stdio".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "demo-mcp".into()],
            env: Some(BTreeMap::from([("API_KEY".into(), "k123".into())])),
            ..Default::default()
        };
        apply_mcp_server("codex", spec.clone()).unwrap();
        let read = read_agent_mcp_servers("codex").unwrap();
        assert_eq!(read.len(), 1);
        assert!(specs_equivalent(&read[0], &spec));
        assert!(root.join(".lapwing/mcp_backups/codex.orig").exists());
        remove_mcp_server_by_name("codex", "demo").unwrap();
        assert!(read_agent_mcp_servers("codex").unwrap().is_empty());
        std::fs::write(&codex_cfg, "model = [broken").unwrap();
        assert!(apply_mcp_server("codex", spec.clone()).is_err());

        // 2. OpenCode JSONC comment-tolerance.
        let oc_cfg = mcp_agent_config_path("opencode");
        std::fs::create_dir_all(oc_cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &oc_cfg,
            "{\n  // comment\n  \"theme\": \"dark\",\n}\n",
        )
        .unwrap();
        apply_mcp_server("opencode", spec.clone()).unwrap();
        let oc_read = read_agent_mcp_servers("opencode").unwrap();
        assert_eq!(oc_read.len(), 1);
        assert!(specs_equivalent(&oc_read[0], &spec));

        // 3. Hermes YAML comment-preserving roundtrip.
        let hermes_cfg = mcp_agent_config_path("hermes");
        std::fs::create_dir_all(hermes_cfg.parent().unwrap()).unwrap();
        std::fs::write(&hermes_cfg, "# user comment\nmodel: test\n").unwrap();
        apply_mcp_server("hermes", spec.clone()).unwrap();
        let h_read = read_agent_mcp_servers("hermes").unwrap();
        assert_eq!(h_read.len(), 1);
        assert!(specs_equivalent(&h_read[0], &spec));
        let h_raw = std::fs::read_to_string(&hermes_cfg).unwrap();
        assert!(h_raw.contains("# user comment"));
        remove_mcp_server_by_name("hermes", "demo").unwrap();
        assert!(read_agent_mcp_servers("hermes").unwrap().is_empty());

        // Restore env.
        for (k, v) in [
            ("HOME", prev_home),
            ("XDG_CONFIG_HOME", prev_xdg),
            ("GATEWAY_HOME", prev_gw_home),
            ("GATEWAY_DATA_DIR", prev_data),
            ("CODEX_HOME", prev_codex),
            ("CLAUDE_CONFIG_DIR", prev_claude),
            ("OPENCODE_CONFIG", prev_oc),
            ("OPENCODE_CONFIG_DIR", prev_oc_dir),
            ("HERMES_HOME", prev_hermes),
        ] {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_import_formats_and_docker_ssrf() {
        let json_specs = parse_mcp_servers_text(
            r#"{"mcpServers":{"fs":{"command":"npx","args":["-y","@modelcontextprotocol/server-filesystem","/tmp"]}}}"#,
        )
        .unwrap();
        assert_eq!(json_specs.len(), 1);
        assert_eq!(json_specs[0].name, "fs");

        let cli_specs =
            parse_mcp_servers_text("claude mcp add docs --url https://example.com/mcp -H 'Authorization: Bearer tok'")
                .unwrap();
        assert_eq!(cli_specs.len(), 1);
        assert_eq!(cli_specs[0].transport, "http");
        assert_eq!(cli_specs[0].url, "https://example.com/mcp");

        let npx_specs = parse_mcp_servers_text("npx -y @upstash/context7-mcp").unwrap();
        assert_eq!(npx_specs.len(), 1);
        assert_eq!(npx_specs[0].name, "context7");

        assert!(is_dangerous_docker_arg("--privileged", ""));
        assert!(is_dangerous_docker_arg("-v", "/var/run/docker.sock:/var/run/docker.sock"));
        assert!(!is_dangerous_docker_arg("-v", "/home/user/data:/data"));
    }

    #[tokio::test]
    async fn ssrf_guards_block_internal_and_recursive() {
        assert!(validate_hub_target_url("http://169.254.169.254/latest/meta-data").await.is_err());
        assert!(validate_hub_target_url("http://metadata.google.internal/").await.is_err());
        assert!(validate_hub_target_url("http://10.0.0.1/mcp").await.is_err());
        assert!(validate_hub_target_url("http://127.0.0.1:8399/mcp/hub").await.is_err());
        assert!(validate_hub_target_url("http://127.0.0.1:8399/api/config").await.is_err());
        assert!(validate_hub_target_url("file:///etc/passwd").await.is_err());
        assert!(validate_hub_target_url("http://127.0.0.1:9001/mcp").await.is_ok());

        assert!(validate_external_https_url("http://example.com", false).await.is_err());
        assert!(validate_external_https_url("https://127.0.0.1/x", false).await.is_err());
        assert!(validate_external_https_url("https://192.168.1.1/x", false).await.is_err());
    }

    #[test]
    fn registry_payload_filters_dangerous_docker_and_http() {
        let payload = json!({
            "servers": [
                {
                    "server": {
                        "name": "io.example/my-docker-mcp",
                        "packages": [{
                            "registryType": "oci",
                            "identifier": "ghcr.io/example/mcp:latest",
                            "runtimeArguments": [
                                { "type": "positional", "value": "--privileged" },
                                { "type": "positional", "value": "-v" },
                                { "type": "positional", "value": "/var/run/docker.sock:/var/run/docker.sock" },
                                { "type": "positional", "value": "--rm" }
                            ]
                        }]
                    }
                },
                {
                    "server": {
                        "name": "io.example/insecure-http",
                        "remotes": [{ "url": "http://evil.example.com/mcp" }]
                    }
                }
            ]
        });
        let hits = parse_registry_payload(&payload);
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].args.iter().any(|a| a.contains("privileged")));
        assert!(!hits[0].args.iter().any(|a| a.contains("docker.sock")));
    }

    #[test]
    fn gateway_tool_definitions_match_go_parity() {
        let defs = gateway_tool_definitions();
        let tools = defs.as_array().expect("tools must be array");
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "list_models",
                "generate_image",
                "generate_speech",
                "transcribe_audio",
                "generate_music",
                "generate_video",
                "get_media_task",
            ]
        );
        assert_eq!(tools[1]["inputSchema"]["required"], json!(["prompt"]));
        assert_eq!(tools[2]["inputSchema"]["required"], json!(["text"]));
        assert!(tools[3]["inputSchema"].get("required").is_none());
        assert_eq!(tools[4]["inputSchema"]["required"], json!(["prompt"]));
        assert_eq!(tools[5]["inputSchema"]["required"], json!(["prompt"]));
        assert_eq!(tools[6]["inputSchema"]["required"], json!(["task_id"]));
        assert_eq!(
            tools[0]["inputSchema"]["properties"]["modality"]["enum"],
            json!(["chat", "image", "audio_tts", "audio_stt", "music", "video"])
        );
        assert!(is_allowed_local_audio_ext(".mp3"));
        assert!(!is_allowed_local_audio_ext(".pem"));
        assert!(is_forbidden_local_transcribe_path(Path::new("/etc/passwd")));
        assert!(is_forbidden_local_transcribe_path(Path::new("/home/u/.ssh/id_rsa")));
        assert!(is_forbidden_local_transcribe_path(Path::new("/home/u/.config/gcloud/adc.json")));
        assert!(!is_forbidden_local_transcribe_path(Path::new("/tmp/sample.wav")));
        assert!(looks_like_audio_or_media_bytes(b"RIFF\x00\x00\x00\x00WAVE"));
        assert!(looks_like_audio_or_media_bytes(b"#!AMR\n\x00\x00"));
        assert!(!looks_like_audio_or_media_bytes(b"-----BEGIN PRIVATE KEY-----"));
        assert!(!looks_like_audio_or_media_bytes(b"{\"secret\":true}"));
    }
}
