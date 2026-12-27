//! `.lapwing-backup` crypto, byte-compatible with
//! `internal/config/backup.go`:
//! PBKDF2-HMAC-SHA256 (210,000 iterations, 16-byte salt, 32-byte key) +
//! AES-256-GCM (12-byte nonce, tag appended), envelope JSON with std
//! base64 fields `salt`/`nonce`/`ciphertext`, format `lapwing-backup`
//! version 1. Validation order, error kinds, iteration bounds, and the
//! "passphrase used untrimmed for KDF, trimmed only for emptiness checks"
//! behavior all mirror Go (`ParseAndDecryptBackup` /
//! `ExportEncryptedBackup`).

use std::collections::HashMap;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use hmac::Hmac;
use pbkdf2::pbkdf2;
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::Sha256;

use crate::catalog::{ModelHealth, ModelPrice, QuotaSpec};

pub const BACKUP_FORMAT: &str = "lapwing-backup";
pub const BACKUP_VERSION: i64 = 1;
pub const BACKUP_PBKDF2_ITERATIONS: u32 = 210_000;
const KDF_NAME: &str = "pbkdf2-sha256";
const CIPHER_NAME: &str = "aes-256-gcm";
const SALT_BYTES: usize = 16;
const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 12;
const MIN_ITERATIONS: i64 = 10_000;
const MAX_ITERATIONS: i64 = 2_000_000;

#[derive(Debug)]
pub enum BackupError {
    /// Go `ErrPassphraseRequired`.
    PassphraseRequired,
    /// Go `ErrWrongPassphrase` (GCM open failure).
    WrongPassphrase,
    /// Go `ErrInvalidBackup` (+ detail).
    InvalidBackup(String),
    /// Other export-time errors (e.g. short passphrase with secrets).
    Other(String),
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackupError::PassphraseRequired => write!(f, "passphrase is required to decrypt backup"),
            BackupError::WrongPassphrase => write!(f, "invalid passphrase or corrupted backup"),
            BackupError::InvalidBackup(m) => write!(f, "invalid backup format: {m}"),
            BackupError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for BackupError {}

pub type BackupResult<T> = Result<T, BackupError>;

fn invalid(msg: impl Into<String>) -> BackupError {
    BackupError::InvalidBackup(msg.into())
}

/// Envelope mirror of Go `BackupEnvelope` (field order preserved for
/// serialization; `omitempty` -> skip-if-none).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupEnvelope {
    pub format: String,
    pub version: i64,
    #[serde(default)]
    pub created_at: String,
    pub encrypted: bool,
    #[serde(default)]
    pub include_secrets: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kdf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iterations: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub salt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cipher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ciphertext: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<BackupPayload>,
}

/// Mirror of Go `BackupPayload`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupPayload {
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: String,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    #[serde(default)]
    pub default_model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fallback_model: String,
    #[serde(default)]
    pub active_providers: Vec<String>,
    #[serde(default)]
    pub affinity_policy: String,
    #[serde(default)]
    pub allow_lan: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_fallback: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_retention_days: Option<i64>,
    #[serde(default)]
    pub verbose_logging: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimize_to_tray: Option<bool>,
    #[serde(default)]
    pub providers: Vec<BackupProvider>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<BackupRoute>,
    /// Go `[]model.MCPServer`; preserved verbatim as raw JSON (
    /// MCP is dropped from the Rust daemon per DESIGN §3, but backups
    /// round-tripping through Rust must not silently lose the field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub setup_completed: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl BackupPayload {
    pub fn provider_count(&self) -> usize {
        self.providers.len()
    }
    pub fn model_count(&self) -> usize {
        self.providers.iter().map(|p| p.models.len()).sum()
    }
    pub fn route_count(&self) -> usize {
        self.routes.len()
    }
}

/// Mirror of Go `ProviderConfig` (JSON field names identical).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupProvider {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(rename = "type")]
    pub provider_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auth_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub location: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub credentials_json: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub model_status: HashMap<String, ModelHealth>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub models_fetched_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_spec: Option<QuotaSpec>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub model_quotas: HashMap<String, QuotaSpec>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub quota_mode: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub model_pricing: HashMap<String, ModelPrice>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub model_context: HashMap<String, i64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub model_free: HashMap<String, bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free: Option<bool>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub custom_headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub custom_body: HashMap<String, Box<RawValue>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key_expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payg_amount: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_amount: Option<f64>,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// Mirror of Go `RouteConfig`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupRoute {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub strategy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub min_context: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<BackupRouteTarget>,
}

/// Mirror of Go `RouteTarget`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackupRouteTarget {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub free_mode: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub route: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exceptions: Vec<crate::catalog::RouteExceptionData>,
}

fn derive_key(passphrase: &str, salt: &[u8], iterations: u32) -> [u8; KEY_BYTES] {
    let mut key = [0u8; KEY_BYTES];
    // Go passes the *untrimmed* passphrase to PBKDF2; mirror exactly.
    // Callers guarantee iterations >= 10_000 (decrypt bounds-checks, encrypt
    // uses the 210k constant), the only failure mode of pbkdf2() here.
    let _ = pbkdf2::<Hmac<Sha256>>(passphrase.as_bytes(), salt, iterations, &mut key);
    key
}

/// `YYYY-MM-DDTHH:MM:SSZ` in UTC (Go `time.RFC3339`), no chrono dependency.
pub fn format_rfc3339_utc(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs = epoch_secs.rem_euclid(86_400);
    let (h, mi, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    // Civil-from-days algorithm (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_rfc3339_utc(secs)
}

fn decode_b64_field(value: &Option<String>, what: &str) -> BackupResult<Vec<u8>> {
    let raw = value.as_deref().unwrap_or("");
    BASE64
        .decode(raw.as_bytes())
        .map_err(|_| invalid(format!("invalid {what}")))
}

/// Decrypt + validate a `.lapwing-backup` envelope exactly like Go
/// `ParseAndDecryptBackup`. Returns the envelope and typed payload.
pub fn decrypt_backup(raw: &[u8], passphrase: &str) -> BackupResult<(BackupEnvelope, BackupPayload)> {
    let text = String::from_utf8_lossy(raw);
    if text.trim().is_empty() {
        return Err(invalid("empty backup content"));
    }
    let env: BackupEnvelope =
        serde_json::from_slice(raw).map_err(|e| invalid(format!("{e}")))?;
    if env.format != BACKUP_FORMAT {
        return Err(invalid(format!("unsupported format {:?}", env.format)));
    }
    if env.version != BACKUP_VERSION {
        return Err(invalid(format!("unsupported version {}", env.version)));
    }
    if !env.encrypted {
        return match env.payload.clone() {
            Some(p) => Ok((env, p)),
            None => Err(invalid("missing payload")),
        };
    }
    if passphrase.trim().is_empty() {
        return Err(BackupError::PassphraseRequired);
    }
    if env.kdf.as_deref() != Some(KDF_NAME) {
        return Err(invalid(format!(
            "unsupported kdf {:?}",
            env.kdf.as_deref().unwrap_or("")
        )));
    }
    if env.cipher.as_deref() != Some(CIPHER_NAME) {
        return Err(invalid(format!(
            "unsupported cipher {:?}",
            env.cipher.as_deref().unwrap_or("")
        )));
    }
    let iterations = env.iterations.unwrap_or(0);
    if iterations < MIN_ITERATIONS || iterations > MAX_ITERATIONS {
        return Err(invalid(format!("invalid iterations {iterations}")));
    }
    let salt = decode_b64_field(&env.salt, "salt")?;
    if salt.is_empty() {
        return Err(invalid("invalid salt"));
    }
    let nonce = decode_b64_field(&env.nonce, "nonce")?;
    let ciphertext = decode_b64_field(&env.ciphertext, "ciphertext")?;
    if ciphertext.is_empty() {
        return Err(invalid("invalid ciphertext"));
    }
    let key = derive_key(passphrase, &salt, iterations as u32);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| invalid(format!("init aes cipher: {e}")))?;
    if nonce.len() != NONCE_BYTES {
        return Err(invalid("invalid nonce length"));
    }
    let plain = cipher
        .decrypt(Nonce::from_slice(&nonce), ciphertext.as_slice())
        .map_err(|_| BackupError::WrongPassphrase)?;
    let payload: BackupPayload =
        serde_json::from_slice(&plain).map_err(|e| invalid(format!("corrupted payload: {e}")))?;
    Ok((env, payload))
}

/// Encrypt raw payload JSON bytes into a `.lapwing-backup` envelope like
/// Go `ExportEncryptedBackup`'s crypto half. An all-whitespace passphrase
/// produces an unencrypted envelope embedding the parsed payload.
pub fn encrypt_payload_json(
    plain_json: &[u8],
    passphrase: &str,
    include_secrets: bool,
) -> BackupResult<Vec<u8>> {
    if include_secrets && passphrase.trim().chars().count() < 4 {
        return Err(BackupError::Other(
            "passphrase must be at least 4 characters when including secrets".to_string(),
        ));
    }
    let mut env = BackupEnvelope {
        format: BACKUP_FORMAT.to_string(),
        version: BACKUP_VERSION,
        created_at: now_rfc3339(),
        encrypted: false,
        include_secrets,
        kdf: None,
        iterations: None,
        salt: None,
        cipher: None,
        nonce: None,
        ciphertext: None,
        payload: None,
    };
    if passphrase.trim().is_empty() {
        let payload: BackupPayload =
            serde_json::from_slice(plain_json).map_err(|e| invalid(format!("corrupted payload: {e}")))?;
        env.payload = Some(payload);
    } else {
        let mut salt = [0u8; SALT_BYTES];
        OsRng.fill_bytes(&mut salt);
        let key = derive_key(passphrase, &salt, BACKUP_PBKDF2_ITERATIONS);
        let cipher =
            Aes256Gcm::new_from_slice(&key).map_err(|e| BackupError::Other(format!("init aes cipher: {e}")))?;
        let mut nonce = [0u8; NONCE_BYTES];
        OsRng.fill_bytes(&mut nonce);
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&nonce), plain_json)
            .map_err(|e| BackupError::Other(format!("encrypt payload: {e}")))?;
        env.encrypted = true;
        env.kdf = Some(KDF_NAME.to_string());
        env.iterations = Some(BACKUP_PBKDF2_ITERATIONS as i64);
        env.salt = Some(BASE64.encode(salt));
        env.cipher = Some(CIPHER_NAME.to_string());
        env.nonce = Some(BASE64.encode(nonce));
        env.ciphertext = Some(BASE64.encode(ciphertext));
        env.payload = None;
    }
    // Go marshals with MarshalIndent("", "  "): serde pretty uses 2 spaces.
    // (Go also HTML-escapes <,>,& in strings; serde_json does not. The
    // envelope stays semantically identical and Go decrypts it fine.)
    let raw = serde_json::to_string_pretty(&env)
        .map_err(|e| BackupError::Other(format!("marshal backup envelope: {e}")))?;
    Ok(raw.into_bytes())
}

/// Encrypt a typed payload (compact JSON, like Go `json.Marshal(payload)`).
pub fn encrypt_backup(payload: &BackupPayload, passphrase: &str, include_secrets: bool) -> BackupResult<Vec<u8>> {
    let plain = serde_json::to_vec(payload)
        .map_err(|e| BackupError::Other(format!("marshal backup payload: {e}")))?;
    encrypt_payload_json(&plain, passphrase, include_secrets)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_payload() -> BackupPayload {
        BackupPayload {
            host: "127.0.0.1".into(),
            port: "18499".into(),
            default_model: "auto".into(),
            active_providers: vec!["p1".into()],
            providers: vec![BackupProvider {
                name: "p1".into(),
                provider_type: "openai_compatible".into(),
                api_key: "sk-test-sample".into(),
                models: vec!["m1".into(), "m2".into()],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn rfc3339_formatting() {
        assert_eq!(format_rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_rfc3339_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(format_rfc3339_utc(1_735_689_600), "2025-01-01T00:00:00Z");
    }

    #[test]
    fn encrypt_decrypt_roundtrip_and_errors() {
        let payload = sample_payload();
        let raw = encrypt_backup(&payload, "correct horse", true).expect("encrypt");
        // No plaintext leakage in the encrypted envelope.
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("sk-test-sample"), "ciphertext leaked secret");
        assert!(!text.contains("\"m1\""), "ciphertext leaked model");

        let (env, decoded) = decrypt_backup(&raw, "correct horse").expect("decrypt");
        assert!(env.encrypted);
        assert_eq!(env.iterations, Some(210_000));
        assert_eq!(decoded.provider_count(), 1);
        assert_eq!(decoded.model_count(), 2);
        assert_eq!(decoded.providers[0].api_key, "sk-test-sample");

        assert!(matches!(
            decrypt_backup(&raw, "wrong passphrase"),
            Err(BackupError::WrongPassphrase)
        ));
        assert!(matches!(
            decrypt_backup(&raw, "  "),
            Err(BackupError::PassphraseRequired)
        ));
        assert!(matches!(
            decrypt_backup(b"{}", "x".repeat(5).as_str()),
            Err(BackupError::InvalidBackup(_))
        ));
        assert!(matches!(
            decrypt_backup(b"   ", "correct horse"),
            Err(BackupError::InvalidBackup(_))
        ));
        // Short passphrase with secrets mirrors Go's export-time error.
        assert!(encrypt_backup(&payload, "ab", true).is_err());
    }

    #[test]
    fn unencrypted_envelope_roundtrip() {
        let payload = sample_payload();
        let raw = encrypt_backup(&payload, "", false).expect("encrypt plain");
        let (env, decoded) = decrypt_backup(&raw, "").expect("decrypt plain");
        assert!(!env.encrypted);
        assert_eq!(decoded.model_count(), 2);
    }

    #[test]
    fn iteration_bounds_checked_like_go() {
        let payload = sample_payload();
        let mut raw = encrypt_backup(&payload, "correct horse", true).unwrap();
        // Tamper iterations below Go's minimum (10000): Go rejects before
        // attempting decryption, and so do we.
        let text = String::from_utf8_lossy(&raw).replace("210000", "5");
        raw = text.into_bytes();
        match decrypt_backup(&raw, "correct horse") {
            Err(BackupError::InvalidBackup(m)) => assert!(m.contains("invalid iterations"), "{m}"),
            other => panic!("expected invalid iterations, got: {other:?}"),
        }
    }
}
