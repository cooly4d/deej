package deej

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestWorkerCrashLog(t *testing.T) {
	if os.Getenv("DEEJ_TEST_PANIC") == "1" {
		if err := EnableCrashLog(); err != nil {
			t.Fatal(err)
		}
		go func() { panic("deej test worker panic") }()
		select {}
	}
	exe, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	cmd := exec.Command(exe, "-test.run=^TestWorkerCrashLog$")
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), "DEEJ_TEST_PANIC=1")
	if err := cmd.Run(); err == nil {
		t.Fatal("expected subprocess to crash")
	}
	data, err := os.ReadFile(filepath.Join(dir, "logs", "deej-crash.log"))
	if err != nil || !strings.Contains(string(data), "panic: deej test worker panic") || !strings.Contains(string(data), "panic_test.go:") {
		t.Fatalf("missing panic stack: %v %s", err, data)
	}
}
