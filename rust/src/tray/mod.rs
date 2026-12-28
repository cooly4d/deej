//! Tray icon and menu.

use std::sync::mpsc;
use std::thread;

use anyhow::{Context, Result};

use crate::logger::Logger;

pub(crate) mod icon;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as platform;

pub use platform::Stopper;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    EditConfig,
    RescanSessions,
    Quit,
}

/// Shows the tray icon and blocks the calling (main) thread until `Stopper::stop` is called.
/// `on_ready` gets the stopper before this blocks. `on_event` must not run on the
/// thread that pumps the tray's messages, because it may block.
/// Failing to show the icon is logged and must not stop the app.
pub fn run(
    logger: &Logger,
    version: Option<&str>,
    on_event: Box<dyn Fn(TrayEvent) + Send>,
    on_ready: impl FnOnce(Stopper),
) -> Result<()> {
    platform::run(logger, version, on_event, on_ready)
}

/// Runs `on_event` on a thread of its own, fed by the returned sender.
fn spawn_event_worker(on_event: Box<dyn Fn(TrayEvent) + Send>) -> Result<mpsc::Sender<TrayEvent>> {
    let (sender, events) = mpsc::channel();
    thread::Builder::new()
        .name("tray-events".into())
        .spawn(move || events.into_iter().for_each(on_event))
        .context("start tray event thread")?;
    Ok(sender)
}
