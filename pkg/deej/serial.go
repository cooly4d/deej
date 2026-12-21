package deej

import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"os"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"go.uber.org/zap"

	"github.com/omriharel/deej/pkg/deej/util"
)

const (
	autoCOMPortKeyword = "auto"
	reconnectInterval  = 3 * time.Second
)

// SerialIO provides a deej-aware abstraction layer to managing serial I/O
type SerialIO struct {
	comPort  string
	baudRate uint

	deej   *Deej
	logger *zap.SugaredLogger

	mu           sync.Mutex
	shuttingDown bool
	shutdownChan chan struct{}
	connStopChan chan struct{}
	reconnecting bool

	connected bool
	conn      io.ReadCloser

	frameMu                    sync.Mutex
	rawValues                  []uint16
	resetSliders               atomic.Bool
	currentSliderPercentValues []float32

	sliderMoveConsumers []chan SliderMoveEvent
}

// SliderMoveEvent represents a single slider move captured by deej
type SliderMoveEvent struct {
	SliderID     int
	PercentValue float32
}

// NewSerialIO creates a SerialIO instance that uses the provided deej
// instance's connection info to establish communications with the arduino chip
func NewSerialIO(deej *Deej, logger *zap.SugaredLogger) (*SerialIO, error) {
	logger = logger.Named("serial")

	sio := &SerialIO{
		deej:                deej,
		logger:              logger,
		shutdownChan:        make(chan struct{}),
		connected:           false,
		conn:                nil,
		sliderMoveConsumers: []chan SliderMoveEvent{},
	}

	logger.Debug("Created serial i/o instance")

	// respond to config changes
	sio.setupOnConfigReload()

	return sio, nil
}

// resolveCOMPort returns the configured COM port or auto-detects an active Arduino/CH340 port
func (sio *SerialIO) resolveCOMPort() (string, error) {
	configured := strings.TrimSpace(sio.deej.config.ConnectionInfo.COMPort)
	if configured == "" || strings.EqualFold(configured, autoCOMPortKeyword) {
		port, matchedBy, err := detectArduinoCOMPort()
		if err != nil {
			return "", err
		}
		sio.logger.Infow("Auto-detected serial port", "comPort", port, "matchedBy", matchedBy)
		return port, nil
	}

	return configured, nil
}

// Start attempts to connect to our arduino chip (and starts background reconnect on any transient/unplugged error)
func (sio *SerialIO) Start() error {
	var err error

	// Retry brief permission errors (e.g. port still releasing after sleep/restart) before treating as busy
	for attempt := 0; attempt < 3; attempt++ {
		err = sio.connectOnce(false)
		if err == nil {
			return nil
		}
		if !errors.Is(err, os.ErrPermission) {
			break
		}
		if attempt < 2 {
			sio.logger.Debugw("Serial port temporarily busy on startup, retrying", "attempt", attempt+1, "error", err)
			time.Sleep(1500 * time.Millisecond)
		}
	}

	// If the port is still busy after retries (e.g. Arduino Serial Monitor or another deej), surface it
	if errors.Is(err, os.ErrPermission) {
		return err
	}

	// For missing/unplugged boards OR transient CH340 boot/wake errors ("Incorrect function.",
	// "A device attached to the system is not functioning."), keep retrying in the background
	sio.logger.Warnw("Serial connection not ready yet, will keep retrying in the background", "error", err)
	sio.startReconnectLoop(false)
	return nil
}

func (sio *SerialIO) connectOnce(notifyReconnect bool) error {
	sio.mu.Lock()
	if sio.shuttingDown {
		sio.mu.Unlock()
		return errors.New("serial: shutting down")
	}
	if sio.connected {
		sio.mu.Unlock()
		sio.logger.Warn("Already connected, can't start another without closing first")
		return errors.New("serial: connection already active")
	}
	sio.mu.Unlock()

	portName, err := sio.resolveCOMPort()
	if err != nil {
		return err
	}

	baud := uint(sio.deej.config.ConnectionInfo.BaudRate)
	sio.logger.Debugw("Attempting serial connection", "comPort", portName, "baudRate", baud)
	conn, err := openSerialPort(portName, baud)
	if err != nil {
		sio.logger.Warnw("Failed to open serial connection", "comPort", portName, "error", err)
		return fmt.Errorf("open serial connection: %w", err)
	}

	connStopChan := make(chan struct{})

	sio.mu.Lock()
	if sio.shuttingDown {
		sio.mu.Unlock()
		_ = conn.Close()
		return errors.New("serial: shutting down")
	}
	sio.comPort, sio.baudRate = portName, baud
	sio.conn = conn
	sio.connected = true
	sio.connStopChan = connStopChan
	sio.resetSliders.Store(true)
	sio.mu.Unlock()

	namedLogger := sio.logger.Named(strings.ToLower(portName))
	if notifyReconnect {
		namedLogger.Infow("Reconnected", "reader", serialReaderMode)
		sio.deej.notifier.Notify("deej reconnected", fmt.Sprintf("Connected to %s.", portName))
	} else {
		namedLogger.Infow("Connected", "reader", serialReaderMode)
	}

	// read lines until intentionally stopped or USB disconnected
	go func() {
		connReader := bufio.NewReader(conn)
		lineChannel, errChannel := sio.readLine(namedLogger, connReader, connStopChan)

		for {
			select {
			case <-connStopChan:
				// stopConnection owns the close on an intentional stop.
				return
			case readErr := <-errChannel:
				sio.closeConn(namedLogger, conn)

				// check if this was an intentional stop vs unexpected disconnect (e.g. unplugged USB)
				select {
				case <-connStopChan:
					return
				case <-sio.shutdownChan:
					return
				default:
					namedLogger.Warnw("Serial connection lost, waiting to reconnect", "error", readErr)
					sio.startReconnectLoop(true)
					return
				}
			case line := <-lineChannel:
				sio.handleLine(namedLogger, line)
			}
		}
	}()

	return nil
}

func (sio *SerialIO) startReconnectLoop(notifyOnSuccess bool) {
	sio.mu.Lock()
	if sio.shuttingDown || sio.reconnecting {
		sio.mu.Unlock()
		return
	}
	sio.reconnecting = true
	sio.mu.Unlock()

	go func() {
		defer func() {
			sio.mu.Lock()
			sio.reconnecting = false
			sio.mu.Unlock()
		}()

		ticker := time.NewTicker(reconnectInterval)
		defer ticker.Stop()

		for {
			select {
			case <-sio.shutdownChan:
				return
			case <-ticker.C:
				sio.mu.Lock()
				alreadyConnected := sio.connected
				stopping := sio.shuttingDown
				sio.mu.Unlock()
				if stopping || alreadyConnected {
					return
				}

				if err := sio.connectOnce(notifyOnSuccess); err == nil {
					return
				}
			}
		}
	}()
}

// stopConnection closes the active serial connection without permanently shutting down SerialIO
func (sio *SerialIO) stopConnection() {
	sio.mu.Lock()
	connStop := sio.connStopChan
	conn := sio.conn
	sio.connStopChan = nil
	sio.conn = nil
	sio.connected = false
	sio.mu.Unlock()

	if connStop != nil {
		close(connStop)
	}
	if conn != nil {
		_ = conn.Close()
	}
}

// Stop signals us to permanently shut down our serial connection and any reconnect loop
func (sio *SerialIO) Stop() {
	sio.mu.Lock()
	alreadyShuttingDown := sio.shuttingDown
	sio.shuttingDown = true
	sio.mu.Unlock()

	if !alreadyShuttingDown {
		close(sio.shutdownChan)
	}

	sio.logger.Debug("Shutting down serial connection")
	sio.stopConnection()
}

// SubscribeToSliderMoveEvents returns an unbuffered channel that receives
// a sliderMoveEvent struct every time a slider moves
func (sio *SerialIO) SubscribeToSliderMoveEvents() chan SliderMoveEvent {
	ch := make(chan SliderMoveEvent)
	sio.sliderMoveConsumers = append(sio.sliderMoveConsumers, ch)

	return ch
}

func (sio *SerialIO) setupOnConfigReload() {
	configReloadedChannel := sio.deej.config.SubscribeToChanges()

	const stopDelay = 50 * time.Millisecond

	go func() {
		for {
			select {
			case <-configReloadedChannel:

				// make any config reload unset our slider number to ensure process volumes are being re-set
				// (the next read line will emit SliderMoveEvent instances for all sliders)\
				// this needs to happen after a small delay, because the session map will also re-acquire sessions
				// whenever the config file is reloaded, and we don't want it to receive these move events while the map
				// is still cleared. this is kind of ugly, but shouldn't cause any issues
				go func() {
					<-time.After(stopDelay)
					sio.resetSliders.Store(true)
				}()

				// if connection params have changed, attempt to stop and start the connection
				configuredPort := strings.TrimSpace(sio.deej.config.ConnectionInfo.COMPort)
				sio.mu.Lock()
				port, baud := sio.comPort, sio.baudRate
				sio.mu.Unlock()
				portChanged := !strings.EqualFold(configuredPort, autoCOMPortKeyword) &&
					configuredPort != "" &&
					!strings.EqualFold(configuredPort, port)

				if portChanged || uint(sio.deej.config.ConnectionInfo.BaudRate) != baud {

					sio.logger.Info("Detected change in connection parameters, attempting to renew connection")
					sio.stopConnection()

					// let the connection close
					<-time.After(stopDelay)

					if err := sio.Start(); err != nil {
						sio.logger.Warnw("Failed to renew connection after parameter change", "error", err)
					} else {
						sio.logger.Debug("Renewed connection successfully")
					}
				}
			}
		}
	}()
}

func (sio *SerialIO) closeConn(logger *zap.SugaredLogger, conn io.ReadCloser) {
	sio.mu.Lock()
	if sio.conn != conn {
		sio.mu.Unlock()
		return
	}
	sio.conn = nil
	sio.connected = false
	sio.connStopChan = nil
	sio.mu.Unlock()

	if conn != nil {
		if err := conn.Close(); err != nil {
			logger.Debugw("Serial connection close returned error (may already be closed)", "error", err)
		} else {
			logger.Debug("Serial connection closed")
		}
	}
}

func (sio *SerialIO) readLine(logger *zap.SugaredLogger, reader *bufio.Reader, stopChan <-chan struct{}) (chan string, chan error) {
	ch := make(chan string)
	errCh := make(chan error, 1)

	go func() {
		for {
			line, err := reader.ReadString('\n')
			if err != nil {
				// Windows CH340 can return empty reads while the Arduino finishes booting after DTR reset
				if errors.Is(err, io.ErrNoProgress) {
					select {
					case <-stopChan:
						return
					case <-time.After(25 * time.Millisecond):
						continue
					}
				}

				if sio.deej.Verbose() {
					logger.Warnw("Failed to read line from serial", "error", err, "line", line)
				}

				errCh <- err
				return
			}

			if sio.deej.Verbose() {
				logger.Debugw("Read new line", "line", line)
			}

			select {
			case <-stopChan:
				return
			case ch <- line:
			}
		}
	}()

	return ch, errCh
}

// Parse into reusable storage. Reject the entire frame before changing any
// slider if a field is malformed or outside the Arduino ADC range.
func parseSliders(line string, values []uint16) []uint16 {
	if !strings.HasSuffix(line, "\r\n") {
		return nil
	}
	values = values[:0]
	var n uint16
	digits := 0
	for i := 0; i < len(line)-1; i++ {
		c := line[i]
		if c == '|' || i == len(line)-2 {
			if digits == 0 || n > 1023 {
				return nil
			}
			values = append(values, n)
			n, digits = 0, 0
		} else {
			if c < '0' || c > '9' || digits == 4 {
				return nil
			}
			n = n*10 + uint16(c-'0')
			digits++
		}
	}
	return values
}

func (sio *SerialIO) handleLine(logger *zap.SugaredLogger, line string) {
	// A previous connection may still be finishing its last frame.
	sio.frameMu.Lock()
	defer sio.frameMu.Unlock()
	values := parseSliders(line, sio.rawValues)
	if values == nil {
		return
	}
	sio.rawValues = values
	if sio.resetSliders.Swap(false) || len(values) != len(sio.currentSliderPercentValues) {
		logger.Infow("Detected sliders", "amount", len(values))
		sio.currentSliderPercentValues = make([]float32, len(values))
		for i := range values {
			sio.currentSliderPercentValues[i] = -1
		}
	}
	for sliderIdx, number := range values {
		// map the value from raw to a "dirty" float between 0 and 1 (e.g. 0.15451...)
		dirtyFloat := float32(number) / 1023.0

		// normalize it to an actual volume scalar between 0.0 and 1.0 with 2 points of precision
		normalizedScalar := util.NormalizeScalar(dirtyFloat)

		// if sliders are inverted, take the complement of 1.0
		if sio.deej.config.InvertSliders {
			normalizedScalar = 1 - normalizedScalar
		}

		// check if it changes the desired state (could just be a jumpy raw slider value)
		if util.SignificantlyDifferent(sio.currentSliderPercentValues[sliderIdx], normalizedScalar, sio.deej.config.NoiseReductionLevel) {

			// if it does, update the saved value and create a move event
			sio.currentSliderPercentValues[sliderIdx] = normalizedScalar

			event := SliderMoveEvent{SliderID: sliderIdx, PercentValue: normalizedScalar}
			if sio.deej.Verbose() {
				logger.Debugw("Slider moved", "event", event)
			}
			for _, consumer := range sio.sliderMoveConsumers {
				consumer <- event
			}
		}
	}
}
