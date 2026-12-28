//! The two kinds of audio sessions: one per process, and one per device.

use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use windows::core::GUID;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    AudioSessionStateExpired, IAudioSessionControl2, ISimpleAudioVolume,
};

use super::processes::{webview_host, Processes};
use super::Com;
use crate::logger::Logger;
use crate::types::Session;
use crate::{debug, warn};

/// Sent along with volume changes so that other audio clients can tell who made them.
/// Just a random GUID.
const EVENT_CONTEXT: GUID = GUID::from_u128(0x1ec920a1_7db8_44ba_9779_e5d28ed9f330);

const REFRESH_SESSIONS: &str = "Trigger session refresh";

/// Tells whether the default device changed since this value was made.
#[derive(Clone)]
pub struct DefaultDeviceVersion {
    counter: Arc<AtomicU32>,
    seen: u32,
}

impl DefaultDeviceVersion {
    pub fn current(counter: &Arc<AtomicU32>) -> Self {
        Self {
            counter: counter.clone(),
            seen: counter.load(Ordering::SeqCst),
        }
    }

    fn is_outdated(&self) -> bool {
        self.counter.load(Ordering::SeqCst) != self.seen
    }
}

/// The audio of one process on one output device.
pub struct ProcessSession {
    logger: Logger,
    key: String,
    description: String,
    control: IAudioSessionControl2,
    volume: ISimpleAudioVolume,
    /// Last, so that it outlives the COM objects above.
    _com: Rc<Com>,
}

impl ProcessSession {
    /// `None` if the process has already exited.
    pub fn new(
        logger: &Logger,
        control: IAudioSessionControl2,
        volume: ISimpleAudioVolume,
        pid: u32,
        processes: &Processes,
        com: Rc<Com>,
    ) -> Option<Self> {
        let (name, description) = if pid == 0 {
            ("system", "system sounds".to_owned())
        } else if let Some(process) = processes.get(&pid) {
            // embedded WebView2 processes (e.g. of Tauri apps) count as their host application
            match webview_host(pid, processes) {
                Some(host) => (host, format!("{host} via msedgewebview2.exe (pid {pid})")),
                None => (&*process.name, format!("{} (pid {pid})", process.name)),
            }
        } else {
            debug!(logger, "Process already exited, not creating audio session", "pid" => pid);
            return None;
        };

        let key = name.to_lowercase();
        // a self-identifying name, e.g. deej.sessions.chrome
        let logger = logger.named(key.strip_suffix(".exe").unwrap_or(&key));
        let session = Self {
            logger,
            key,
            description,
            control,
            volume,
            _com: com,
        };
        log_created(&session.logger, &session);
        Some(session)
    }
}

impl Session for ProcessSession {
    fn key(&self) -> &str {
        &self.key
    }

    fn volume(&self) -> f32 {
        // SAFETY: a plain COM call on a live object.
        volume_or_zero(&self.logger, unsafe { self.volume.GetMasterVolume() })
    }

    fn set_volume(&self, value: f32) -> Result<()> {
        // SAFETY: the event context is a constant, valid during the call.
        if let Err(error) = unsafe { self.volume.SetMasterVolume(value, &EVENT_CONTEXT) } {
            warn!(self.logger, "Failed to set session volume", "error" => &error);
            return Err(error).context("adjust session volume");
        }

        // expired sessions accept volume changes without an error, so check for them every time
        // SAFETY: a plain COM call on a live object.
        let state = match unsafe { self.control.GetState() } {
            Ok(state) => state,
            Err(error) => {
                warn!(self.logger, "Failed to get session state while setting volume", "error" => &error);
                return Err(error).context("get session state");
            }
        };
        if state == AudioSessionStateExpired {
            warn!(
                self.logger,
                "Audio session expired, triggering session refresh"
            );
            bail!(REFRESH_SESSIONS);
        }

        debug!(self.logger, "Adjusting session volume", "to" => value);
        Ok(())
    }

    fn description(&self) -> &str {
        &self.description
    }
}

impl Drop for ProcessSession {
    fn drop(&mut self) {
        debug!(self.logger, "Releasing audio session");
    }
}

/// The main volume of a device.
pub struct DeviceSession {
    logger: Logger,
    key: String,
    description: String,
    volume: IAudioEndpointVolume,
    /// Only for `master` and `mic`, which follow the default device.
    default_device: Option<DefaultDeviceVersion>,
    /// Last, so that it outlives the COM object above.
    _com: Rc<Com>,
}

impl DeviceSession {
    /// `logger` should already carry the session's name.
    pub fn new(
        logger: Logger,
        volume: IAudioEndpointVolume,
        name: &str,
        default_device: Option<DefaultDeviceVersion>,
        com: Rc<Com>,
    ) -> Self {
        let session = Self {
            logger,
            key: name.to_lowercase(),
            description: name.to_owned(),
            volume,
            default_device,
            _com: com,
        };
        log_created(&session.logger, &session);
        session
    }
}

impl Session for DeviceSession {
    fn key(&self) -> &str {
        &self.key
    }

    fn volume(&self) -> f32 {
        // SAFETY: a plain COM call on a live object.
        volume_or_zero(&self.logger, unsafe {
            self.volume.GetMasterVolumeLevelScalar()
        })
    }

    fn set_volume(&self, value: f32) -> Result<()> {
        if self
            .default_device
            .as_ref()
            .is_some_and(DefaultDeviceVersion::is_outdated)
        {
            warn!(
                self.logger,
                "Session expired because default device has changed, triggering session refresh"
            );
            bail!(REFRESH_SESSIONS);
        }

        // SAFETY: the event context is a constant, valid during the call.
        if let Err(error) = unsafe {
            self.volume
                .SetMasterVolumeLevelScalar(value, &EVENT_CONTEXT)
        } {
            warn!(self.logger, "Failed to set session volume", "error" => &error, "volume" => value);
            return Err(error).context("adjust session volume");
        }

        debug!(self.logger, "Adjusting session volume", "to" => value);
        Ok(())
    }

    fn description(&self) -> &str {
        &self.description
    }
}

impl Drop for DeviceSession {
    fn drop(&mut self) {
        debug!(self.logger, "Releasing audio session");
    }
}

fn volume_or_zero(logger: &Logger, volume: windows::core::Result<f32>) -> f32 {
    volume.unwrap_or_else(|error| {
        warn!(logger, "Failed to get session volume", "error" => &error);
        0.0
    })
}

fn log_created(logger: &Logger, session: &dyn Session) {
    debug!(
        logger,
        "Created audio session instance",
        "session" => format_args!("<session: {}, vol: {:.2}>", session.description(), session.volume())
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_a_default_device_change() {
        let counter = Arc::new(AtomicU32::new(u32::MAX));
        let version = DefaultDeviceVersion::current(&counter);
        assert!(!version.is_outdated());
        counter.fetch_add(1, Ordering::SeqCst);
        assert!(version.is_outdated());
        assert!(!DefaultDeviceVersion::current(&counter).is_outdated());
    }
}
