// +build !windows

package deej

import "errors"

var errNoAutoCOMPortFound = errors.New("automatic COM port detection is only supported on Windows")

func detectArduinoCOMPort() (string, string, error) {
	return "", "", errNoAutoCOMPortFound
}
