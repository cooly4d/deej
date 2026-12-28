use std::sync::Arc;

use anyhow::{Context, Result};
use tray_icon::menu::{self, IconMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, GetSystemMetrics, KillTimer, PeekMessageW, PostThreadMessageW,
    SetTimer, TranslateMessage, MSG, PM_NOREMOVE, SM_CXSMICON, WM_CLOSE, WM_QUIT, WM_TIMER,
    WM_USER,
};

use super::icon::{decode_ico, Image, EDIT_CONFIG, LOGO, REFRESH_SESSIONS};
use super::TrayEvent;
use crate::logger::Logger;
use crate::{debug, warn};

const EDIT_CONFIG_ID: &str = "edit-config";
const RESCAN_ID: &str = "rescan-sessions";
const QUIT_ID: &str = "quit";

const RETRY_INTERVAL_MS: u32 = 3000;

/// Ends `run` from any thread. Safe to call more than once.
#[derive(Clone)]
pub struct Stopper {
    thread_id: u32,
}

impl Stopper {
    pub fn stop(&self) {
        // An open menu runs its own message loop, which passes WM_QUIT on to ours
        // but would swallow any other thread message.
        // SAFETY: no preconditions. Fails only when the thread is gone.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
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

    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        let event = match event.id.as_ref() {
            EDIT_CONFIG_ID => TrayEvent::EditConfig,
            RESCAN_ID => TrayEvent::RescanSessions,
            QUIT_ID => TrayEvent::Quit,
            _ => return,
        };
        let _ = events.send(event);
    })));
    // Without a handler, every mouse move over the icon would pile up in a channel.
    TrayIconEvent::set_event_handler(Some(|_| {}));

    let mut msg = MSG::default();
    // Creates this thread's message queue, so that an early stop isn't lost.
    // SAFETY: `msg` is valid for writes.
    let _ = unsafe { PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE) };

    debug!(logger, "Running in tray");
    // SAFETY: no preconditions.
    on_ready(Stopper {
        thread_id: unsafe { GetCurrentThreadId() },
    });

    let mut retry_timer = 0;
    let mut tray = match show_icon(version) {
        Ok(tray) => {
            debug!(logger, "Tray instance ready");
            Some(tray)
        }
        Err(e) => {
            // Normal when starting at logon, before the taskbar exists.
            warn!(logger, "Failed to show tray icon, will keep trying", "error" => &e);
            // SAFETY: a timer without a window or callback only posts WM_TIMER to this thread.
            retry_timer = unsafe { SetTimer(None, 0, RETRY_INTERVAL_MS, None) };
            None
        }
    };

    // SAFETY: `msg` is valid for writes. Returns 0 for WM_QUIT.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        if msg.message == WM_TIMER && msg.hwnd.is_invalid() && msg.wParam.0 == retry_timer {
            if let Ok(icon) = show_icon(version) {
                debug!(logger, "Tray instance ready");
                tray = Some(icon);
                // SAFETY: `retry_timer` belongs to this thread.
                let _ = unsafe { KillTimer(None, retry_timer) };
            }
            continue;
        }
        // Would destroy the crate's hidden window and leave the app running without an icon.
        // Session end needs nothing special: the default handler agrees and Windows ends the process.
        if msg.message == WM_CLOSE {
            continue;
        }
        // SAFETY: `msg` was filled in by GetMessageW.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Removes the icon from the notification area.
    drop(tray);
    debug!(logger, "Tray exited");
    Ok(())
}

/// The crate puts the icon back by itself when Explorer restarts (`TaskbarCreated`).
fn show_icon(version: Option<&str>) -> Result<TrayIcon> {
    let menu = Menu::new();
    menu.append(&IconMenuItem::with_id(
        EDIT_CONFIG_ID,
        "Edit configuration",
        true,
        menu_icon(EDIT_CONFIG),
        None,
    ))?;
    menu.append(&IconMenuItem::with_id(
        RESCAN_ID,
        "Re-scan audio sessions",
        true,
        menu_icon(REFRESH_SESSIONS),
        None,
    ))?;
    if let Some(version) = version {
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&MenuItem::new(version, false, None))?;
    }
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&MenuItem::with_id(QUIT_ID, "Quit", true, None))?;

    let logo = logo().context("decode tray icon")?;
    let tray = TrayIconBuilder::new()
        .with_icon(Icon::from_rgba(logo.rgba, logo.width, logo.height)?)
        .with_tooltip("deej")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .build()
        .context("create tray icon")?;
    // `build` doesn't report that the shell refused the icon, but changing it then fails.
    tray.set_tooltip(Some("deej")).context("add tray icon")?;
    Ok(tray)
}

/// The smallest logo that needs no enlarging at the current display scale.
fn logo() -> Option<Image> {
    // SAFETY: no preconditions.
    let wanted = unsafe { GetSystemMetrics(SM_CXSMICON) } as u32;
    decode_ico(LOGO)
        .into_iter()
        .filter(|i| i.width >= wanted)
        .min_by_key(|i| i.width)
}

fn menu_icon(ico: &[u8]) -> Option<menu::Icon> {
    let image = decode_ico(ico).into_iter().next()?;
    menu::Icon::from_rgba(image.rgba, image.width, image.height).ok()
}
