//go:build !windows

package deej

import (
	"io"
	"runtime"

	"github.com/jacobsa/go-serial/serial"
)

const serialReaderMode = "go-serial"

func openSerialPort(name string, baud uint) (io.ReadCloser, error) {
	opts := serial.OpenOptions{PortName: name, BaudRate: baud, DataBits: 8, StopBits: 1}
	if runtime.GOOS == "linux" {
		opts.MinimumReadSize = 1
	}
	return serial.Open(opts)
}
