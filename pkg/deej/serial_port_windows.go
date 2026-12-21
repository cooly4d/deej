package deej

import (
	"fmt"
	"io"
	"math"
	"strings"
	"sync"
	"time"
	"unsafe"

	"golang.org/x/sys/windows"
)

const serialReaderMode = "synchronous, queued bytes only"

// Do not go back to go-serial on Windows. With deej's MinimumReadSize of 0 it always
// sets interval and multiplier to MAXDWORD with a constant in between (stock deej:
// MAXDWORD-1), meaning "wait for the first byte". In that mode CH341S64.SYS
// 4.0.2026.2 reloads its current read IRP without re-checking it for NULL at
// +0x48a1, which blue-screened Windows (0xD1, address 0x38) four times between
// 2026-12-08 and 2026-12-20. Zero multiplier and constant return immediately, even
// on an empty queue, and never reach that instruction.
// https://learn.microsoft.com/windows/win32/api/winbase/ns-winbase-commtimeouts
func immediateTimeouts() windows.CommTimeouts {
	return windows.CommTimeouts{ReadIntervalTimeout: math.MaxUint32}
}

func openSerialPort(name string, baud uint) (io.ReadCloser, error) {
	if !strings.HasPrefix(name, "\\") {
		name = "\\\\.\\" + name
	}
	path, err := windows.UTF16PtrFromString(name)
	if err != nil {
		return nil, err
	}
	// Exclusive, synchronous handle. No overlapped operation survives ReadFile.
	h, err := windows.CreateFile(path, windows.GENERIC_READ|windows.GENERIC_WRITE,
		0, nil, windows.OPEN_EXISTING, windows.FILE_ATTRIBUTE_NORMAL, 0)
	if err != nil {
		return nil, err
	}
	if err := configureSerial(h, baud); err != nil {
		windows.CloseHandle(h)
		return nil, err
	}
	return &queuedPort{
		device: comDevice(h),
		ticker: time.NewTicker(16 * time.Millisecond),
		done:   make(chan struct{}),
	}, nil
}

func configureSerial(h windows.Handle, baud uint) error {
	// Preserve deej's 8N1 framing and DTR, with no flow control.
	const binaryMode = 1
	var dcb windows.DCB
	dcb.DCBlength = uint32(unsafe.Sizeof(dcb))
	if err := windows.GetCommState(h, &dcb); err != nil {
		return fmt.Errorf("get serial settings: %w", err)
	}
	dcb.BaudRate, dcb.ByteSize = uint32(baud), 8
	dcb.Flags = binaryMode | windows.DTR_CONTROL_ENABLE
	dcb.Parity, dcb.StopBits = windows.NOPARITY, windows.ONESTOPBIT
	if err := windows.SetCommState(h, &dcb); err != nil {
		return fmt.Errorf("set serial settings: %w", err)
	}
	if err := windows.SetupComm(h, 4096, 64); err != nil {
		return fmt.Errorf("set serial buffers: %w", err)
	}
	want := immediateTimeouts()
	if err := windows.SetCommTimeouts(h, &want); err != nil {
		return fmt.Errorf("set immediate reads: %w", err)
	}
	var got windows.CommTimeouts
	if err := windows.GetCommTimeouts(h, &got); err != nil {
		return fmt.Errorf("verify immediate reads: %w", err)
	}
	if got != want {
		return fmt.Errorf("serial driver did not accept immediate reads: %+v", got)
	}
	return nil
}

type comDevice windows.Handle

func (h comDevice) queued() (uint32, error) {
	var status windows.ComStat
	var flags uint32
	err := windows.ClearCommError(windows.Handle(h), &flags, &status)
	return status.CBInQue, err
}

func (h comDevice) read(b []byte) (int, error) {
	var n uint32
	err := windows.ReadFile(windows.Handle(h), b, &n, nil)
	return int(n), err
}

func (h comDevice) close() error { return windows.CloseHandle(windows.Handle(h)) }

type queuedPort struct {
	mu     sync.Mutex // Close never releases the handle during a status check or read.
	device interface {
		queued() (uint32, error)
		read([]byte) (int, error)
		close() error
	}
	ticker *time.Ticker
	done   chan struct{}
}

func (p *queuedPort) Close() error {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.device == nil {
		return nil
	}
	close(p.done)
	p.ticker.Stop()
	err := p.device.close()
	p.device = nil
	return err
}

func (p *queuedPort) Read(b []byte) (int, error) {
	if len(b) == 0 {
		return 0, nil
	}
	// Wait in Go between polls. Empty queues (including board reset) never
	// issue ReadFile and never discard a partial line buffered by bufio.
	for {
		select {
		case <-p.done:
			return 0, io.ErrClosedPipe
		case <-p.ticker.C:
			n, err := p.readAvailable(b)
			if n != 0 || err != nil {
				return n, err
			}
		}
	}
}

func (p *queuedPort) readAvailable(b []byte) (int, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.device == nil {
		return 0, io.ErrClosedPipe
	}
	n, err := p.device.queued()
	if err != nil || n == 0 {
		return 0, err
	}
	if n < uint32(len(b)) {
		b = b[:n]
	}
	return p.device.read(b)
}
