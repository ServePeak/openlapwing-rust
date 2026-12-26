//! M2 gate (stage B): golden catalog parity against the Go-seeded
//! fixture (17 providers / 3652 models / 25 routes) — streaming
//! /v1/models (OpenAI only), /v1beta/models (Gemini only), singles.

mod common;

use std::time::Duration;

use common::{http_raw, kill_quietly, run_ctl, seed_go_fixture, spawn_lapwingd, wait_exit, wait_health, TempArea};

const PORT: u16 = 18499;

fn get(path: &str) -> (u32, String) {
    let (status, body, _) = http_raw(PORT, "GET", path, &[], None)
        .unwrap_or_else(|| panic!("no response for {path}"));
    (status, body)
}

fn get_json(path: &str) -> (u32, serde_json::Value) {
    let (status, body) = get(path);
    let v: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("{path} not JSON ({e}): {}", &body[..body.len().min(300)]));
    (status, v)
}

fn find<'a>(v: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    v["data"]
        .as_array()
        .expect("data array")
        .iter()
        .find(|e| e["id"] == id)
        .unwrap_or_else(|| panic!("entry {id} missing"))
}

#[test]
fn golden_catalog_parity_openai_and_gemini() {
    let area = TempArea::new("catalog");
    seed_go_fixture(&area);
    let (mut child, log) = spawn_lapwingd(&area, PORT, None);
    let cleanup = |child: &mut std::process::Child, area: &TempArea| {
        let _ = run_ctl(area, "shutdown");
        if wait_exit(child, Duration::from_secs(5)).is_none() {
            kill_quietly(child);
        }
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (status, body) = wait_health(PORT, Duration::from_secs(15))
            .unwrap_or_else(|| panic!("not healthy; log: {}", std::fs::read_to_string(&log).unwrap_or_default()));
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"providers\":17"), "health counts: {body}");
        assert!(body.contains("\"models\":3652"), "health counts: {body}");
        assert!(body.contains("\"app_mode\":\"cli\""), "health app_mode: {body}");

        // /v1/models: Go dual shape (data + models), routes first, 3652 + 26 entries.
        let (status, v) = get_json("/v1/models");
        assert_eq!(status, 200);
        assert_eq!(v["object"], "list");
        assert_eq!(v["models"].as_array().expect("models").len(), 3678, "matches Go dual /v1/models shape");
        let data = v["data"].as_array().expect("data");
        assert_eq!(data.len(), 3678, "3652 models + 26 route entries");
        assert_eq!(data[0]["id"], "auto", "routes merged at top, auto first");
        assert_eq!(data.iter().filter(|e| e["is_route"] == true).count(), 26);

        let chat = find(&v, "oracle-chat-model");
        assert_eq!(chat["context_length"], 128000);
        assert_eq!(chat["context_window"], 128000);
        assert_eq!(chat["max_input_tokens"], 128000);
        assert_eq!(chat["input_price_per_1m"], 1.5);
        assert_eq!(chat["output_price_per_1m"], 3.0);
        let prompt = chat["pricing"]["prompt"].as_f64().expect("pricing.prompt");
        assert!((prompt - 0.0000015).abs() < 1e-12, "prompt per-token: {prompt}");
        assert_eq!(chat["owned_by"], "oracle-openai");
        assert!(chat["providers"].as_array().unwrap().iter().any(|p| p == "oracle-openai"));
        assert_eq!(chat["available"], true);
        assert_eq!(chat["modality"], "chat");
        assert_eq!(chat["object"], "model");

        let gem = find(&v, "gemini-oracle-flash");
        assert_eq!(gem["context_length"], 1048576);

        // Route aggregation: min known context across resolved leaves.
        let nest = find(&v, "oracle-nest-top");
        assert_eq!(nest["is_route"], true);
        assert_eq!(nest["context_length"], 128000, "nested route min context: {nest}");
        assert!(nest["providers"].as_array().unwrap().iter().any(|p| p == "oracle-openai"), "{nest}");

        let chat_route = find(&v, "oracle-chat-route");
        assert_eq!(chat_route["context_length"], 128000);
        assert_eq!(chat_route["input_price_per_1m"], 1.5);

        // /v1beta/models: Go dual shape (data + models), same count.
        let (status, v) = get_json("/v1beta/models");
        assert_eq!(status, 200);
        assert_eq!(v["data"].as_array().expect("data").len(), 3678, "matches Go dual /v1beta/models shape");
        let models = v["models"].as_array().expect("models");
        assert_eq!(models.len(), 3678);
        let gflash = models
            .iter()
            .find(|m| m["name"] == "models/gemini-oracle-flash")
            .expect("gemini flash entry");
        assert_eq!(gflash["baseModelId"], "gemini-oracle-flash");
        assert_eq!(gflash["inputTokenLimit"], 1048576);
        assert!(gflash.get("outputTokenLimit").is_none(), "Go builder sets no outputTokenLimit");
        assert!(gflash["supportedGenerationMethods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "generateContent"));

        // Singles.
        let (status, v) = get_json("/v1/models/oracle-chat-model");
        assert_eq!(status, 200);
        assert_eq!(v["id"], "oracle-chat-model");
        assert_eq!(v["context_length"], 128000);

        let (status, v) = get_json("/v1/models/definitely-not-a-model");
        assert_eq!(status, 200, "Go placeholder semantics");
        assert_eq!(v["owned_by"], "unknown");
        assert_eq!(v["providers"].as_array().unwrap().len(), 0);

        let (status, v) = get_json("/v1beta/models/gemini-oracle-flash");
        assert_eq!(status, 200);
        assert_eq!(v["name"], "models/gemini-oracle-flash");
        assert_eq!(v["context_length"], 1048576);
        assert!(v.get("inputTokenLimit").is_none(), "Go single-model merged shape omits inputTokenLimit");

        let (status, v) = get_json("/v1beta/models/definitely-not-a-model");
        assert_eq!(status, 200, "Go placeholder semantics for unknown single model");
        assert_eq!(v["owned_by"], "unknown");
        assert_eq!(v["providers"].as_array().unwrap().len(), 0);

        // Gemini inference action under the catalog wildcard now routes through
        // inference (M4). No upstream stub is running on port 18500 here, so the
        // request fails at dial time; the seeded Gemini key must stay redacted in
        // both the HTTP response and the persisted metrics row.
        let (status, body, _) = http_raw(
            PORT,
            "POST",
            "/v1beta/models/gemini-oracle-flash:generateContent",
            &[("Content-Type", "application/json")],
            Some("{}"),
        )
        .expect("response");
        assert_eq!(status, 502, "gemini action dial failure: {body}");
        assert!(!body.contains("sk-test-gemini"), "key leaked in response: {body}");
        assert!(!body.contains("UNIMPLEMENTED"), "{body}");

        let conn = rusqlite::Connection::open(area.db_path()).expect("open metrics db");
        let mut metrics_row: Option<(String, String)> = None;
        for _ in 0..60 {
            let row = conn
                .query_row(
                    "SELECT COALESCE(error_msg,''), COALESCE(attempts_json,'') FROM requests ORDER BY id DESC LIMIT 1",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .ok();
            if let Some((err, opts)) = row {
                if err.contains("upstream request failed") {
                    metrics_row = Some((err, opts));
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let (err_msg, attempts_json) = metrics_row.expect("failed-dial metrics row not recorded");
        assert!(!err_msg.contains("sk-test-gemini"), "key leaked in metric error_msg: {err_msg}");
        assert!(!attempts_json.contains("sk-test-gemini"), "key leaked in attempts_json: {attempts_json}");
    }));
    cleanup(&mut child, &area);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
