//! M2 gate (stage C): /api/config masked render + preservation + route
//! validation rejections (config unchanged), /api/routes CRUD, and
//! paginated /api/models — against the Go-seeded fixture on PORT=18499.
//! Tests in this binary serialize on a mutex (shared port).

mod common;

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use common::{http_raw, kill_quietly, run_ctl, seed_go_fixture, spawn_lapwingd, wait_exit, wait_health, TempArea};

const PORT: u16 = 18499;

fn serial() -> MutexGuard<'static, ()> {
    static M: Mutex<()> = Mutex::new(());
    M.lock().unwrap_or_else(|e| e.into_inner())
}

fn raw(method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> (u32, String) {
    let (status, body, _) = http_raw(PORT, method, path, headers, body)
        .unwrap_or_else(|| panic!("no response for {method} {path}"));
    (status, body)
}

fn get_json(path: &str) -> (u32, serde_json::Value) {
    let (status, body) = raw("GET", path, &[], None);
    let v: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("{path} not JSON ({e}): {}", &body[..body.len().min(300)]));
    (status, v)
}

fn post_config(cfg: &serde_json::Value) -> (u32, serde_json::Value) {
    let body = serde_json::json!({ "config": cfg }).to_string();
    let (status, text) = raw(
        "POST",
        "/api/config",
        &[("Content-Type", "application/json")],
        Some(&body),
    );
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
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
fn config_masking_validation_and_preservation() {
    let _serial = serial();
    run_seeded("cfgmask", |area| {
        // GET /api/config: masked keys exactly like Go, no plaintext.
        let (status, body) = raw("GET", "/api/config", &[], None);
        assert_eq!(status, 200);
        assert!(!body.contains("sk-test-openai-001"), "plaintext secret leaked: {}", &body[..300.min(body.len())]);
        assert!(body.contains("sk-t••••-001"), "masked key shape: {}", &body[..600.min(body.len())]);
        let (_, cfg_resp) = get_json("/api/config");
        let config = cfg_resp["config"].clone();
        assert_eq!(config["providers"].as_array().unwrap().len(), 17);
        assert_eq!(config["routes"].as_array().unwrap().len(), 25);
        assert_eq!(config["active_providers"].as_array().unwrap().len(), 17);
        // config.toml on disk holds no secrets.
        let toml_text = std::fs::read_to_string(area.config_path()).expect("config.toml");
        assert!(!toml_text.contains("sk-test"), "config.toml secret leak:\n{toml_text}");

        // Evil Host on /api/config -> 403 (guard runs before handler).
        let (status, body) = raw(
            "GET",
            "/api/config",
            &[("Host", "localhost.evil.example:18499")],
            None,
        );
        assert_eq!(status, 403, "{body}");
        assert!(body.contains("forbidden host header"), "{body}");

        let routes_now = |area: &TempArea| -> serde_json::Value {
            let _ = area;
            let (_, v) = get_json("/api/config");
            v["config"]["routes"].clone()
        };
        let before_routes = routes_now(area);
        assert_eq!(before_routes.as_array().unwrap().len(), 25);

        let with_routes = |routes: serde_json::Value| -> serde_json::Value {
            let mut cfg = config.clone();
            cfg["routes"] = routes;
            cfg
        };

        // Self-cycle -> 400 naming the cycle; config unchanged after.
        let (status, v) = post_config(&with_routes(serde_json::json!([
            {"id":"oracle-cycle-self","strategy":"priority","targets":[{"route":"oracle-cycle-self"}]}
        ])));
        assert_eq!(status, 400, "{v}");
        assert!(v["error"].as_str().unwrap().contains("references itself"), "{v}");
        assert!(v["error"].as_str().unwrap().contains("oracle-cycle-self"), "{v}");
        assert_eq!(routes_now(area), before_routes, "config changed after self-cycle rejection");

        // Indirect cycle -> 400 with the cycle named; unchanged.
        let (status, v) = post_config(&with_routes(serde_json::json!([
            {"id":"oracle-cycle-a","strategy":"priority","targets":[{"route":"oracle-cycle-b"}]},
            {"id":"oracle-cycle-b","strategy":"priority","targets":[{"route":"oracle-cycle-a"}]}
        ])));
        assert_eq!(status, 400, "{v}");
        let err = v["error"].as_str().unwrap().to_string();
        assert!(err.contains("cycle detected"), "{err}");
        assert!(err.contains("oracle-cycle-a") && err.contains("oracle-cycle-b"), "{err}");
        assert_eq!(routes_now(area), before_routes, "config changed after indirect-cycle rejection");

        // Unknown route ref -> 400; auto ref -> 400; duplicate id -> 400.
        let (status, v) = post_config(&with_routes(serde_json::json!([
            {"id":"oracle-bad-ref","strategy":"priority","targets":[{"route":"no-such-route"}]}
        ])));
        assert_eq!(status, 400, "{v}");
        assert!(v["error"].as_str().unwrap().contains("unknown route \"no-such-route\""), "{v}");

        let (status, v) = post_config(&with_routes(serde_json::json!([
            {"id":"r-auto-ref","strategy":"priority","targets":[{"route":"auto"}]}
        ])));
        assert_eq!(status, 400, "{v}");
        assert!(v["error"].as_str().unwrap().contains("cannot reference \"auto\""), "{v}");

        let (status, v) = post_config(&with_routes(serde_json::json!([
            {"id":"dup","strategy":"priority","targets":[{"provider":"oracle-openai","model":"oracle-chat-model"}]},
            {"id":"dup","strategy":"priority","targets":[{"provider":"oracle-openai","model":"oracle-chat-model"}]}
        ])));
        assert_eq!(status, 400, "{v}");
        assert!(v["error"].as_str().unwrap().contains("duplicate route id \"dup\""), "{v}");
        assert_eq!(routes_now(area), before_routes, "config changed after route rejections");

        // Forbidden custom header -> 400 (Go message shape).
        let mut cfg_bad = config.clone();
        cfg_bad["providers"][0]["custom_headers"] = serde_json::json!({"Host": "evil.example"});
        let (status, v) = post_config(&cfg_bad);
        assert_eq!(status, 400, "{v}");
        assert!(
            v["error"].as_str().unwrap().contains("custom header \"Host\" is not allowed"),
            "{v}"
        );
        assert_eq!(routes_now(area), before_routes);

        // Valid POST round-trips masked secrets (preserved, not overwritten
        // with masks): posting the GET-rendered config verbatim succeeds
        // and secrets stay masked-but-intact on the next GET.
        let (status, v) = post_config(&config);
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["success"], true, "{v}");
        let (status, cfg2) = get_json("/api/config");
        assert_eq!(status, 200);
        assert_eq!(cfg2["config"]["providers"].as_array().unwrap().len(), 17);
        assert_eq!(cfg2["config"]["routes"].as_array().unwrap().len(), 25);
        let (status, body2) = raw("GET", "/api/config", &[], None);
        assert_eq!(status, 200);
        assert!(!body2.contains("sk-test-openai-001"), "plaintext after POST round-trip");
        assert!(body2.contains("sk-t••••-001"), "mask preserved after POST");
        let toml_text2 = std::fs::read_to_string(area.config_path()).expect("config.toml");
        assert!(!toml_text2.contains("sk-test"), "config.toml leak after POST:\n{toml_text2}");
    });
}

#[test]
fn routes_crud_and_models_pagination() {
    let _serial = serial();
    run_seeded("routespage", |_area| {
        // --- /api/routes CRUD ---
        let (status, v) = get_json("/api/routes");
        assert_eq!(status, 200);
        assert_eq!(v["routes"].as_array().unwrap().len(), 26, "25 custom + auto");
        assert!(v["routes"].as_array().unwrap().iter().any(|r| r["id"] == "oracle-nest-top"));
        assert!(v["media_pools"]["image"].is_object());

        let create_body = r#"{"id":"test-route-x","strategy":"priority","targets":[{"provider":"oracle-openai","model":"oracle-chat-model"}]}"#;
        let (status, text) = raw(
            "POST",
            "/api/routes",
            &[("Content-Type", "application/json")],
            Some(create_body),
        );
        assert_eq!(status, 201, "{text}");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["routes"].as_array().unwrap().len(), 27);

        // Duplicate create -> 409 (Go routes_api).
        let (status, text) = raw(
            "POST",
            "/api/routes",
            &[("Content-Type", "application/json")],
            Some(create_body),
        );
        assert_eq!(status, 409, "{text}");
        assert!(text.contains("already exists"), "{text}");

        // Delete it -> 200, back to 26. Delete again -> 404. Auto -> 400.
        let (status, text) = raw("DELETE", "/api/routes?id=test-route-x", &[], None);
        assert_eq!(status, 200, "{text}");
        let (status, _) = raw("DELETE", "/api/routes?id=test-route-x", &[], None);
        assert_eq!(status, 404);
        let (status, text) = raw("DELETE", "/api/routes?id=auto", &[], None);
        assert_eq!(status, 400, "{text}");
        assert!(text.contains("cannot be deleted"), "{text}");
        let (status, v) = get_json("/api/routes");
        assert_eq!(status, 200);
        assert_eq!(v["routes"].as_array().unwrap().len(), 26);

        // --- /api/models: bare call matches Go full dual list; offset/limit enable pagination ---
        let (status, v) = get_json("/api/models");
        assert_eq!(status, 200);
        assert_eq!(v["data"].as_array().unwrap().len(), 3678, "bare /api/models matches Go full list");
        assert_eq!(v["models"].as_array().unwrap().len(), 3678, "bare /api/models includes Gemini models array");
        assert_eq!(v["has_more"], false);

        let (status, v) = get_json("/api/models?offset=0");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 3678);
        assert_eq!(v["data"].as_array().unwrap().len(), 100, "default limit 100 when paginated");
        assert_eq!(v["offset"], 0);
        assert_eq!(v["limit"], 100);
        assert_eq!(v["has_more"], true);

        let (status, v) = get_json("/api/models?offset=3670&limit=100");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 3678);
        assert_eq!(v["data"].as_array().unwrap().len(), 8);
        assert_eq!(v["has_more"], false);

        let (status, v) = get_json("/api/models?limit=9999");
        assert_eq!(status, 200);
        assert_eq!(v["limit"], 1000, "limit clamped to 1000");
        assert_eq!(v["data"].as_array().unwrap().len(), 1000);

        let (status, v) = get_json("/api/models?q=oracle-chat-model");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 1);
        assert_eq!(v["data"][0]["id"], "oracle-chat-model");
        assert_eq!(v["data"][0]["context_length"], 128000);

        let (status, v) = get_json("/api/models?provider=oracle-openai&q=oracle-chat-model");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 1, "{v}");

        let (status, v) = get_json("/api/models?provider=oracle-openai&limit=1000");
        assert_eq!(status, 200);
        // oracle-openai models: 1 special + 365 bulk (i%10==0 of 3644)
        // + routes listing it (nest-leaf/mid/top, chat-route, auto) = 371.
        assert_eq!(v["total"], 371, "provider filter total");
        assert!(v["data"].as_array().unwrap().iter().all(|e| {
            let provs = e["providers"].as_array().unwrap();
            let all = e["all_providers"].as_array();
            provs.iter().any(|p| p == "oracle-openai")
                || all.map(|a| a.iter().any(|p| p == "oracle-openai")).unwrap_or(false)
        }));

        let (status, v) = get_json("/api/models?free=true");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 0, "seeded fixture has no known-free models: {v}");

        let (status, v) = get_json("/api/models?free=false&limit=1");
        assert_eq!(status, 200);
        assert_eq!(v["total"], 3678);

        // Legacy dual format: full list in both shapes.
        let (status, v) = get_json("/api/models?format=dual");
        assert_eq!(status, 200);
        assert_eq!(v["data"].as_array().unwrap().len(), 3678);
        assert_eq!(v["models"].as_array().unwrap().len(), 3678);
        assert_eq!(v["has_more"], false);

        // Dashboard single-model endpoint.
        let (status, v) = get_json("/api/models/oracle-chat-model");
        assert_eq!(status, 200);
        assert_eq!(v["id"], "oracle-chat-model");
        assert_eq!(v["context_length"], 128000);
    });
}
