package deej

import (
	"bufio"
	"errors"
	"io"
	"math"
	"testing"
	"time"

	"golang.org/x/sys/windows"
)

func TestImmediateSerialTimeouts(t *testing.T) {
	got := immediateTimeouts()
	if got.ReadIntervalTimeout != math.MaxUint32 || got.ReadTotalTimeoutMultiplier != 0 || got.ReadTotalTimeoutConstant != 0 {
		t.Fatalf("ReadFile could wait for a future byte: %+v", got)
	}
}

type testCOM struct {
	input            []string
	reads, closes    int
	started, release chan struct{}
}

func (d *testCOM) queued() (uint32, error) {
	if len(d.input) == 0 {
		return 0, windows.ERROR_DEVICE_NOT_CONNECTED
	}
	n := len(d.input[0])
	if n == 0 {
		d.input = d.input[1:]
	}
	return uint32(n), nil
}

func (d *testCOM) read(b []byte) (int, error) {
	d.reads++
	if len(b) == 0 || len(b) > len(d.input[0]) {
		return 0, errors.New("read requested unavailable data")
	}
	if d.started != nil {
		close(d.started)
		<-d.release
	}
	n := copy(b, d.input[0])
	d.input[0] = d.input[0][n:]
	return n, nil
}

func (d *testCOM) close() error { d.closes++; return nil }

func testPort(t *testing.T, dev *testCOM, interval time.Duration) *queuedPort {
	t.Helper()
	p := &queuedPort{device: dev, ticker: time.NewTicker(interval), done: make(chan struct{})}
	t.Cleanup(func() { p.Close() })
	return p
}

func TestQueuedSerialFrames(t *testing.T) {
	dev := &testCOM{input: []string{"", "1|2|3", "", "|4|5|6\r", "\n7|8\r\n"}}
	p := testPort(t, dev, time.Millisecond)
	r := bufio.NewReader(p)
	for _, want := range []string{"1|2|3|4|5|6\r\n", "7|8\r\n"} {
		if got, err := r.ReadString('\n'); err != nil || got != want {
			t.Fatalf("frame %q, %v, want %q", got, err, want)
		}
	}
	if _, err := r.ReadByte(); !errors.Is(err, windows.ERROR_DEVICE_NOT_CONNECTED) || dev.reads != 3 {
		t.Fatalf("disconnect: %v, reads: %d", err, dev.reads)
	}
}

func TestQueuedSerialCloseDuringRead(t *testing.T) {
	dev := &testCOM{input: []string{"abc"}, started: make(chan struct{}), release: make(chan struct{})}
	p := testPort(t, dev, time.Hour)
	result := make(chan error, 1)
	go func() {
		b := make([]byte, 2)
		n, err := p.readAvailable(b)
		if n != 2 || string(b) != "ab" {
			err = errors.New("failed to cap read to destination size")
		}
		result <- err
	}()
	<-dev.started
	if p.mu.TryLock() {
		p.mu.Unlock()
		t.Error("handle exposed to Close during read")
	}
	closed := make(chan error, 1)
	go func() { closed <- p.Close() }()
	close(dev.release)
	if err := <-result; err != nil {
		t.Fatal(err)
	}
	if err := <-closed; err != nil {
		t.Fatal(err)
	}
	if err := p.Close(); err != nil || dev.closes != 1 {
		t.Fatalf("close count %d, err %v", dev.closes, err)
	}
	if _, err := p.readAvailable(make([]byte, 4)); !errors.Is(err, io.ErrClosedPipe) {
		t.Fatalf("read after close: %v", err)
	}
}

func TestQueuedSerialStopWhileIdle(t *testing.T) {
	p := testPort(t, &testCOM{}, time.Hour)
	result := make(chan error, 1)
	go func() { _, err := p.Read(make([]byte, 1)); result <- err }()
	p.Close()
	select {
	case err := <-result:
		if !errors.Is(err, io.ErrClosedPipe) {
			t.Fatal(err)
		}
	case <-time.After(time.Second):
		t.Fatal("idle reader did not stop")
	}
}
