//! A StatusNotifierItem on the session bus. Needs no GTK.

use std::sync::mpsc;

use anyhow::Result;
use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};

use super::{icon, TrayEvent};
use crate::logger::Logger;
use crate::{debug, warn};

/// Ends `run` from any thread. Safe to call more than once.
#[derive(Clone)]
pub struct Stopper {
    sender: mpsc::Sender<()>,
}

impl Stopper {
    pub fn stop(&self) {
        // Fails only when `run` has already returned.
        let _ = self.sender.send(());
    }
}

pub fn run(
    logger: &Logger,
    version: Option<&str>,
    on_event: Box<dyn Fn(TrayEvent) + Send>,
    on_ready: impl FnOnce(Stopper),
) -> Result<()> {
    let logger = logger.named("tray");
    let events = super::spawn_event_worker(on_event)?;
    let (sender, stopped) = mpsc::channel();

    debug!(logger, "Running in tray");
    on_ready(Stopper { sender });

    let tray = DeejTray {
        logger: logger.clone(),
        version: version.map(str::to_owned),
        events,
    };
    // Without a tray host (yet), ksni keeps waiting for one and `tray_unavailable` is called.
    let handle = match tray.assume_sni_available(true).spawn() {
        Ok(handle) => {
            debug!(logger, "Tray instance ready");
            Some(handle)
        }
        Err(e) => {
            warn!(logger, "Failed to create tray icon, running without it", "error" => e.to_string());
            None
        }
    };

    let _ = stopped.recv();
    if let Some(handle) = handle {
        // Not waited for: the icon also goes away with the process, and a stuck bus must not delay that.
        handle.shutdown();
    }
    debug!(logger, "Tray exited");
    Ok(())
}

struct DeejTray {
    logger: Logger,
    version: Option<String>,
    events: mpsc::Sender<TrayEvent>,
}

impl ksni::Tray for DeejTray {
    // Like libappindicator, which has nothing but the menu.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "deej".into()
    }

    fn title(&self) -> String {
        "deej".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        icon::decode_ico(icon::LOGO)
            .into_iter()
            // Enough for any panel; the larger ones would only bloat the D-Bus messages.
            .filter(|image| image.width <= 64)
            .map(|image| {
                let mut data = image.rgba;
                for pixel in data.as_chunks_mut::<4>().0 {
                    pixel.rotate_right(1); // to ARGB
                }
                ksni::Icon {
                    width: image.width as i32,
                    height: image.height as i32,
                    data,
                }
            })
            .collect()
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let item = |label: &str, event| {
            MenuItem::Standard(StandardItem {
                label: label.into(),
                activate: Box::new(move |tray: &mut Self, _| {
                    let _ = tray.events.send(event);
                }),
                ..Default::default()
            })
        };

        let mut menu = vec![
            item("Edit configuration", TrayEvent::EditConfig),
            item("Re-scan audio sessions", TrayEvent::RescanSessions),
        ];
        if let Some(version) = &self.version {
            menu.push(MenuItem::Separator);
            menu.push(MenuItem::Standard(StandardItem {
                // A single underscore would mark an access key.
                label: version.replace('_', "__"),
                enabled: false,
                ..Default::default()
            }));
        }
        menu.push(MenuItem::Separator);
        menu.push(item("Quit", TrayEvent::Quit));
        menu
    }

    fn tray_unavailable(&self, reason: ksni::Error) -> bool {
        warn!(self.logger, "Tray icon can't be shown for now", "error" => reason.to_string());
        true
    }

    fn tray_available(&self) {
        debug!(self.logger, "Tray icon can be shown again");
    }
}
