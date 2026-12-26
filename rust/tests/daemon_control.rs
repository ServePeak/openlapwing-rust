//! M1 gate: spawned `lapwingd` subprocess round-trips on the control
//! socket, refuses second instances (port + flock), and reclaims an older
//! instance via control.sock shutdown. All daemons run with
//! GATEWAY_DATA_DIR/HOME/XDG_CONFIG_HOME under a fresh temp dir and
//! PORT=18499 (flock test uses a second port for the refused instance
//! only, since the port itself is free there by design).
//!
//! Tests in this binary serialize on a mutex because they share 18499.

mod common;

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use common::{http_get, kill_quietly, run_ctl, spawn_lapwingd, wait_exit, wait_health, TempArea};

const PORT: u16 = 18499;

fn serial() -> MutexGuard<'static, ()> {
    static M: Mutex<()> = Mutex::new(());
    M.lock().unwrap_or_else(|e| e.into_inner())
}

fn log_text(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn shutdown_via_ctl(area: &TempArea, child: &mut std::process::Child) {
    let (ok, out) = run_ctl(area, "shutdown");
    assert!(ok, "ctl shutdown failed: {out}");
    assert!(out.contains("\"ok\":true"), "ctl shutdown output: {out}");
    match wait_exit(child, Duration::from_secs(5)) {
        Some(status) => assert!(status.success(), "daemon exit status: {status}"),
        None => {
            kill_quietly(child);
            panic!("daemon did not exit after ctl shutdown");
        }
    }
}

#[test]
fn control_sock_ping_reload_shutdown_round_trip() {
    let _serial = serial();
    let area = TempArea::new("ctl");
    let (mut child, log) = spawn_lapwingd(&area, PORT, None);

    let health = wait_health(PORT, Duration::from_secs(10));
    let (status, body) = health.unwrap_or_else(|| panic!("no health; log: {}", log_text(&log)));
    assert_eq!(status, 200, "health body: {body}");
    assert!(body.contains("\"status\":\"ok\""), "health body: {body}");
    assert!(
        body.contains(&format!("\"version\":\"{}\"", lapwingd::version::compiled_version())),
        "health body: {body}"
    );

    // control.sock exists with mode 0600.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(area.control_socket())
            .unwrap_or_else(|e| panic!("control.sock missing: {e}; log: {}", log_text(&log)))
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "control.sock mode");
        let lock_mode = std::fs::metadata(area.data.join("lapwing.lock"))
            .expect("lock file exists")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600, "lapwing.lock mode");
    }

    let (ok, out) = run_ctl(&area, "ping");
    assert!(ok, "ctl ping failed: {out}; log: {}", log_text(&log));
    assert!(out.contains("\"ok\":true"), "ctl ping output: {out}");
    assert!(out.contains("\"status\":\"ok\""), "ctl ping output: {out}");

    let (ok, out) = run_ctl(&area, "reload");
    assert!(ok, "ctl reload failed: {out}");
    assert!(out.contains("\"status\":\"reloaded\""), "ctl reload output: {out}");
    assert!(out.contains("\"providers\":0"), "ctl reload output: {out}");

    let (ok, out) = run_ctl(&area, "health");
    assert!(ok && out.contains("\"ok\":true"), "ctl health output: {out}");

    shutdown_via_ctl(&area, &mut child);
}

#[test]
fn second_instance_same_version_refused() {
    let _serial = serial();
    let area = TempArea::new("second");
    let (mut first, log1) = spawn_lapwingd(&area, PORT, None);
    assert!(wait_health(PORT, Duration::from_secs(10)).is_some(), "first log: {}", log_text(&log1));

    let (mut second, log2) = spawn_lapwingd(&area, PORT, None);
    let status = wait_exit(&mut second, Duration::from_secs(8))
        .unwrap_or_else(|| panic!("second instance did not exit; log2: {}", log_text(&log2)));
    assert!(!status.success(), "second instance must exit nonzero; log2: {}", log_text(&log2));
    let text2 = log_text(&log2);
    assert!(
        text2.contains("already running") || text2.contains("already in use"),
        "second instance log should explain refusal: {text2}"
    );

    // First instance is unaffected.
    let (status, body) = wait_health(PORT, Duration::from_secs(3)).expect("first still healthy");
    assert_eq!(status, 200);
    assert!(body.contains("\"status\":\"ok\""));

    shutdown_via_ctl(&area, &mut first);
}

#[test]
fn flock_refuses_second_instance_on_other_port_same_data_dir() {
    let _serial = serial();
    let area = TempArea::new("flock");
    let (mut first, log1) = spawn_lapwingd(&area, PORT, None);
    assert!(wait_health(PORT, Duration::from_secs(10)).is_some(), "first log: {}", log_text(&log1));

    let (mut second, log2) = spawn_lapwingd(&area, 18599, None);
    let status = wait_exit(&mut second, Duration::from_secs(8))
        .unwrap_or_else(|| panic!("second (flock) instance did not exit; log2: {}", log_text(&log2)));
    assert!(!status.success(), "flock-refused instance must exit nonzero; log2: {}", log_text(&log2));
    let text2 = log_text(&log2);
    assert!(text2.contains("lapwing.lock is already held"), "flock refusal log: {text2}");

    shutdown_via_ctl(&area, &mut first);
}

#[test]
fn reclaim_older_instance_via_control_sock() {
    let _serial = serial();
    let area = TempArea::new("reclaim");
    let (mut older, log_old) = spawn_lapwingd(&area, PORT, Some("0.0.1"));
    let (status, body) = wait_health(PORT, Duration::from_secs(10))
        .unwrap_or_else(|| panic!("older never healthy; log: {}", log_text(&log_old)));
    assert_eq!(status, 200);
    assert!(body.contains("\"version\":\"0.0.1\""), "older health body: {body}");

    let (mut newer, log_new) = spawn_lapwingd(&area, PORT, None);
    // Poll until the *newer* binary answers health (older answers first).
    let deadline = Instant::now() + Duration::from_secs(10);
    let want = format!("\"version\":\"{}\"", lapwingd::version::compiled_version());
    let mut seen_body = String::new();
    while Instant::now() < deadline {
        if let Some((200, body)) = http_get(PORT, "/api/health") {
            seen_body = body.clone();
            if body.contains(&want) {
                break;
            }
        }
        if let Some(status) = wait_exit(&mut newer, Duration::from_millis(10)) {
            panic!("newer instance exited early status={status}; log_new: {}\nlog_old: {}", log_text(&log_new), log_text(&log_old));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(seen_body.contains(&want), "newer never took over; last body: {seen_body}\nlog_new: {}\nlog_old: {}", log_text(&log_new), log_text(&log_old));

    // The older process must have exited via control.sock shutdown.
    let old_status = wait_exit(&mut older, Duration::from_secs(5))
        .unwrap_or_else(|| panic!("older instance still running after reclaim; log_old: {}", log_text(&log_old)));
    assert!(old_status.success(), "older exit status: {old_status}");

    shutdown_via_ctl(&area, &mut newer);
}

#[test]
fn ctl_without_daemon_fails_cleanly() {
    let _serial = serial();
    let area = TempArea::new("ctl-none");
    let (ok, out) = run_ctl(&area, "ping");
    assert!(!ok, "ctl ping with no daemon must fail, got: {out}");
    assert!(
        out.contains("control socket") || out.contains("control pipe"),
        "ctl error should name the control endpoint: {out}"
    );
}
