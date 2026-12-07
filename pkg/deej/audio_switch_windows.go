// +build windows

package deej

import (
	"errors"
	"fmt"
	"runtime"
	"strings"
	"syscall"
	"unsafe"

	ole "github.com/go-ole/go-ole"
	wca "github.com/moutend/go-wca"
)

var (
	clsidPolicyConfigClient = ole.NewGUID("{870af99c-171d-4f9e-af0d-e63df40c2bc9}")
	iidPolicyConfig         = ole.NewGUID("{f8679f50-850a-41cf-9c72-430f290290c8}")
)

type iPolicyConfig struct {
	ole.IUnknown
}

type iPolicyConfigVtbl struct {
	ole.IUnknownVtbl
	GetMixFormat          uintptr
	GetDeviceFormat       uintptr
	ResetDeviceFormat     uintptr
	SetDeviceFormat       uintptr
	GetProcessingPeriod   uintptr
	SetProcessingPeriod   uintptr
	GetShareMode          uintptr
	SetShareMode          uintptr
	GetPropertyValue      uintptr
	SetPropertyValue      uintptr
	SetDefaultEndpoint    uintptr
	SetEndpointVisibility uintptr
}

func (pc *iPolicyConfig) vtable() *iPolicyConfigVtbl {
	return (*iPolicyConfigVtbl)(unsafe.Pointer(pc.RawVTable))
}

func (pc *iPolicyConfig) SetDefaultEndpoint(deviceID string, role uint32) error {
	idPtr, err := syscall.UTF16PtrFromString(deviceID)
	if err != nil {
		return fmt.Errorf("encode device ID: %w", err)
	}

	hr, _, _ := syscall.Syscall(
		pc.vtable().SetDefaultEndpoint,
		3,
		uintptr(unsafe.Pointer(pc)),
		uintptr(unsafe.Pointer(idPtr)),
		uintptr(role),
	)
	if hr != 0 {
		return ole.NewError(hr)
	}

	return nil
}

// getEndpointID safely reads an IMMDevice endpoint ID on 64-bit Windows.
// (go-wca v0.1.2's built-in IMMDevice.GetId truncates the LPWSTR pointer to uint32.)
func getEndpointID(dev *wca.IMMDevice) (string, error) {
	var strPtr *uint16
	hr, _, _ := syscall.Syscall(
		dev.VTable().GetId,
		2,
		uintptr(unsafe.Pointer(dev)),
		uintptr(unsafe.Pointer(&strPtr)),
		0,
	)
	if hr != 0 {
		return "", ole.NewError(hr)
	}
	if strPtr == nil {
		return "", errors.New("GetId returned nil pointer")
	}
	defer ole.CoTaskMemFree(uintptr(unsafe.Pointer(strPtr)))

	slice := (*[1 << 16]uint16)(unsafe.Pointer(strPtr))
	return syscall.UTF16ToString(slice[:]), nil
}

// setDefaultAudioOutputDevice switches Windows' default playback endpoint (Console, Multimedia, Communications)
// to the active render device matching targetName (case-insensitive).
// Returns changed=false if the target device is already the current default.
func setDefaultAudioOutputDevice(targetName string) (bool, string, error) {
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()

	shouldUninit := true
	if err := ole.CoInitializeEx(0, ole.COINIT_APARTMENTTHREADED); err != nil {
		const sFalse = 1
		oleErr := &ole.OleError{}
		if errors.As(err, &oleErr) && oleErr.Code() == sFalse {
			// already initialized on this thread; CoUninitialize still pairs with S_FALSE
		} else {
			shouldUninit = false
			return false, "", fmt.Errorf("CoInitializeEx: %w", err)
		}
	}
	if shouldUninit {
		defer ole.CoUninitialize()
	}

	var mmde *wca.IMMDeviceEnumerator
	if err := wca.CoCreateInstance(
		wca.CLSID_MMDeviceEnumerator,
		0,
		wca.CLSCTX_ALL,
		wca.IID_IMMDeviceEnumerator,
		&mmde,
	); err != nil {
		return false, "", fmt.Errorf("create IMMDeviceEnumerator: %w", err)
	}
	defer mmde.Release()

	// get current default render endpoint ID (best-effort)
	var currentDefaultID string
	var defaultDev *wca.IMMDevice
	if err := mmde.GetDefaultAudioEndpoint(wca.ERender, wca.EConsole, &defaultDev); err == nil && defaultDev != nil {
		if id, err := getEndpointID(defaultDev); err == nil {
			currentDefaultID = id
		}
		defaultDev.Release()
	}

	// enumerate active playback endpoints to find the target device ID
	var collection *wca.IMMDeviceCollection
	if err := mmde.EnumAudioEndpoints(wca.ERender, wca.DEVICE_STATE_ACTIVE, &collection); err != nil {
		return false, "", fmt.Errorf("EnumAudioEndpoints: %w", err)
	}
	defer collection.Release()

	var count uint32
	if err := collection.GetCount(&count); err != nil {
		return false, "", fmt.Errorf("GetCount: %w", err)
	}

	targetLower := strings.ToLower(strings.TrimSpace(targetName))
	var matchedID string
	var matchedName string

	for i := uint32(0); i < count; i++ {
		var dev *wca.IMMDevice
		if err := collection.Item(i, &dev); err != nil || dev == nil {
			continue
		}

		var propStore *wca.IPropertyStore
		if err := dev.OpenPropertyStore(wca.STGM_READ, &propStore); err == nil && propStore != nil {
			val := &wca.PROPVARIANT{}
			if err := propStore.GetValue(&wca.PKEY_Device_FriendlyName, val); err == nil {
				friendlyName := val.String()
				if strings.ToLower(strings.TrimSpace(friendlyName)) == targetLower {
					if devID, err := getEndpointID(dev); err == nil && devID != "" {
						matchedID = devID
						matchedName = friendlyName
					}
				}
			}
			propStore.Release()
		}

		dev.Release()

		if matchedID != "" {
			break
		}
	}

	if matchedID == "" {
		return false, "", fmt.Errorf("active playback device not found: %s", targetName)
	}

	// already using this device - skip switching and avoid toast spam
	if currentDefaultID != "" && strings.EqualFold(currentDefaultID, matchedID) {
		return false, matchedName, nil
	}

	var policyConfig *iPolicyConfig
	if err := wca.CoCreateInstance(
		clsidPolicyConfigClient,
		0,
		wca.CLSCTX_ALL,
		iidPolicyConfig,
		&policyConfig,
	); err != nil {
		return false, "", fmt.Errorf("create IPolicyConfig: %w", err)
	}
	defer policyConfig.Release()

	// switch Console (0), Multimedia (1), and Communications (2) so both apps and Discord follow
	for _, role := range []uint32{wca.EConsole, wca.EMultimedia, wca.ECommunications} {
		if err := policyConfig.SetDefaultEndpoint(matchedID, role); err != nil {
			return false, "", fmt.Errorf("SetDefaultEndpoint(role=%d): %w", role, err)
		}
	}

	return true, matchedName, nil
}
