// dbcheck reads an isolated gateway.db with the Go sqlite driver and
// verifies provider/request counts and (optionally) that a Rust-written
// marker row is visible to Go. Used by the M1 Rust WAL parity test after
// the Rust pool writes a probe row into a Go-created database.
//
// Refuses any path under a real ~/.lapwing. Fake data only.
package main

import (
	"database/sql"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	_ "modernc.org/sqlite"
)

func failf(format string, args ...interface{}) {
	fmt.Printf("DBCHECK FAIL: "+format+"\n", args...)
	os.Exit(1)
}

func count(db *sql.DB, query string, arg interface{}) int {
	var n int
	var err error
	if arg != nil {
		err = db.QueryRow(query, arg).Scan(&n)
	} else {
		err = db.QueryRow(query).Scan(&n)
	}
	if err != nil {
		failf("query %q: %v", query, err)
	}
	return n
}

func main() {
	dbPath := flag.String("db", "", "isolated gateway.db path (required)")
	expectProviders := flag.Int("expect-providers", -1, "expected providers count (-1 = any)")
	expectRequests := flag.Int("expect-requests", -1, "expected requests count (-1 = any)")
	checkProvider := flag.String("check-provider", "", "provider name that must appear in requests")
	flag.Parse()
	if *dbPath == "" {
		failf("-db is required")
	}
	abs, _ := filepath.Abs(*dbPath)
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		real := filepath.Join(home, ".lapwing")
		if abs == real || strings.HasPrefix(abs, real+string(filepath.Separator)) {
			failf("refusing to open real ~/.lapwing path %s", abs)
		}
	}
	dsn := "file:" + *dbPath + "?_pragma=busy_timeout(5000)&_pragma=journal_mode(WAL)"
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		failf("open: %v", err)
	}
	defer db.Close()
	if err := db.Ping(); err != nil {
		failf("ping: %v", err)
	}
	providers := count(db, "SELECT COUNT(*) FROM providers", nil)
	requests := count(db, "SELECT COUNT(*) FROM requests", nil)
	signatures := 0
	var sigExists int
	if err := db.QueryRow(`SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='thought_signatures'`).Scan(&sigExists); err == nil && sigExists > 0 {
		signatures = count(db, "SELECT COUNT(*) FROM thought_signatures", nil)
	}
	if *expectProviders >= 0 && providers != *expectProviders {
		failf("providers=%d want %d", providers, *expectProviders)
	}
	if *expectRequests >= 0 && requests != *expectRequests {
		failf("requests=%d want %d", requests, *expectRequests)
	}
	marker := 0
	if *checkProvider != "" {
		marker = count(db, "SELECT COUNT(*) FROM requests WHERE provider = ?", *checkProvider)
		if marker == 0 {
			failf("provider %q not visible in requests (marker=0)", *checkProvider)
		}
	}
	fmt.Printf("DBCHECK OK providers=%d requests=%d signatures=%d marker=%d\n", providers, requests, signatures, marker)
}
