//! Desktop notifications.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::logger::Logger;
use crate::tray::icon;
use crate::types::Notifier;
use crate::{debug, error, info};

/// Normally sending takes milliseconds, but neither D-Bus nor WinRT promises to ever answer,
/// and callers include the thread that moves the volume.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

pub struct ToastNotifier {
    logger: Logger,
}

impl ToastNotifier {
    pub fn new(logger: &Logger) -> Self {
        let logger = logger.named("notifier");
        debug!(logger, "Created toast notifier instance");
        Self { logger }
    }

    /// Notifications can only show an icon that is a file.
    fn unpack_icon(&self, path: &Path) {
        if path.is_file() {
            return;
        }
        debug!(self.logger, "Deej icon file missing, creating", "path" => path.display().to_string());
        match File::create(path) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(icon::LOGO) {
                    error!(self.logger, "Failed to write toast notification icon", "error" => &e);
                }
            }
            Err(e) => {
                error!(self.logger, "Failed to create toast notification icon", "error" => &e);
            }
        }
    }
}

impl Notifier for ToastNotifier {
    /// Returns once the system has taken the notification, so it also shows when deej exits next.
    fn notify(&self, title: &str, message: &str) {
        let icon = std::env::temp_dir().join("deej.ico");
        self.unpack_icon(&icon);

        info!(self.logger, "Sending toast notification", "title" => title, "message" => message);

        let (title, message) = (title.to_owned(), message.to_owned());
        let result = run_with_timeout(SEND_TIMEOUT, move || send(&title, &message, &icon));
        if let Err(e) = result {
            error!(self.logger, "Failed to send toast notification", "error" => &e);
        }
    }
}

/// Gives up waiting after `timeout`; `job` is then left running.
fn run_with_timeout(
    timeout: Duration,
    job: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<()> {
    let (sender, result) = mpsc::channel();
    thread::Builder::new()
        .name("notification".into())
        .spawn(move || sender.send(job()))
        .context("start notification thread")?;
    result.recv_timeout(timeout).unwrap_or_else(|e| match e {
        RecvTimeoutError::Timeout => anyhow::bail!("timed out"),
        RecvTimeoutError::Disconnected => anyhow::bail!("notification thread died"),
    })
}

/// Shows up as coming from PowerShell: an id of our own would need a Start menu shortcut.
#[cfg(windows)]
fn send(title: &str, message: &str, icon: &Path) -> Result<()> {
    use tauri_winrt_notification::{Duration, IconCrop, Sound, Toast};

    Toast::new(Toast::POWERSHELL_APP_ID)
        .icon(icon, IconCrop::Square, "")
        .title(title)
        .text1(message)
        .sound(Some(Sound::Default))
        .duration(Duration::Short)
        .show()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn send(title: &str, message: &str, icon: &Path) -> Result<()> {
    let sent = notify_rust::Notification::new()
        .appname("deej")
        .summary(title)
        .body(message)
        .icon(&icon.to_string_lossy())
        .show();
    let Err(dbus_error) = sent else { return Ok(()) };

    notify_send(title, message, icon).with_context(|| dbus_error.to_string())
}

#[cfg(target_os = "linux")]
fn notify_send(title: &str, message: &str, icon: &Path) -> Result<()> {
    let status = std::process::Command::new("notify-send")
        .arg("-i")
        .arg(icon)
        .args(["--", title, message])
        .status()
        .context("run notify-send")?;
    anyhow::ensure!(status.success(), "notify-send failed: {status}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stuck_send_does_not_hang_the_caller() {
        let stuck = || {
            thread::sleep(Duration::from_secs(600));
            Ok(())
        };
        let error = run_with_timeout(Duration::from_millis(20), stuck).unwrap_err();
        assert_eq!(error.to_string(), "timed out");
        assert!(run_with_timeout(Duration::from_secs(60), || Ok(())).is_ok());
    }
}
