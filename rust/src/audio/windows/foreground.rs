//! Finds the processes behind the foreground window, for `deej.current`.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetForegroundWindow, GetWindowThreadProcessId,
};

use super::processes;

/// A moving slider asks many times per second; answer from the last result for this long.
const COOLDOWN: Duration = Duration::from_millis(350);

pub struct ForegroundWindow {
    last_lookup: Instant,
    last_result: Vec<String>,
}

impl ForegroundWindow {
    pub fn new() -> Self {
        Self {
            last_lookup: Instant::now(),
            last_result: Vec::new(),
        }
    }

    /// UWP apps are drawn inside a window owned by ApplicationFrameHost.exe, and Steam or the
    /// League client also play audio from a different process than the one owning the window.
    /// So this returns the owner of the foreground window plus every other process that has a
    /// child window in it.
    pub fn process_names(&mut self) -> Result<Vec<String>> {
        if self.last_lookup.elapsed() < COOLDOWN {
            return Ok(self.last_result.clone());
        }
        self.last_lookup = Instant::now();

        // SAFETY: no preconditions. The window may be null or disappear at any time, which the
        // calls below allow.
        let window = unsafe { GetForegroundWindow() };
        let owner = window_pid(window);
        if owner == 0 {
            return Ok(Vec::new());
        }

        let pids = window_pids(window, owner);
        let mut processes =
            processes::snapshot().with_context(|| format!("get parent process for pid {owner}"))?;
        // processes that exited in the meantime are left out
        self.last_result = pids
            .iter()
            .filter_map(|pid| processes.remove(pid))
            .map(|p| p.name)
            .collect();
        Ok(self.last_result.clone())
    }
}

/// 0 if the window doesn't exist.
fn window_pid(window: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: `pid` is writable; an invalid window makes the call fail and leaves it alone.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

/// The owner followed by the other processes with child windows, each once.
fn window_pids(window: HWND, owner: u32) -> Vec<u32> {
    /// Nothing in here can panic. If it did, `extern "system"` ends the process instead of
    /// unwinding into Windows.
    unsafe extern "system" fn add_child(child: HWND, pids: LPARAM) -> BOOL {
        // SAFETY: `pids` is the vector below, which nothing else touches during the enumeration.
        let pids = unsafe { &mut *(pids.0 as *mut Vec<u32>) };
        let pid = window_pid(child);
        if !pids.contains(&pid) {
            pids.push(pid);
        }
        true.into() // keep iterating
    }

    let mut pids = vec![owner];
    // SAFETY: the callback only runs during this call, while `pids` is alive. The return value
    // has no meaning for this function.
    let _ = unsafe {
        EnumChildWindows(
            Some(window),
            Some(add_child),
            LPARAM(&raw mut pids as isize),
        )
    };
    pids
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

    use super::*;

    #[test]
    fn answers_from_the_cache_during_the_cooldown() {
        crate::audio::windows::tests::live_tests_wanted();
        let mut foreground = ForegroundWindow::new();
        assert!(foreground.process_names().unwrap().is_empty());

        // whether there is a foreground window depends on the machine
        std::thread::sleep(COOLDOWN);
        let names = foreground.process_names().unwrap();
        assert_eq!(foreground.process_names().unwrap(), names);
    }

    #[test]
    fn lists_each_child_window_process_once() {
        // SAFETY: no preconditions.
        let desktop = unsafe { GetDesktopWindow() };
        let mut pids = window_pids(desktop, window_pid(desktop));
        let count = pids.len();
        pids.sort_unstable();
        pids.dedup();
        assert_eq!(pids.len(), count);
    }
}
