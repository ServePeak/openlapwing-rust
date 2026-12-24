//! M2 gate (stage A): per-boot admin token file + DNS-rebinding Host
//! guard + Origin/Sec-Fetch write guard over real HTTP against a spawned
//! lapwingd in an isolated temp dir on PORT=18499.

mod common;

use std::time::Duration;

use common::{http_raw, kill_quietly, run_ctl, spawn_lapwingd, wait_exit, wait_health, TempArea};

const PORT: u16 = 18499;

fn get_host(host: &str) -> (u32, String) {
    let (status, body, _) = http_raw(PORT, "GET", "/api/health", &[("Host", host)], None)
        .unwrap_or_else(|| panic!("no response for Host {host}"));
    (status, body)
}

#[test]
fn admin_token_and_dns_rebinding_guards() {
    let area = TempArea::new("guards");
    let (mut child, log) = spawn_lapwingd(&area, PORT, None);
    let cleanup = |child: &mut std::process::Child, area: &TempArea| {
        let _ = run_ctl(area, "shutdown");
        if wait_exit(child, Duration::from_secs(5)).is_none() {
            kill_quietly(child);
        }
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (status, body) = wait_health(PORT, Duration::from_secs(10))
            .unwrap_or_else(|| panic!("daemon never healthy; log: {}", std::fs::read_to_string(&log).unwrap_or_default()));
        assert_eq!(status, 200);
        assert!(body.contains("\"status\":\"ok\""), "health: {body}");

        // admin.token: exists, 0600, 64 hex chars (256 bits), no newline issues.
        let token_path = area.data.join("admin.token");
        let token = std::fs::read_to_string(&token_path)
            .unwrap_or_else(|e| panic!("admin.token missing: {e}"));
        let token = token.trim();
        assert_eq!(token.len(), 64, "token: {token}");
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()), "token hex: {token}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "admin.token mode");
        }

        // Valid exact-match hosts -> 200 (loopback dashboard behavior).
        for ok in [
            format!("127.0.0.1:{PORT}"),
            format!("localhost:{PORT}"),
            format!("[::1]:{PORT}"),
        ] {
            let (status, body) = get_host(&ok);
            assert_eq!(status, 200, "host {ok}: {body}");
        }

        // DNS-rebinding / lookalike hosts -> 403 with Go's exact message.
        for evil in [
            format!("localhost.evil.example:{PORT}"),
            format!("0.0.0.0:{PORT}"),
            format!("evil.localhost:{PORT}"),
            format!("127.0.0.1@evil:{PORT}"),
            format!("127.0.0.1:{PORT}@evil.example"),
            "example.com:18499".to_string(),
            format!("127.0.0.1:9999"),
        ] {
            let (status, body) = get_host(&evil);
            assert_eq!(status, 403, "host {evil} must be rejected: {body}");
            assert!(
                body.contains("forbidden host header (DNS rebinding protection)"),
                "host {evil} body: {body}"
            );
        }

        // Wrong token -> 403 even from loopback with a valid host.
        let (status, body, _) = http_raw(
            PORT,
            "GET",
            "/api/health",
            &[("Host", &format!("127.0.0.1:{PORT}")), ("X-Lapwing-Token", "deadbeef")],
            None,
        )
        .expect("response");
        assert_eq!(status, 403, "wrong token body: {body}");
        assert!(body.contains("invalid admin token"), "wrong token body: {body}");

        // Valid token is an alternative credential (either/or per task):
        // loopback Host checks are bypassed for token holders.
        let (status, body, _) = http_raw(
            PORT,
            "GET",
            "/api/health",
            &[("Host", "whatever.internal:1234"), ("X-Lapwing-Token", token)],
            None,
        )
        .expect("response");
        assert_eq!(status, 200, "valid token body: {body}");

        // Write guard still applies with a valid token: evil Origin -> 403,
        // cross-site Sec-Fetch-Site -> 403.
        let (status, body, _) = http_raw(
            PORT,
            "POST",
            "/api/health",
            &[
                ("Host", &format!("127.0.0.1:{PORT}")),
                ("X-Lapwing-Token", token),
                ("Origin", "https://evil.example.com"),
                ("Content-Type", "application/json"),
            ],
            Some("{}"),
        )
        .expect("response");
        assert_eq!(status, 403, "evil origin write body: {body}");

        let (status, body, _) = http_raw(
            PORT,
            "POST",
            "/api/health",
            &[
                ("Host", &format!("127.0.0.1:{PORT}")),
                ("Sec-Fetch-Site", "cross-site"),
                ("Content-Type", "application/json"),
            ],
            Some("{}"),
        )
        .expect("response");
        assert_eq!(status, 403, "cross-site write body: {body}");
        assert!(body.contains("forbidden cross-origin admin request"), "{body}");
    }));
    cleanup(&mut child, &area);
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
