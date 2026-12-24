//! M2 gate (stage D): /api/stats, /api/chart, /api/logs(+analytics/clear),
//! /api/backup/export|preview|import round-trip via HTTP, gateway
//! reload/toggle/stop, and M3 501 stubs — against the Go-seeded fixture
//! (2,500 requests) on PORT=18499. Serialized on a mutex (shared port).

mod common;

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use common::{http_raw, kill_quietly, run_ctl, seed_go_fixture, spawn_lapwingd, wait_exit, wait_health, TempArea};

const PORT: u16 = 18499;

fn serial() -> MutexGuard<'static, ()> {
    static M: Mutex<()> = Mutex::new(());
    M.lock().unwrap_or_else(|e| e.into_inner())
}

fn raw(method: &str, path: &str, body: Option<&str>) -> (u32, String) {
    let (status, body, _) = http_raw(PORT, method, path, &[("Content-Type", "application/json")], body)
        .unwrap_or_else(|| panic!("no response for {method} {path}"));
    (status, body)
}

fn get_json(path: &str) -> (u32, serde_json::Value) {
    let (status, body) = raw("GET", path, None);
    let v: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("{path} not JSON ({e}): {}", &body[..body.len().min(300)]));
    (status, v)
}

fn run_seeded<F: FnOnce(&TempArea)>(label: &str, f: F) {
    let area = TempArea::new(label);
    seed_go_fixture(&area);
    let (mut child, _log) = spawn_lapwingd(&area, PORT, None);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (status, _) = wait_health(PORT, Duration::from_secs(15)).expect("healthy");
        assert_eq!(status, 200);
        f(&area);
    }));
    let _ = run_ctl(&area, "shutdown");
    if wait_exit(&mut child, Duration::from_secs(5)).is_none() {
        kill_quietly(&mut child);
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

#[test]
fn stats_chart_logs_and_analytics_parity() {
    let _serial = serial();
    run_seeded("statslogs", |_area| {
        // ---- /api/stats ----
        let (status, v) = get_json("/api/stats");
        assert_eq!(status, 200);
        assert_eq!(v["total_requests"], 2500, "{v}");
        assert_eq!(v["gateway_requests"], 2500);
        assert_eq!(v["upstream_count"], 17);
        assert_eq!(v["available_models"], 3652, "{v}");
        assert_eq!(v["available_provider_model_pairs"], 3652);
        assert_eq!(v["unique_available_models"], 3652);
        assert_eq!(v["paused"], false);
        assert!(v["frozen_providers"].is_null(), "Go nil frozen list: {v}");
        assert!(v.get("quota_usage").is_none(), "no router in M2: {v}");
        assert_eq!(v["providers"].as_array().unwrap().len(), 17);
        let rate = v["success_rate"].as_f64().expect("success_rate");
        assert!(rate > 80.0 && rate < 100.0, "seeded ~90% success: {rate}");
        assert_eq!(v["avg_duration_ms"], v["avg_latency_ms"]);
        assert_eq!(v["hourly_stats"].as_array().unwrap().len(), 24);
        assert_eq!(v["recent_logs"].as_array().unwrap().len(), 30);
        let daily = v["daily_stats"].as_array().expect("daily_stats");
        let daily_total: i64 = daily.iter().map(|d| d["total_calls"].as_i64().unwrap()).sum();
        assert_eq!(daily_total, 2500, "daily rollup covers all seeded rows");
        // Warmup health: every seeded provider has rows -> not idle.
        for p in v["providers"].as_array().unwrap() {
            assert!(p["total_calls"].as_i64().unwrap() > 0, "warmup health {p}");
            assert_eq!(p["active"], true, "{p}");
        }

        // ---- /api/chart ----
        let (status, v) = get_json("/api/chart?range=30d");
        assert_eq!(status, 200);
        assert_eq!(v["range"], "30d");
        assert!(v["all_providers"].as_array().unwrap().iter().any(|p| p == "oracle-openai"));
        assert!(v["all_models"].as_array().unwrap().iter().any(|m| m == "oracle-chat-model"));
        let chart_total: i64 =
            v["points"].as_array().unwrap().iter().map(|pt| pt["total_calls"].as_i64().unwrap()).sum();
        assert_eq!(chart_total, 2500, "30d chart covers all seeded rows");

        let (status, v) = get_json("/api/chart?range=7d&provider=oracle-openai");
        assert_eq!(status, 200);
        assert_eq!(v["points"].as_array().unwrap().len() >= 7, true);
        for pt in v["points"].as_array().unwrap() {
            // by_provider counts only the filtered provider.
            for (prov, _) in pt["by_provider"].as_object().unwrap() {
                assert_eq!(prov, "oracle-openai", "{pt}");
            }
        }

        // ---- /api/logs ----
        let (status, v) = get_json("/api/logs?page=1&page_size=10");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 2500);
        assert_eq!(v["page"], 1);
        assert_eq!(v["page_size"], 10);
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 10);
        let first = &items[0];
        assert!(first["timestamp"].as_str().unwrap().contains('T'), "{first}");
        assert!(first["prompt_tokens"].as_i64().unwrap() > 0);
        assert_eq!(
            first["total_tokens"].as_i64().unwrap(),
            first["prompt_tokens"].as_i64().unwrap() + first["completion_tokens"].as_i64().unwrap(),
            "{first}"
        );
        assert_eq!(
            first["uncached_input_tokens"].as_i64().unwrap(),
            first["prompt_tokens"].as_i64().unwrap() - first["cached_tokens"].as_i64().unwrap(),
            "{first}"
        );
        assert_eq!(first["source"], "gateway");

        let prov = first["provider"].as_str().unwrap().to_string();
        let (status, v2) = get_json(&format!("/api/logs?page=1&page_size=100&provider={prov}"));
        assert_eq!(status, 200);
        assert!(v2["total"].as_i64().unwrap() > 0 && v2["total"].as_i64().unwrap() <= 2500);
        assert!(v2["items"].as_array().unwrap().iter().all(|i| i["provider"] == prov), "{v2}");

        let (status, v) = get_json("/api/logs?status=failed&page_size=100");
        assert_eq!(status, 200);
        assert!(v["total"].as_i64().unwrap() > 0);
        assert!(v["items"].as_array().unwrap().iter().all(|i| i["success"] == false), "{v}");

        let (status, v) = get_json("/api/logs?modality=image");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 0);
        assert_eq!(v["items"].as_array().unwrap().len(), 0);

        let (status, v) = get_json("/api/logs?keyword=contract-oracle-seed");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 2500, "seed client keyword matches every row");

        // page_size clamp (Go: >100 -> 100).
        let (status, v) = get_json("/api/logs?page_size=500");
        assert_eq!(status, 200);
        assert_eq!(v["page_size"], 100);

        // ---- /api/logs/analytics ----
        let (status, v) = get_json("/api/logs/analytics?range=all");
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["summary"]["total_requests"], 2500);
        let succ = v["summary"]["success_requests"].as_i64().unwrap();
        assert!(succ > 2000 && succ < 2500, "seeded ~90%: {succ}");
        let prov_sum: i64 = v["providers"].as_array().unwrap().iter().map(|p| p["requests"].as_i64().unwrap()).sum();
        assert_eq!(prov_sum, 2500);
        let model_sum: i64 = v["models"].as_array().unwrap().iter().map(|m| m["requests"].as_i64().unwrap()).sum();
        assert_eq!(model_sum, 2500);
        let series_sum: i64 = v["series"].as_array().unwrap().iter().map(|s| s["requests"].as_i64().unwrap()).sum();
        assert_eq!(series_sum, 2500);
        assert!(v["filters"]["providers"].as_array().unwrap().iter().any(|p| p == "oracle-openai"));
        assert!(v["filters"]["status_codes"].as_array().unwrap().iter().any(|c| c == 200));

        // Analytics is GET-only in Go.
        let (status, body) = raw("POST", "/api/logs/analytics", Some("{}"));
        assert_eq!(status, 405, "{body}");
        assert!(body.contains("method not allowed"), "{body}");
    });
}

#[test]
fn logs_clear_empties_history() {
    let _serial = serial();
    run_seeded("logsclear", |_area| {
        let (status, v) = get_json("/api/logs?page=1&page_size=1");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 2500);

        let (status, body) = raw("GET", "/api/logs/clear", None);
        assert_eq!(status, 405, "{body}");

        let (status, body) = raw("POST", "/api/logs/clear", Some("{}"));
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"success\":true"), "{body}");

        let (status, v) = get_json("/api/logs?page=1&page_size=1");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 0);
        let (status, v) = get_json("/api/stats");
        assert_eq!(status, 200);
        assert_eq!(v["total_requests"], 0);
    });
}

#[test]
fn backup_export_preview_import_round_trip() {
    let _serial = serial();
    run_seeded("backuphttp", |area| {
        // Export (encrypted, with secrets).
        let (status, body) = raw(
            "POST",
            "/api/backup/export",
            Some(r#"{"passphrase":"test-pass-1234","include_secrets":true}"#),
        );
        assert_eq!(status, 200, "{body}");
        let exp: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(exp["encrypted"], true);
        assert_eq!(exp["provider_count"], 17);
        assert!(exp["filename"].as_str().unwrap().ends_with(".lapwing-backup"));
        let content = exp["content"].as_str().unwrap().to_string();
        assert!(!content.contains("sk-test-openai-001"), "encrypted envelope leaked secret");

        // Wrong passphrase preview -> 400 invalid_passphrase.
        let prev_bad = serde_json::json!({"content": content, "passphrase": "wrong-passphrase"}).to_string();
        let (status, body) = raw("POST", "/api/backup/preview", Some(&prev_bad));
        assert_eq!(status, 400, "{body}");
        assert!(body.contains("invalid_passphrase"), "{body}");
        assert!(body.contains("invalid passphrase or corrupted backup"), "{body}");

        // Correct preview.
        let prev = serde_json::json!({"content": content, "passphrase": "test-pass-1234"}).to_string();
        let (status, body) = raw("POST", "/api/backup/preview", Some(&prev));
        assert_eq!(status, 200, "{body}");
        let pv: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(pv["valid"], true);
        assert_eq!(pv["provider_count"], 17);
        let openai = pv["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "oracle-openai")
            .expect("oracle-openai preview");
        assert_eq!(openai["has_secret"], true);
        assert!(openai["models_count"].as_i64().unwrap() >= 365, "{openai}");

        // Import (replace) round-trips through HTTP.
        let imp = serde_json::json!({
            "content": content, "passphrase": "test-pass-1234",
            "mode": "replace", "apply_device_settings": false
        })
        .to_string();
        let (status, body) = raw("POST", "/api/backup/import", Some(&imp));
        assert_eq!(status, 200, "{body}");
        let iv: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(iv["success"], true);
        assert_eq!(iv["provider_count"], 17);

        // Config still masked, catalog intact after import.
        let (status, body) = raw("GET", "/api/config", None);
        assert_eq!(status, 200);
        assert!(!body.contains("sk-test-openai-001"), "plaintext after import");
        assert!(body.contains("sk-t••••-001"), "mask after import");
        let toml_text = std::fs::read_to_string(area.config_path()).expect("config.toml");
        assert!(!toml_text.contains("sk-test"), "config.toml leak after import:\n{toml_text}");
        let (status, v) = get_json("/api/models?q=oracle-chat-model");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 1);

        // Unencrypted export without secrets: no secret flags.
        let (status, body) = raw(
            "POST",
            "/api/backup/export",
            Some(r#"{"passphrase":"","include_secrets":false}"#),
        );
        assert_eq!(status, 200, "{body}");
        let exp2: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(exp2["encrypted"], false);
        let prev2 = serde_json::json!({"content": exp2["content"], "passphrase": ""}).to_string();
        let (status, body) = raw("POST", "/api/backup/preview", Some(&prev2));
        assert_eq!(status, 200, "{body}");
        let pv2: serde_json::Value = serde_json::from_str(&body).unwrap();
        let openai2 = pv2["providers"].as_array().unwrap().iter().find(|p| p["name"] == "oracle-openai").unwrap();
        assert_eq!(openai2["has_secret"], false);

        // Short passphrase with secrets -> 400 (Go export rule).
        let (status, body) = raw(
            "POST",
            "/api/backup/export",
            Some(r#"{"passphrase":"ab","include_secrets":true}"#),
        );
        assert_eq!(status, 400, "{body}");
        assert!(body.contains("passphrase must be at least 4 characters"), "{body}");

        // Invalid import mode -> 400 invalid_backup.
        let imp_bad = serde_json::json!({
            "content": exp2["content"], "passphrase": "", "mode": "bogus"
        })
        .to_string();
        let (status, body) = raw("POST", "/api/backup/import", Some(&imp_bad));
        assert_eq!(status, 400, "{body}");
        assert!(body.contains("invalid import mode"), "{body}");
        assert!(body.contains("invalid_backup"), "{body}");

        // GET on backup endpoints -> 405 Method Not Allowed (Go capital-M).
        let (status, body) = raw("GET", "/api/backup/export", None);
        assert_eq!(status, 405, "{body}");
        assert!(body.contains("Method Not Allowed"), "{body}");
    });
}

#[test]
fn gateway_toggle_reload_and_m3_stubs() {
    let _serial = serial();
    run_seeded("gatewayctl", |_area| {
        // Toggle pause on/off, reflected in health.
        let (status, body) = raw("POST", "/api/gateway/toggle", Some("{}"));
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"paused\":true"), "{body}");
        let (status, body) = raw("GET", "/api/health", None);
        assert_eq!(status, 200);
        assert!(body.contains("\"paused\":true"), "health paused: {body}");
        let (status, body) = raw("POST", "/api/gateway/toggle", Some("{}"));
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"paused\":false"), "{body}");

        // Reload: success, no restart required (seeded port matches).
        let (status, body) = raw("POST", "/api/gateway/reload", Some("{}"));
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"success\":true"), "{body}");
        assert!(body.contains("\"restart_required\":false"), "{body}");
        let (status, body) = raw("GET", "/api/gateway/reload", None);
        assert_eq!(status, 405, "{body}");

        // M3 stubs: 501 JSON clearly marked.
        for (method, path) in [
            ("POST", "/api/providers/test"),
            ("POST", "/api/providers/fetch-models"),
            ("POST", "/api/models/test"),
            ("POST", "/api/providers/models/status"),
            ("POST", "/api/providers/unfreeze"),
            ("POST", "/api/gateway/protocol-check"),
            ("GET", "/api/check-health"),
        ] {
            let (status, body) = raw(method, path, Some("{}"));
            assert_eq!(status, 501, "{path}: {body}");
            assert!(body.contains("not implemented in M2"), "{path}: {body}");
            assert!(body.contains("M3"), "{path}: {body}");
            assert!(body.contains("not_implemented"), "{path}: {body}");
        }
    });
}

#[test]
fn gateway_stop_shuts_down_process() {
    let _serial = serial();
    let area = TempArea::new("gwstop");
    seed_go_fixture(&area);
    let (mut child, _log) = spawn_lapwingd(&area, PORT, None);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (status, _) = wait_health(PORT, Duration::from_secs(15)).expect("healthy");
        assert_eq!(status, 200);
        let (status, body) = raw("POST", "/api/gateway/stop", Some("{}"));
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("Shutting down gateway"), "{body}");
        let exited = wait_exit(&mut child, Duration::from_secs(5));
        assert!(exited.is_some(), "process should exit after /api/gateway/stop");
    }));
    let _ = run_ctl(&area, "shutdown");
    if wait_exit(&mut child, Duration::from_secs(5)).is_none() {
        kill_quietly(&mut child);
    }
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
