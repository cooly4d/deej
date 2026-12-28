//! Types and traits shared between modules.

use anyhow::Result;

/// A single slider move read from the board.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SliderMoveEvent {
    pub slider_id: usize,
    /// Between 0.0 and 1.0, two decimals of precision.
    pub percent_value: f32,
}

/// A single addressable audio session. Dropping it releases its handles.
/// Not `Send`: sessions live and die on the mixer thread.
pub trait Session {
    /// Lowercase target name: a process name, `master`, `mic`, `system` or a device's full name.
    fn key(&self) -> &str;
    /// Current volume, or 0.0 or NaN (after logging a warning) when it can't be read.
    fn volume(&self) -> f32;
    /// Any error makes the mixer re-acquire all sessions.
    fn set_volume(&self, value: f32) -> Result<()>;
    /// For logs, e.g. `chrome.exe (pid 12)`.
    fn description(&self) -> &str;
}

/// Result of asking for a new default output device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSwitch {
    /// False when the device already was the default.
    pub changed: bool,
    /// The device's full name as the system reports it.
    pub device_name: String,
}

/// Everything the mixer needs from the operating system's audio side.
/// Created, used and dropped on the mixer thread only.
pub trait AudioBackend {
    fn get_all_sessions(&mut self) -> Result<Vec<Box<dyn Session>>>;
    fn set_default_output(&mut self, device_name: &str) -> Result<OutputSwitch>;
    /// Process names behind the foreground window (`deej.current`), in any letter case.
    fn current_window_process_names(&mut self) -> Result<Vec<String>>;
}

/// Sends desktop notifications. Failures are logged, never returned.
pub trait Notifier: Send + Sync {
    fn notify(&self, title: &str, message: &str);
}
