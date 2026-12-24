// backupcheck decrypts a .lapwing-backup file with the real Go
// internal/config code (ParseAndDecryptBackup: PBKDF2-SHA256 + AES-256-GCM)
// and verifies provider/model/route counts. Used by the M1 Rust parity
// test: Rust encrypts a payload, this Go helper must decrypt it.
//
// Refuses files under a real ~/.lapwing. Test-only fake passphrases.
package main

import (
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"github.com/openlapwing/openlapwing/internal/config"
)

func failf(format string, args ...interface{}) {
	fmt.Printf("BACKUPCHECK FAIL: "+format+"\n", args...)
	os.Exit(1)
}

func main() {
	file := flag.String("decrypt", "", "path to .lapwing-backup file (required)")
	passphrase := flag.String("passphrase", "", "backup passphrase")
	expectProviders := flag.Int("expect-providers", -1, "expected provider count (-1 = any)")
	expectModels := flag.Int("expect-models", -1, "expected total model count (-1 = any)")
	expectRoutes := flag.Int("expect-routes", -1, "expected route count (-1 = any)")
	flag.Parse()
	if *file == "" {
		failf("-decrypt is required")
	}
	abs, _ := filepath.Abs(*file)
	if home, err := os.UserHomeDir(); err == nil && home != "" {
		real := filepath.Join(home, ".lapwing")
		if abs == real || strings.HasPrefix(abs, real+string(filepath.Separator)) {
			failf("refusing to open real ~/.lapwing path %s", abs)
		}
	}
	raw, err := os.ReadFile(*file)
	if err != nil {
		failf("read %s: %v", *file, err)
	}
	env, payload, err := config.ParseAndDecryptBackup(raw, *passphrase)
	if err != nil {
		failf("go decrypt failed: %v", err)
	}
	models := 0
	for _, p := range payload.Providers {
		models += len(p.Models)
	}
	if *expectProviders >= 0 && len(payload.Providers) != *expectProviders {
		failf("providers=%d want %d", len(payload.Providers), *expectProviders)
	}
	if *expectModels >= 0 && models != *expectModels {
		failf("models=%d want %d", models, *expectModels)
	}
	if *expectRoutes >= 0 && len(payload.Routes) != *expectRoutes {
		failf("routes=%d want %d", len(payload.Routes), *expectRoutes)
	}
	fmt.Printf("BACKUPCHECK OK providers=%d models=%d routes=%d encrypted=%v format=%s version=%d\n",
		len(payload.Providers), models, len(payload.Routes), env.Encrypted, env.Format, env.Version)
}
