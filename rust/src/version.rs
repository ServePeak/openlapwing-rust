//! SemVer handling ported from `internal/server/version.go` +
//! `internal/gateway/reclaim.go` (`IsNewerVersion`, fail-closed).

use std::cmp::Ordering;

/// Compiled-in version: the repo-root `VERSION` file (same source the Go
/// release stamp uses, e.g. `0.1.18`).
pub const VERSION_RAW: &str = include_str!("../../VERSION");

/// Trimmed compiled version (see [`VERSION_RAW`]).
pub fn compiled_version() -> &'static str {
    VERSION_RAW.trim()
}

/// Effective version for this process. `LAPWINGD_VERSION` overrides the
/// compiled version; it exists so tests can spawn a fake older instance
/// from the same binary (see reclaim integration test). Production runs
/// never set it.
pub fn runtime_version() -> String {
    match std::env::var("LAPWINGD_VERSION") {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => compiled_version().to_string(),
    }
}

/// Parse a SemVer 2.0.0 string with optional leading `v`/`V`, mirroring Go
/// `ParseSemVer` (build metadata after `+` is ignored for precedence, which
/// is also how the `semver` crate compares).
pub fn parse_semver(raw: &str) -> Result<semver::Version, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty version string".to_string());
    }
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    semver::Version::parse(stripped).map_err(|e| format!("invalid semver {raw:?}: {e}"))
}

/// Compare two parsed SemVer values (-1/0/1 semantics via `Ordering`).
pub fn compare_semver(a: &semver::Version, b: &semver::Version) -> Ordering {
    a.cmp(b)
}

/// Returns true iff `current` is strictly greater than `running`.
/// Invalid/empty versions fail closed (false), exactly like Go.
pub fn is_newer_version(current: &str, running: &str) -> bool {
    let (Ok(cur), Ok(run)) = (parse_semver(current), parse_semver(running)) else {
        return false;
    };
    cur > run
}

/// `version_channel` mirrors Go `VersionChannel`:
/// stable (no prerelease), prerelease, or dev (unparseable, or a
/// `dev`/`nightly` prerelease identifier).
pub fn version_channel(v: &str) -> &'static str {
    let Ok(sv) = parse_semver(v) else {
        return "dev";
    };
    if sv.pre.is_empty() {
        return "stable";
    }
    for part in sv.pre.as_str().split('.') {
        if part.eq_ignore_ascii_case("dev") || part.eq_ignore_ascii_case("nightly") {
            return "dev";
        }
    }
    "prerelease"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parse_and_compare() {
        assert_eq!(compare_semver(&parse_semver("0.1.0").unwrap(), &parse_semver("v0.1.0").unwrap()), Ordering::Equal);
        assert!(is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
        assert!(!is_newer_version("0.0.1", "0.1.0"));
        assert!(is_newer_version("0.1.0", "0.1.0-rc.1"));
        // Fail closed on garbage, like Go IsNewerVersion.
        assert!(!is_newer_version("not-a-version", "0.1.0"));
        assert!(!is_newer_version("0.2.0", ""));
        assert!(parse_semver("").is_err());
        assert!(parse_semver("45cd333").is_err());
    }

    #[test]
    fn version_channel_matches_go() {
        assert_eq!(version_channel("0.2.0"), "stable");
        assert_eq!(version_channel("0.2.0-rc.1"), "prerelease");
        assert_eq!(version_channel("0.2.0-dev"), "dev");
        assert_eq!(version_channel("45cd333"), "dev");
    }
}
