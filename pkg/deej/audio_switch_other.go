// +build !windows

package deej

import "errors"

func setDefaultAudioOutputDevice(targetName string) (bool, string, error) {
	return false, "", errors.New("audio output switching is only supported on Windows")
}
