package server

import (
	"testing"
)

func TestParseAndCompareSemVer(t *testing.T) {
	cases := []struct {
		a, b string
		want int
	}{
		{"0.1.0", "0.1.0", 0},
		{"v0.1.0", "0.1.0", 0},
		{"0.1.0-dev", "0.1.0", -1},
		{"0.1.0-alpha.1", "0.1.0-alpha.2", -1},
		{"0.1.0-alpha.2", "0.1.0-beta.1", -1},
		{"0.1.0-rc.1", "0.1.0", -1},
		{"0.1.0", "0.1.1", -1},
		{"0.1.9", "0.2.0", -1},
		{"0.9.9", "1.0.0", -1},
		{"1.0.0+build.1", "1.0.0+build.2", 0},
		{"0.2.0", "0.1.0-dev", 1},
	}

	for _, tc := range cases {
		a, err := ParseSemVer(tc.a)
		if err != nil {
			t.Fatalf("ParseSemVer(%q) failed: %v", tc.a, err)
		}
		b, err := ParseSemVer(tc.b)
		if err != nil {
			t.Fatalf("ParseSemVer(%q) failed: %v", tc.b, err)
		}
		if got := CompareSemVer(a, b); got != tc.want {
			t.Errorf("CompareSemVer(%q, %q) = %d, want %d", tc.a, tc.b, got, tc.want)
		}
	}

	if _, err := ParseSemVer("45cd333"); err == nil {
		t.Error("expected raw commit hash to fail SemVer parsing")
	}
	if _, err := ParseSemVer("1.2"); err == nil {
		t.Error("expected incomplete semver to fail parsing")
	}
}

func TestVersionChannel(t *testing.T) {
	if got := VersionChannel("0.2.0"); got != "stable" {
		t.Errorf("VersionChannel(0.2.0) = %q, want stable", got)
	}
	if got := VersionChannel("0.2.0-rc.1"); got != "prerelease" {
		t.Errorf("VersionChannel(0.2.0-rc.1) = %q, want prerelease", got)
	}
	if got := VersionChannel("0.2.0-dev"); got != "dev" {
		t.Errorf("VersionChannel(0.2.0-dev) = %q, want dev", got)
	}
	if got := VersionChannel("45cd333"); got != "dev" {
		t.Errorf("VersionChannel(45cd333) = %q, want dev", got)
	}
}
