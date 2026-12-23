package server

import (
	"fmt"
	"strconv"
	"strings"
)

var (
	// ReleaseRepo is the GitHub "owner/repo" stamped at build time via -ldflags
	// in release CI (see scripts/version.sh).
	ReleaseRepo = "openlapwing/openlapwing"
)

// SemVer represents a parsed Semantic Versioning 2.0.0 version.
type SemVer struct {
	Major      int
	Minor      int
	Patch      int
	PreRelease []string
	Raw        string
}

// ParseSemVer parses a SemVer 2.0.0 string (with optional leading "v").
func ParseSemVer(raw string) (SemVer, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return SemVer{}, fmt.Errorf("empty version string")
	}
	s := strings.TrimPrefix(strings.TrimPrefix(trimmed, "v"), "V")
	if idx := strings.IndexByte(s, '+'); idx >= 0 {
		s = s[:idx]
	}

	var preParts []string
	if idx := strings.IndexByte(s, '-'); idx >= 0 {
		pre := strings.TrimSpace(s[idx+1:])
		if pre == "" {
			return SemVer{}, fmt.Errorf("empty prerelease identifier in %q", raw)
		}
		preParts = strings.Split(pre, ".")
		for _, part := range preParts {
			if part == "" {
				return SemVer{}, fmt.Errorf("invalid prerelease identifier in %q", raw)
			}
		}
		s = s[:idx]
	}

	core := strings.Split(s, ".")
	if len(core) != 3 {
		return SemVer{}, fmt.Errorf("invalid semver core %q", raw)
	}
	major, err := parseSemVerUint(core[0])
	if err != nil {
		return SemVer{}, fmt.Errorf("invalid major version in %q", raw)
	}
	minor, err := parseSemVerUint(core[1])
	if err != nil {
		return SemVer{}, fmt.Errorf("invalid minor version in %q", raw)
	}
	patch, err := parseSemVerUint(core[2])
	if err != nil {
		return SemVer{}, fmt.Errorf("invalid patch version in %q", raw)
	}
	return SemVer{
		Major:      major,
		Minor:      minor,
		Patch:      patch,
		PreRelease: preParts,
		Raw:        trimmed,
	}, nil
}

func parseSemVerUint(s string) (int, error) {
	if s == "" {
		return 0, fmt.Errorf("empty")
	}
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return 0, fmt.Errorf("non-digit")
		}
	}
	n, err := strconv.Atoi(s)
	if err != nil || n < 0 {
		return 0, fmt.Errorf("invalid int")
	}
	return n, nil
}

// CompareSemVer compares two SemVer values according to SemVer 2.0.0 precedence.
// Returns -1 if a < b, 0 if a == b, and 1 if a > b.
func CompareSemVer(a, b SemVer) int {
	if a.Major != b.Major {
		if a.Major < b.Major {
			return -1
		}
		return 1
	}
	if a.Minor != b.Minor {
		if a.Minor < b.Minor {
			return -1
		}
		return 1
	}
	if a.Patch != b.Patch {
		if a.Patch < b.Patch {
			return -1
		}
		return 1
	}

	aPre := len(a.PreRelease) > 0
	bPre := len(b.PreRelease) > 0
	if !aPre && !bPre {
		return 0
	}
	if aPre && !bPre {
		return -1
	}
	if !aPre && bPre {
		return 1
	}

	minLen := len(a.PreRelease)
	if len(b.PreRelease) < minLen {
		minLen = len(b.PreRelease)
	}
	for i := 0; i < minLen; i++ {
		if a.PreRelease[i] == b.PreRelease[i] {
			continue
		}
		aNum, aErr := parseSemVerUint(a.PreRelease[i])
		bNum, bErr := parseSemVerUint(b.PreRelease[i])
		switch {
		case aErr == nil && bErr == nil:
			if aNum < bNum {
				return -1
			}
			return 1
		case aErr == nil && bErr != nil:
			return -1
		case aErr != nil && bErr == nil:
			return 1
		default:
			if a.PreRelease[i] < b.PreRelease[i] {
				return -1
			}
			return 1
		}
	}
	if len(a.PreRelease) < len(b.PreRelease) {
		return -1
	}
	if len(a.PreRelease) > len(b.PreRelease) {
		return 1
	}
	return 0
}

// VersionChannel returns "stable", "prerelease", or "dev" for a version string.
func VersionChannel(v string) string {
	sv, err := ParseSemVer(v)
	if err != nil {
		return "dev"
	}
	if len(sv.PreRelease) == 0 {
		return "stable"
	}
	for _, part := range sv.PreRelease {
		if strings.EqualFold(part, "dev") || strings.EqualFold(part, "nightly") {
			return "dev"
		}
	}
	return "prerelease"
}
