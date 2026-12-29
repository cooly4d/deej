//! Windows audio sessions, through the Core Audio APIs (WASAPI).

mod foreground;
mod output_switch;
mod processes;
mod sessions;

use std::fmt::Display;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use windows::core::{implement, Interface, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName,
};
use windows::Win32::Foundation::{PROPERTYKEY, S_OK};
use windows::Win32::Media::Audio::{
    eAll, eCapture, eConsole, eRender, EDataFlow, ERole, IAudioSessionControl2,
    IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, DEVICE_STATE, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

use self::foreground::ForegroundWindow;
use self::processes::Processes;
use self::sessions::{DefaultDeviceVersion, DeviceSession, ProcessSession};
use crate::logger::{Level, Logger, Value};
use crate::types::{AudioBackend, OutputSwitch, Session};
use crate::{debug, warn};

/// Call on the thread that will use the backend.
pub fn new_backend(logger: &Logger) -> Result<Box<dyn AudioBackend>> {
    let session_logger = logger.named("sessions");
    let logger = logger.named("session_finder");
    let step = Step {
        logger: &logger,
        index: None,
    };

    let com = step.check(
        Com::initialize(),
        "Failed to call CoInitializeEx",
        "call CoInitializeEx",
    )?;
    let enumerator = step.check(
        // SAFETY: COM is initialised, and the class implements this interface.
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) },
        "Failed to call CoCreateInstance",
        "call CoCreateInstance",
    )?;

    debug!(logger, "Created WCA session finder instance");
    Ok(Box::new(Backend {
        logger,
        session_logger,
        foreground: ForegroundWindow::new(),
        default_device_changes: Arc::default(),
        notifications: None,
        enumerator,
        com,
    }))
}

/// Keeps COM initialised on the audio thread. Everything that owns COM objects also holds one
/// of these, declared after them, so that COM goes away last.
///
/// The Go version joined a single-threaded apartment for every scan and left it right after,
/// while the sessions lived on and were used from other threads. That isn't allowed, and a
/// single-threaded apartment also has to pump window messages, which this thread never does.
/// The multithreaded apartment has no such duty and the audio objects support it, so joining
/// it once for the whole life of the thread is enough.
struct Com(());

impl Com {
    /// `Rc` is what makes the result stay on this thread.
    fn initialize() -> windows::core::Result<Rc<Self>> {
        // SAFETY: no preconditions. Every success, including "already initialised", is paired
        // with the call in `drop`.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        Ok(Rc::new(Self(())))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: pairs with the successful call in `initialize`, on the same thread.
        unsafe { CoUninitialize() };
    }
}

/// Counts changes of the default device. Windows calls this on a thread of its own, so it must
/// not do anything else: no logging (it takes a lock), no COM calls.
#[implement(IMMNotificationClient)]
struct DefaultDeviceCounter(Arc<AtomicU32>);

impl IMMNotificationClient_Impl for DefaultDeviceCounter_Impl {
    /// Called several times per change, once for each media role.
    fn OnDefaultDeviceChanged(
        &self,
        _: EDataFlow,
        _: ERole,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

/// An active registration for device notifications.
struct Notifications {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl Notifications {
    fn register(
        enumerator: &IMMDeviceEnumerator,
        changes: &Arc<AtomicU32>,
    ) -> windows::core::Result<Self> {
        let client = DefaultDeviceCounter(changes.clone()).into();
        // SAFETY: the client stays alive until `drop` has unregistered it.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }?;
        Ok(Self {
            enumerator: enumerator.clone(),
            client,
        })
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        // SAFETY: the client was registered with this enumerator. There is nothing left to do
        // if this fails.
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.client)
        };
    }
}

/// Logs and wraps the errors of one step of a scan.
struct Step<'a> {
    logger: &'a Logger,
    /// Which device or session the step is about.
    index: Option<(&'static str, i32)>,
}

impl Step<'_> {
    fn check<T, E: Into<anyhow::Error>>(
        &self,
        result: std::result::Result<T, E>,
        message: &str,
        context: impl Display + Send + Sync + 'static,
    ) -> Result<T> {
        result.map_err(|error| {
            let error = error.into();
            let mut fields: Vec<(&str, Value)> = Vec::new();
            if let Some((key, index)) = self.index {
                fields.push((key, index.into()));
            }
            fields.push(("error", (&error).into()));
            self.logger.write(Level::Warn, message, &fields);
            error.context(context)
        })
    }
}

struct Backend {
    logger: Logger,
    session_logger: Logger,
    foreground: ForegroundWindow,
    default_device_changes: Arc<AtomicU32>,
    // Dropped in this order: unregister, release the enumerator, leave COM.
    /// Set by the first scan.
    notifications: Option<Notifications>,
    enumerator: IMMDeviceEnumerator,
    com: Rc<Com>,
}

impl AudioBackend for Backend {
    fn get_all_sessions(&mut self) -> Result<Vec<Box<dyn Session>>> {
        let step = Step {
            logger: &self.logger,
            index: None,
        };

        if self.notifications.is_none() {
            let registered = step.check(
                Notifications::register(&self.enumerator, &self.default_device_changes),
                "Failed to call RegisterEndpointNotificationCallback",
                "call RegisterEndpointNotificationCallback",
            );
            self.notifications = Some(step.check(
                registered,
                "Failed to register default device change callback",
                "register default device change callback",
            )?);
        }
        // Read before looking up the default devices: if they change during the scan, the new
        // master sessions are outdated from the start and the next volume change scans again.
        let version = DefaultDeviceVersion::current(&self.default_device_changes);

        // SAFETY: a plain COM call on a live object.
        let default_device =
            |flow| unsafe { self.enumerator.GetDefaultAudioEndpoint(flow, eConsole) };
        let output = step.check(
            default_device(eRender),
            "Failed to call GetDefaultAudioEndpoint (out)",
            "call GetDefaultAudioEndpoint (out)",
        );
        let output = step.check(
            output,
            "Failed to get default audio endpoints",
            "get default audio endpoints",
        )?;
        // allow this call to fail (not all users have a microphone connected)
        let input = default_device(eCapture).ok();
        if input.is_none() {
            warn!(
                self.logger,
                "No default input device detected, proceeding without it (\"mic\" will not work)"
            );
        }

        let mut sessions: Vec<Box<dyn Session>> = Vec::new();
        sessions.push(Box::new(step.check(
            self.device_session(&output, "master", "master", Some(version.clone())),
            "Failed to get master audio output session",
            "get master audio output session",
        )?));
        if let Some(input) = input {
            sessions.push(Box::new(step.check(
                self.device_session(&input, "mic", "mic", Some(version)),
                "Failed to get master audio input session",
                "get master audio input session",
            )?));
        }
        step.check(
            self.add_all_devices(&mut sessions),
            "Failed to enumerate device sessions",
            "enumerate device sessions",
        )?;
        Ok(sessions)
    }

    fn set_default_output(&mut self, device_name: &str) -> Result<OutputSwitch> {
        output_switch::set_default_output(&self.enumerator, device_name)
    }

    fn current_window_process_names(&mut self) -> Result<Vec<String>> {
        self.foreground.process_names()
    }
}

impl Backend {
    fn device_session(
        &self,
        device: &IMMDevice,
        name: &str,
        logger_name: &str,
        default_device: Option<DefaultDeviceVersion>,
    ) -> Result<DeviceSession> {
        let step = Step {
            logger: &self.logger,
            index: None,
        };
        let volume = step.check(
            // SAFETY: a plain COM call on a live object; this interface takes no parameters.
            unsafe { device.Activate(CLSCTX_ALL, None) },
            "Failed to activate AudioEndpointVolume for master session",
            "activate master session",
        )?;
        let logger = self.session_logger.named(logger_name);
        Ok(DeviceSession::new(
            logger,
            volume,
            name,
            default_device,
            self.com.clone(),
        ))
    }

    /// Makes every device's main volume available under its friendly name. For output devices,
    /// this also adds the sessions of the processes that use it.
    fn add_all_devices(&self, sessions: &mut Vec<Box<dyn Session>>) -> Result<()> {
        let step = Step {
            logger: &self.logger,
            index: None,
        };
        let devices = step.check(
            // SAFETY: a plain COM call on a live object.
            unsafe {
                self.enumerator
                    .EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE)
            },
            "Failed to enumerate active audio endpoints",
            "enumerate active audio endpoints",
        )?;
        let processes = processes::snapshot().context("snapshot audio processes")?;
        let count = step.check(
            // SAFETY: a plain COM call on a live object.
            unsafe { devices.GetCount() },
            "Failed to get device count from device collection",
            "get device count from device collection",
        )?;

        for index in 0..count {
            let step = Step {
                logger: &self.logger,
                index: Some(("deviceIdx", index as i32)),
            };
            let device = step.check(
                // SAFETY: a plain COM call on a live object.
                unsafe { devices.Item(index) },
                "Failed to get device from device collection",
                format!("get device {index} from device collection"),
            )?;
            self.add_device(index, &device, &processes, sessions)?;
        }
        Ok(())
    }

    fn add_device(
        &self,
        index: u32,
        device: &IMMDevice,
        processes: &Processes,
        sessions: &mut Vec<Box<dyn Session>>,
    ) -> Result<()> {
        let step = Step {
            logger: &self.logger,
            index: Some(("deviceIdx", index as i32)),
        };
        let endpoint = step.check(
            device.cast::<IMMEndpoint>(),
            "Failed to query IMMEndpoint for device",
            format!("query device {index} IMMEndpoint"),
        )?;
        let properties = step.check(
            // SAFETY: a plain COM call on a live object.
            unsafe { device.OpenPropertyStore(STGM_READ) },
            "Failed to open property store for endpoint",
            format!("open endpoint {index} property store"),
        )?;
        // e.g. "headphones"
        let description = step
            .check(
                text_property(&properties, &PKEY_Device_DeviceDesc),
                "Failed to get description for device",
                format!("get device {index} description"),
            )?
            .to_lowercase();
        // e.g. "Headphones (Realtek Audio)", as in the volume popup of the taskbar
        let friendly_name = step.check(
            text_property(&properties, &PKEY_Device_FriendlyName),
            "Failed to get friendly name for device",
            format!("get device {index} friendly name"),
        )?;
        let data_flow = step.check(
            // SAFETY: a plain COM call on a live object.
            unsafe { endpoint.GetDataFlow() },
            "Failed to get data flow for endpoint",
            format!("get device {index} data flow"),
        )?;
        debug!(self.logger, "Enumerated device info",
            "deviceIdx" => index,
            "deviceDescription" => &description,
            "deviceFriendlyName" => &friendly_name,
            "dataFlow" => data_flow.0);

        if data_flow == eRender {
            step.check(
                self.add_processes(device, &friendly_name, processes, sessions),
                "Failed to enumerate and add process sessions for device",
                format!("enumerate and add device {index} process sessions"),
            )?;
        }
        sessions.push(Box::new(step.check(
            self.device_session(
                device,
                &friendly_name,
                &format!("device.{description}"),
                None,
            ),
            "Failed to get master session for device",
            format!("get device {index} master session"),
        )?));
        Ok(())
    }

    fn add_processes(
        &self,
        device: &IMMDevice,
        friendly_name: &str,
        processes: &Processes,
        sessions: &mut Vec<Box<dyn Session>>,
    ) -> Result<()> {
        debug!(self.logger, "Enumerating and adding process sessions for audio output device",
            "deviceFriendlyName" => friendly_name);

        let step = Step {
            logger: &self.logger,
            index: None,
        };
        let manager: IAudioSessionManager2 = step.check(
            // SAFETY: a plain COM call on a live object; this interface takes no parameters.
            unsafe { device.Activate(CLSCTX_ALL, None) },
            "Failed to activate endpoint as IAudioSessionManager2",
            "activate endpoint",
        )?;
        // SAFETY: a plain COM call on a live object.
        let controls = unsafe { manager.GetSessionEnumerator() }?;
        let count = step.check(
            // SAFETY: a plain COM call on a live object.
            unsafe { controls.GetCount() },
            "Failed to get session count from session enumerator",
            "get session count",
        )?;
        debug!(self.logger, "Got session count from session enumerator", "count" => count);

        for index in 0..count {
            let step = Step {
                logger: &self.logger,
                index: Some(("sessionIdx", index)),
            };
            let control = step.check(
                // SAFETY: a plain COM call on a live object.
                unsafe { controls.GetSession(index) },
                "Failed to get session from session enumerator",
                format!("get session {index} from enumerator"),
            )?;
            let control = step.check(
                control.cast::<IAudioSessionControl2>(),
                "Failed to query session's IAudioSessionControl2",
                format!("query session {index} IAudioSessionControl2"),
            )?;
            let pid = self.session_pid(index, &control)?;
            let volume = step.check(
                control.cast(),
                "Failed to query session's ISimpleAudioVolume",
                format!("query session {index} ISimpleAudioVolume"),
            )?;

            let com = self.com.clone();
            match ProcessSession::new(&self.session_logger, control, volume, pid, processes, com) {
                Some(session) => sessions.push(Box::new(session)),
                // Windows cleans these up by itself after a while
                None => debug!(self.logger,
                    "Process already exited, skipping session and releasing handles", "pid" => pid),
            }
        }
        Ok(())
    }

    /// 0 for the system sounds. For those and for UWP apps the call returns
    /// AUDCLNT_S_NO_CURRENT_PROCESS, which is a success code, together with the right pid.
    fn session_pid(&self, index: i32, control: &IAudioSessionControl2) -> Result<u32> {
        // SAFETY: a plain COM call on a live object.
        unsafe { control.GetProcessId() }.or_else(|error| {
            // SAFETY: as above.
            let is_system_sounds = unsafe { control.IsSystemSoundsSession() };
            if is_system_sounds == S_OK {
                return Ok(0);
            }
            warn!(self.logger, "Failed to query session's pid",
                "error" => &error,
                "isSystemSoundsError" => is_system_sounds.message(),
                "sessionIdx" => index);
            Err(error).with_context(|| format!("query session {index} pid"))
        })
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        debug!(self.logger, "Released WCA session finder instance");
    }
}

/// Empty if the device doesn't have this property.
fn text_property(properties: &IPropertyStore, key: &PROPERTYKEY) -> windows::core::Result<String> {
    // SAFETY: `key` is valid during the call. The returned value owns its string and frees it
    // when dropped; `to_string` makes a copy.
    Ok(unsafe { properties.GetValue(key) }?.to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// With a sound card present, also reports native faults, which otherwise end the test run
    /// without a word.
    pub fn live_tests_wanted() -> bool {
        let wanted = std::env::var("DEEJ_TEST_AUDIO").as_deref() == Ok("1");
        if wanted {
            crate::crash::install(false).unwrap();
        }
        wanted
    }

    #[test]
    fn backend_can_be_created_again_on_the_same_thread() {
        live_tests_wanted();
        for _ in 0..2 {
            drop(new_backend(&Logger::nop()).unwrap());
        }
    }

    /// CI machines usually have no audio device, where this has to fail without crashing.
    #[test]
    fn scan_works_or_fails_cleanly() {
        let mut backend = new_backend(&Logger::nop()).unwrap();
        for _ in 0..2 {
            match backend.get_all_sessions() {
                Ok(sessions) => {
                    assert_eq!(sessions[0].key(), "master");
                    for session in &sessions {
                        assert_eq!(session.key(), session.key().to_lowercase());
                        assert!((0.0..=1.0).contains(&session.volume()));
                    }
                }
                Err(error) => assert!(!format!("{error:#}").is_empty()),
            }
        }
    }

    /// Needs an output device, whose volume it changes. Set `DEEJ_TEST_AUDIO=1`.
    #[test]
    fn controls_the_default_device_live() {
        if !live_tests_wanted() {
            return;
        }
        let mut backend = new_backend(&Logger::nop()).unwrap();
        let sessions = backend.get_all_sessions().unwrap();
        let master = &sessions[0];
        let before = master.volume();
        for value in [0.25, 0.75, before] {
            master.set_volume(value).unwrap();
            assert!((master.volume() - value).abs() < 0.01);
        }
        // the default device is also there under its own name
        assert!(sessions.iter().any(|s| s.key().ends_with(')')));
    }

    #[test]
    fn sessions_may_outlive_the_backend() {
        let mut backend = new_backend(&Logger::nop()).unwrap();
        let sessions = backend.get_all_sessions().unwrap_or_default();
        drop(backend);
        for session in &sessions {
            session.volume();
        }
    }

    #[test]
    fn counts_default_device_changes() {
        let changes = Arc::new(AtomicU32::new(0));
        let client: IMMNotificationClient = DefaultDeviceCounter(changes.clone()).into();
        // SAFETY: calls our own implementation, which ignores its arguments.
        unsafe {
            client
                .OnDefaultDeviceChanged(eRender, eConsole, PCWSTR::null())
                .unwrap();
            client.OnDeviceAdded(PCWSTR::null()).unwrap();
        }
        assert_eq!(changes.load(Ordering::SeqCst), 1);
    }
}
