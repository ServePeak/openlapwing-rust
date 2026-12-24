//! M1 gate (bidirectional backup parity):
//!  1. Rust decrypts the committed Go-generated golden fixture
//!     (`scripts/contract_oracle/fixtures/golden-backup.lapwing-backup`,
//!     passphrase `oracle-golden-passphrase`) and checks counts + no
//!     plaintext leakage in the envelope bytes.
//!  2. Rust encrypts a fresh payload; the Go helper
//!     (`scripts/contract_oracle/backupcheck`, real
//!     `internal/config.ParseAndDecryptBackup`) decrypts it and checks
//!     counts. Wrong passphrases fail on both sides.

mod common;

use std::collections::HashMap;

use lapwingd::backup::{
    decrypt_backup, encrypt_backup, BackupError, BackupPayload, BackupProvider, BackupRoute,
    BackupRouteTarget,
};
use lapwingd::catalog::{ModelHealth, ModelPrice};

use common::{repo_root, run_go_helper, TempArea};

const GOLDEN_PASSPHRASE: &str = "oracle-golden-passphrase";

#[test]
fn rust_decrypts_go_golden_fixture() {
    let path = repo_root()
        .join("scripts/contract_oracle/fixtures/golden-backup.lapwing-backup");
    let raw = std::fs::read(&path).unwrap_or_else(|e| panic!("read golden fixture {}: {e}", path.display()));

    // No plaintext leakage: fake secrets / model ids must not appear in
    // the encrypted envelope bytes.
    let text = String::from_utf8_lossy(&raw);
    assert!(!text.contains("sk-test-"), "golden envelope leaks sk-test-* plaintext");
    assert!(!text.contains("oracle-chat-model"), "golden envelope leaks plaintext model id");
    assert!(!text.contains("oracle-openai"), "golden envelope leaks plaintext provider name");

    let (env, payload) = decrypt_backup(&raw, GOLDEN_PASSPHRASE).expect("rust decrypts Go golden backup");
    assert_eq!(env.format, "lapwing-backup");
    assert_eq!(env.version, 1);
    assert!(env.encrypted);
    assert!(env.include_secrets);
    assert_eq!(env.kdf.as_deref(), Some("pbkdf2-sha256"));
    assert_eq!(env.iterations, Some(210_000));
    assert_eq!(env.cipher.as_deref(), Some("aes-256-gcm"));

    assert_eq!(payload.provider_count(), 17, "golden providers");
    assert_eq!(payload.model_count(), 3652, "golden total models");
    assert_eq!(payload.route_count(), 25, "golden custom routes");

    let openai = payload
        .providers
        .iter()
        .find(|p| p.name == "oracle-openai")
        .expect("golden contains oracle-openai");
    assert!(openai.models.contains(&"oracle-chat-model".to_string()));
    assert_eq!(openai.model_context.get("oracle-chat-model"), Some(&128000));
    let price = openai.model_pricing.get("oracle-chat-model").expect("pricing");
    assert_eq!(price.input_per_1m, Some(1.5));
    assert_eq!(price.output_per_1m, Some(3.0));
    // Secrets ARE inside the decrypted payload (that's the point of the
    // encrypted backup), they just never appear in the envelope bytes.
    assert_eq!(openai.api_key, "sk-test-openai-001");
    assert_eq!(
        openai.custom_headers.get("X-Oracle-Custom").map(|s| s.as_str()),
        Some("oracle-custom-value-123")
    );
    assert!(openai.custom_body.contains_key("oracle_custom_body_field"));

    assert!(matches!(
        decrypt_backup(&raw, "definitely-wrong-passphrase"),
        Err(BackupError::WrongPassphrase)
    ));
}

fn parity_payload() -> BackupPayload {
    BackupPayload {
        host: "127.0.0.1".into(),
        port: "18499".into(),
        default_model: "auto".into(),
        active_providers: vec!["rust-provider".into(), "rust-second".into()],
        providers: vec![
            BackupProvider {
                name: "rust-provider".into(),
                provider_type: "openai_compatible".into(),
                base_url: "http://127.0.0.1:18500/v1".into(),
                api_key: "sk-test-rust-parity".into(),
                models: vec!["rust-model-a".into(), "rust-model-b".into(), "rust-model-c".into()],
                model_status: HashMap::from([(
                    "rust-model-a".to_string(),
                    ModelHealth {
                        available: true,
                        latency_ms: 10,
                        updated_at: 1700000000,
                        ..Default::default()
                    },
                )]),
                model_context: HashMap::from([("rust-model-a".to_string(), 64000)]),
                model_pricing: HashMap::from([(
                    "rust-model-a".to_string(),
                    ModelPrice {
                        input_per_1m: Some(2.0),
                        output_per_1m: Some(4.0),
                        currency: "USD".into(),
                    },
                )]),
                custom_headers: HashMap::from([("X-Rust-Parity".to_string(), "1".to_string())]),
                ..Default::default()
            },
            BackupProvider {
                name: "rust-second".into(),
                provider_type: "anthropic".into(),
                base_url: "http://127.0.0.1:18500".into(),
                api_key: "sk-test-rust-second".into(),
                models: vec!["rust-model-d".into(), "rust-model-e".into()],
                ..Default::default()
            },
        ],
        routes: vec![BackupRoute {
            id: "rust-route".into(),
            strategy: "priority".into(),
            enabled: Some(true),
            targets: vec![BackupRouteTarget {
                provider: "rust-provider".into(),
                model: "rust-model-a".into(),
                enabled: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn rust_encrypt_go_decrypts_via_backupcheck() {
    let area = TempArea::new("backup-parity");
    let payload = parity_payload();
    let raw = encrypt_backup(&payload, "rust-parity-passphrase", true).expect("rust encrypt");

    // Envelope bytes must not leak plaintext secrets/models.
    let text = String::from_utf8_lossy(&raw);
    assert!(!text.contains("sk-test-rust-parity"), "rust envelope leaked secret");
    assert!(!text.contains("rust-model-a"), "rust envelope leaked model id");

    let file = area.root.join("rust-encrypted.lapwing-backup");
    std::fs::write(&file, &raw).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // Rust round-trip first.
    let (_env, decoded) = decrypt_backup(&raw, "rust-parity-passphrase").expect("rust roundtrip");
    assert_eq!(decoded.provider_count(), 2);
    assert_eq!(decoded.model_count(), 5);
    assert_eq!(decoded.route_count(), 1);

    // Go decrypts it with the real internal/config implementation.
    let file_arg = file.to_string_lossy().into_owned();
    let (ok, out) = run_go_helper(
        &area,
        "backupcheck",
        &[
            "-decrypt", &file_arg,
            "-passphrase", "rust-parity-passphrase",
            "-expect-providers", "2",
            "-expect-models", "5",
            "-expect-routes", "1",
        ],
        false,
    );
    assert!(ok, "go backupcheck failed: {out}");
    assert!(out.contains("BACKUPCHECK OK providers=2 models=5 routes=1"), "backupcheck output: {out}");

    // Go rejects the wrong passphrase (exit nonzero, FAIL line).
    let (ok, out) = run_go_helper(
        &area,
        "backupcheck",
        &["-decrypt", &file_arg, "-passphrase", "wrong-passphrase"],
        false,
    );
    assert!(!ok, "go backupcheck must reject wrong passphrase: {out}");
    assert!(out.contains("BACKUPCHECK FAIL"), "backupcheck output: {out}");
}
