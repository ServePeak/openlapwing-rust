package gateway

import (
	"os"
	"runtime/debug"
)

// ApplyDefaultGCTuning lowers the GC heap target for the long-running gateway
// processes when the user has not chosen one. Measured on a real-sized config
// (17 providers, ~3.6k models) under dashboard load, GOGC=50 cuts resident
// memory by roughly 3-4 MB versus the default 100 while GC pauses stay
// sub-millisecond, which matters on machines sharing RAM with local models.
// Explicit GOGC/GOMEMLIMIT settings in the environment always win, so power
// users keep full control.
func ApplyDefaultGCTuning() {
	if os.Getenv("GOGC") != "" || os.Getenv("GOMEMLIMIT") != "" {
		return
	}
	debug.SetGCPercent(50)
}
