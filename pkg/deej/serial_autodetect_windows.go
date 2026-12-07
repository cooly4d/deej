// +build windows

package deej

import (
	"errors"
	"fmt"
	"sort"
	"strings"

	"golang.org/x/sys/windows/registry"
)

var errNoAutoCOMPortFound = errors.New("no active Arduino/USB-serial COM port found")

// knownArduinoUSBPrefixes lists common USB-to-serial VID/PID prefixes in priority order
var knownArduinoUSBPrefixes = []string{
	"VID_1A86&PID_7523", // CH340 (Nano/Uno clones)
	"VID_1A86&PID_5523", // CH341
	"VID_2341&",         // Official Arduino
	"VID_2A03&",         // Arduino.org
	"VID_0403&PID_6001", // FTDI FT232R
	"VID_10C4&PID_EA60", // Silicon Labs CP210x
	"VID_2E8A&",         // Raspberry Pi Pico / RP2040
}

// detectArduinoCOMPort scans active Windows serial ports (SERIALCOMM) and matches them
// against known Arduino/CH340 USB devices in HKLM\SYSTEM\CurrentControlSet\Enum\USB.
func detectArduinoCOMPort() (string, string, error) {
	activePorts, err := getActiveSerialPorts()
	if err != nil {
		return "", "", fmt.Errorf("read active serial ports: %w", err)
	}
	if len(activePorts) == 0 {
		return "", "", errNoAutoCOMPortFound
	}

	usbKey, err := registry.OpenKey(registry.LOCAL_MACHINE, `SYSTEM\CurrentControlSet\Enum\USB`, registry.ENUMERATE_SUB_KEYS)
	if err == nil {
		defer usbKey.Close()

		subkeys, err := usbKey.ReadSubKeyNames(-1)
		if err == nil {
			// check in priority order so CH340 / Arduino boards win over Bluetooth COM ports
			for _, prefix := range knownArduinoUSBPrefixes {
				for _, vidPid := range subkeys {
					if !strings.HasPrefix(strings.ToUpper(vidPid), prefix) {
						continue
					}
					if port := findActivePortUnderUSBKey(vidPid, activePorts); port != "" {
						return port, vidPid, nil
					}
				}
			}
		}
	}

	// fallback: if there is exactly one active COM port on the machine, use it
	if len(activePorts) == 1 {
		for port := range activePorts {
			return port, "single-active-port", nil
		}
	}

	return "", "", errNoAutoCOMPortFound
}

func getActiveSerialPorts() (map[string]bool, error) {
	key, err := registry.OpenKey(registry.LOCAL_MACHINE, `HARDWARE\DEVICEMAP\SERIALCOMM`, registry.QUERY_VALUE)
	if err != nil {
		if errors.Is(err, registry.ErrNotExist) {
			return map[string]bool{}, nil
		}
		return nil, err
	}
	defer key.Close()

	names, err := key.ReadValueNames(-1)
	if err != nil {
		return nil, err
	}

	ports := make(map[string]bool, len(names))
	for _, name := range names {
		val, _, err := key.GetStringValue(name)
		if err == nil && strings.TrimSpace(val) != "" {
			ports[strings.ToUpper(strings.TrimSpace(val))] = true
		}
	}

	return ports, nil
}

func findActivePortUnderUSBKey(vidPid string, activePorts map[string]bool) string {
	devKeyPath := `SYSTEM\CurrentControlSet\Enum\USB\` + vidPid
	devKey, err := registry.OpenKey(registry.LOCAL_MACHINE, devKeyPath, registry.ENUMERATE_SUB_KEYS)
	if err != nil {
		return ""
	}
	defer devKey.Close()

	instances, err := devKey.ReadSubKeyNames(-1)
	if err != nil {
		return ""
	}
	sort.Strings(instances)

	for _, inst := range instances {
		dpPath := devKeyPath + `\` + inst + `\Device Parameters`
		dpKey, err := registry.OpenKey(registry.LOCAL_MACHINE, dpPath, registry.QUERY_VALUE)
		if err != nil {
			continue
		}
		portName, _, err := dpKey.GetStringValue("PortName")
		dpKey.Close()
		if err != nil {
			continue
		}
		portUpper := strings.ToUpper(strings.TrimSpace(portName))
		if activePorts[portUpper] {
			return portUpper
		}
	}

	return ""
}
