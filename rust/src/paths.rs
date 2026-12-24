//! Data-dir resolution mirroring `internal/config.GetDefaultDataDir`:
//! `GATEWAY_HOME` / `GATEWAY_DATA_DIR` > `GATEWAY_ENV=development` (`.`) >
//! `$HOME/.lapwing`. Tests always set `GATEWAY_DATA_DIR` under a temp dir;
//! the `$HOME/.lapwing` default is only reached when the env vars are absent.

use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

pub const DEFAULT_PORT: u16 = 8399;
pub const DEFAULT_DIR_NAME: &str = ".lapwing";
pub const DB_FILE_NAME: &str = "gateway.db";
pub const CONFIG_FILE_NAME: &str = "config.toml";
pub const LOCK_FILE_NAME: &str = "lapwing.lock";
pub const CONTROL_SOCKET_NAME: &str = "control.sock";
pub const ADMIN_TOKEN_NAME: &str = "admin.token";

/// Pure resolution (no filesystem side effects).
pub fn default_data_dir() -> PathBuf {
    for key in ["GATEWAY_HOME", "GATEWAY_DATA_DIR"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return PathBuf::from(v);
            }
        }
    }
    if std::env::var("GATEWAY_ENV").map(|v| v == "development").unwrap_or(false) {
        return PathBuf::from(".");
    }
    let home = std::env::var("HOME").unwrap_or_default();
    if home.is_empty() {
        // Fall back to the passwd entry via $USERPROFILE-style envs used by Go.
        let userprofile = std::env::var("USERPROFILE").unwrap_or_default();
        return PathBuf::from(userprofile).join(DEFAULT_DIR_NAME);
    }
    PathBuf::from(home).join(DEFAULT_DIR_NAME)
}

/// Resolve the data dir honoring an explicit `--config`/`-c` parent when no
/// env override is present (compatibility with the Go `-c` flag). Kept
/// minimal for M1: env always wins, matching Go's `ResolveConfigPath` spirit
/// for the daemon case.
pub fn resolve_data_dir(config_arg: Option<&Path>) -> PathBuf {
    for key in ["GATEWAY_HOME", "GATEWAY_DATA_DIR"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return PathBuf::from(v);
            }
        }
    }
    if let Some(cfg) = config_arg {
        if let Some(parent) = cfg.parent() {
            if !parent.as_os_str().is_empty() {
                return parent.to_path_buf();
            }
        }
    }
    default_data_dir()
}

pub fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join(DB_FILE_NAME)
}

pub fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CONFIG_FILE_NAME)
}

pub fn lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LOCK_FILE_NAME)
}

pub fn control_socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CONTROL_SOCKET_NAME)
}

pub fn admin_token_path(data_dir: &Path) -> PathBuf {
    data_dir.join(ADMIN_TOKEN_NAME)
}

/// Create the data dir (0700) if needed and tighten an existing dir to 0700.
pub fn ensure_data_dir(data_dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    chmod(data_dir, 0o700)
}

/// chmod helper (no-op semantics on non-unix; lapwingd targets macOS).
pub fn chmod(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

pub fn chmod_0600(path: &Path) -> io::Result<()> {
    chmod(path, 0o600)
}

/// Port from `$PORT` (Go `getEnv("PORT", DefaultPort)`), default 8399.
pub fn env_port() -> u16 {
    match std::env::var("PORT") {
        Ok(v) => v.trim().parse::<u16>().ok().filter(|p| *p > 0).unwrap_or(DEFAULT_PORT),
        Err(_) => DEFAULT_PORT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_port_defaults() {
        // NOTE: env mutation in tests is process-global; this test only
        // asserts the no-env fallback by removing PORT temporarily. Other
        // tests in this binary do not read PORT.
        let prev = std::env::var("PORT").ok();
        std::env::remove_var("PORT");
        assert_eq!(env_port(), DEFAULT_PORT);
        if let Some(p) = prev {
            std::env::set_var("PORT", p);
        }
    }
}
