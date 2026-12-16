package deej

import (
	"go.uber.org/zap"
	"testing"
)

func BenchmarkIdleSliders(b *testing.B) {
	logger := zap.NewNop().Sugar()
	sio := &SerialIO{deej: &Deej{config: &CanonicalConfig{}}, logger: logger}
	const line = "123|0|512|998|1023|78\r\n"
	sio.handleLine(logger, line)
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		sio.handleLine(logger, line)
	}
}

func TestSliderFrames(t *testing.T) {
	for _, line := range []string{"", "\r\n", "12|\r\n", "|3\r\n", "12|1024\r\n", "8|4x\r\n", "12\n", "00001\r\n"} {
		if parseSliders(line, nil) != nil {
			t.Errorf("accepted %q", line)
		}
	}
	logger := zap.NewNop().Sugar()
	sio := &SerialIO{deej: &Deej{config: &CanonicalConfig{}}, logger: logger}
	events := make(chan SliderMoveEvent, 10)
	sio.sliderMoveConsumers = []chan SliderMoveEvent{events}
	sio.handleLine(logger, "0|1023\r\n")
	if len(events) != 2 || <-events != (SliderMoveEvent{0, 0}) || <-events != (SliderMoveEvent{1, 1}) {
		t.Fatal("initial values")
	}
	sio.handleLine(logger, "1|1023\r\n")
	sio.handleLine(logger, "555|bad\r\n")
	if len(events) != 0 {
		t.Fatal("noise or partial update")
	}
	sio.deej.config.InvertSliders = true
	sio.resetSliders.Store(true)
	sio.handleLine(logger, "0|1023\r\n")
	if len(events) != 2 || <-events != (SliderMoveEvent{0, 1}) || <-events != (SliderMoveEvent{1, 0}) {
		t.Fatal("inverted values")
	}
}
