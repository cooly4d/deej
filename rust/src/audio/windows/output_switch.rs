//! Changes the default output device, through an interface that Microsoft never documented.
//! The Windows sound settings use it too.

use anyhow::{anyhow, Context, Result};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCommunications, eConsole, eMultimedia, eRender, IMMDevice, IMMDeviceEnumerator,
    DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};

use self::policy_config::{IPolicyConfig, POLICY_CONFIG_CLIENT};
use super::text_property;
use crate::types::OutputSwitch;

#[allow(non_snake_case, dead_code)]
mod policy_config {
    use windows::core::{interface, IUnknown, GUID, HRESULT, PCWSTR};
    use windows::Win32::Media::Audio::ERole;

    pub const POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

    /// Only `SetDefaultEndpoint` has its real signature. The others just keep its place in the
    /// vtable and must not be called.
    #[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    pub unsafe trait IPolicyConfig: IUnknown {
        fn GetMixFormat(&self) -> HRESULT;
        fn GetDeviceFormat(&self) -> HRESULT;
        fn ResetDeviceFormat(&self) -> HRESULT;
        fn SetDeviceFormat(&self) -> HRESULT;
        fn GetProcessingPeriod(&self) -> HRESULT;
        fn SetProcessingPeriod(&self) -> HRESULT;
        fn GetShareMode(&self) -> HRESULT;
        fn SetShareMode(&self) -> HRESULT;
        fn GetPropertyValue(&self) -> HRESULT;
        fn SetPropertyValue(&self) -> HRESULT;
        pub fn SetDefaultEndpoint(&self, device_id: PCWSTR, role: ERole) -> HRESULT;
        fn SetEndpointVisibility(&self) -> HRESULT;
    }
}

/// Makes the active output device with this friendly name (in any letter case) the default.
pub fn set_default_output(enumerator: &IMMDeviceEnumerator, target: &str) -> Result<OutputSwitch> {
    // best effort: without it we just switch
    // SAFETY: a plain COM call on a live object.
    let current_id = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .ok()
        .and_then(|device| device_id(&device));

    let (id, device_name) = find_output(enumerator, target)?
        .ok_or_else(|| anyhow!("active playback device not found: {target}"))?;

    if current_id.is_some_and(|current| current.eq_ignore_ascii_case(&id)) {
        return Ok(OutputSwitch {
            changed: false,
            device_name,
        });
    }

    let policy_config = create_policy_config().context("create IPolicyConfig")?;
    let id = HSTRING::from(id);
    // all three roles, so that voice chat apps follow too
    for role in [eConsole, eMultimedia, eCommunications] {
        // SAFETY: `id` is a null-terminated string that lives through the call, and the
        // signature is the one Windows uses for this vtable slot.
        unsafe { policy_config.SetDefaultEndpoint(PCWSTR(id.as_ptr()), role) }
            .ok()
            .with_context(|| format!("SetDefaultEndpoint(role={})", role.0))?;
    }
    Ok(OutputSwitch {
        changed: true,
        device_name,
    })
}

fn create_policy_config() -> windows::core::Result<IPolicyConfig> {
    // SAFETY: COM is initialised on this thread, and the class implements this interface.
    unsafe { CoCreateInstance(&POLICY_CONFIG_CLIENT, None, CLSCTX_ALL) }
}

/// Id and exact name of the first match. Devices that can't be read are skipped.
fn find_output(enumerator: &IMMDeviceEnumerator, name: &str) -> Result<Option<(String, String)>> {
    // SAFETY: plain COM calls on live objects.
    let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
        .context("EnumAudioEndpoints")?;
    // SAFETY: as above.
    let count = unsafe { devices.GetCount() }.context("GetCount")?;
    let name = name.trim().to_lowercase();

    Ok((0..count).find_map(|i| {
        // SAFETY: as above.
        let device = unsafe { devices.Item(i) }.ok()?;
        // SAFETY: as above.
        let properties = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
        let device_name = text_property(&properties, &PKEY_Device_FriendlyName).ok()?;
        if device_name.trim().to_lowercase() != name {
            return None;
        }
        Some((device_id(&device)?, device_name))
    }))
}

fn device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: on success this gives us a null-terminated string that we own. It is copied, then
    // freed once with the allocator the interface documents.
    let id = unsafe {
        let raw = device.GetId().ok().filter(|raw| !raw.is_null())?;
        let id = String::from_utf16_lossy(raw.as_wide());
        CoTaskMemFree(Some(raw.as_ptr().cast()));
        id
    };
    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::E_NOINTERFACE;

    use super::*;
    use crate::audio::new_backend;
    use crate::logger::Logger;

    /// This is what a wrong interface id, or a class that needs another kind of COM thread,
    /// would fail with. A machine without sound may fail in other ways.
    #[test]
    fn policy_config_works_on_our_kind_of_thread() {
        crate::audio::windows::tests::live_tests_wanted();
        let _backend = new_backend(&Logger::nop()).unwrap();
        // Not inside the `if let`: as part of the last expression it would outlive the backend, and COM.
        let policy_config = create_policy_config();
        if let Err(error) = &policy_config {
            assert_ne!(error.code(), E_NOINTERFACE);
        }
    }

    #[test]
    fn unknown_device_is_an_error() {
        let mut backend = new_backend(&Logger::nop()).unwrap();
        assert!(backend
            .set_default_output("No Such Device (deej test)")
            .is_err());
    }

    /// Needs two output devices. Set `DEEJ_TEST_AUDIO_SWITCH=1`, and their full names in
    /// `DEEJ_TEST_AUDIO_DEVICE_A` and `DEEJ_TEST_AUDIO_DEVICE_B`.
    #[test]
    fn switches_the_default_output_live() {
        if std::env::var("DEEJ_TEST_AUDIO_SWITCH").as_deref() != Ok("1") {
            return;
        }
        let a = std::env::var("DEEJ_TEST_AUDIO_DEVICE_A").unwrap();
        let b = std::env::var("DEEJ_TEST_AUDIO_DEVICE_B").unwrap();
        let mut backend = new_backend(&Logger::nop()).unwrap();

        // tells us which one was the default
        let a_was_default = !backend.set_default_output(&a).unwrap().changed;
        assert!(backend.set_default_output(&b).unwrap().changed);
        assert!(!backend.set_default_output(&b).unwrap().changed);
        if a_was_default {
            assert!(backend.set_default_output(&a).unwrap().changed);
        }
    }
}
