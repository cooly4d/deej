package deej

import (
	"os"
	"path/filepath"
	"runtime/debug"
)

// EnableCrashLog duplicates unhandled panics and runtime fatal errors to disk.
// The runtime retains its own handle. No recovery goroutine or shutdown locks
// are needed, even if the failing goroutine holds an application lock.
func EnableCrashLog() error {
	if err := os.MkdirAll(logDirectory, 0700); err != nil {
		return err
	}
	path := filepath.Join(logDirectory, "deej-crash.log")
	// Keep the last report across successful restarts. Rotate only large logs.
	if info, err := os.Stat(path); err == nil && info.Size() >= 1<<20 {
		if err := os.Rename(path, path+".previous"); err != nil {
			return err
		}
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0600)
	if err != nil {
		return err
	}
	defer f.Close()
	return debug.SetCrashOutput(f, debug.CrashOptions{})
}
