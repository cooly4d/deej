package deej

import (
	"testing"

	ps "github.com/mitchellh/go-ps"
)

type testProcess struct {
	id, parent int
	name       string
}

func (p testProcess) Pid() int           { return p.id }
func (p testProcess) PPid() int          { return p.parent }
func (p testProcess) Executable() string { return p.name }

func TestWebViewSnapshot(t *testing.T) {
	table := map[int]ps.Process{
		1: testProcess{1, 0, "Cider.exe"},
		2: testProcess{2, 1, "msedgewebview2.exe"},
		3: testProcess{3, 2, "MSedgeWebView2.exe"},
	}
	if name, ok := resolveWebViewHostExecutable(table[3], table); !ok || name != "Cider.exe" {
		t.Fatal(name, ok)
	}
	delete(table, 1)
	if _, ok := resolveWebViewHostExecutable(table[3], table); ok {
		t.Fatal("missing host resolved")
	}
}
