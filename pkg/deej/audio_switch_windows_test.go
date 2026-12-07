// +build windows

package deej

import (
	"os"
	"testing"
)

func TestSetDefaultAudioOutputDeviceLive(t *testing.T) {
	if os.Getenv("DEEJ_TEST_AUDIO_SWITCH") != "1" {
		t.Skip("set DEEJ_TEST_AUDIO_SWITCH=1 to run live audio switch test")
	}

	devA := "Speakers (Yeti Classic)"
	devB := "Speakers (Realtek(R) Audio)"

	// Probe which one is currently default by trying to switch to devA first
	changedToA, nameA, err := setDefaultAudioOutputDevice(devA)
	if err != nil {
		t.Fatalf("switch to %s failed: %v", devA, err)
	}
	t.Logf("Switch to %s -> changed=%v resolved=%q", devA, changedToA, nameA)

	// Now switch to devB (must change!)
	changedToB, nameB, err := setDefaultAudioOutputDevice(devB)
	if err != nil {
		t.Fatalf("switch to %s failed: %v", devB, err)
	}
	if !changedToB {
		t.Fatalf("expected changed=true when switching from %s to %s", devA, devB)
	}
	t.Logf("Switch to %s -> changed=%v resolved=%q", devB, changedToB, nameB)

	// Calling devB again must be a no-op (changed=false)
	changedAgain, _, err := setDefaultAudioOutputDevice(devB)
	if err != nil {
		t.Fatalf("second switch to %s failed: %v", devB, err)
	}
	if changedAgain {
		t.Fatalf("expected changed=false when %s is already default", devB)
	}

	// Restore original default if devA was originally active
	if !changedToA {
		if _, _, err := setDefaultAudioOutputDevice(devA); err != nil {
			t.Fatalf("failed to restore %s: %v", devA, err)
		}
		t.Logf("Restored original default: %s", devA)
	}
}
