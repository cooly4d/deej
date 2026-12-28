//! Process names, from a snapshot of the whole process table.

use std::collections::HashMap;

use windows::core::{Owned, Result};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

const WEBVIEW_EXECUTABLE: &str = "msedgewebview2.exe";

pub struct Process {
    pub parent: u32,
    /// Executable file name, e.g. `chrome.exe`.
    pub name: String,
}

/// By process id.
pub type Processes = HashMap<u32, Process>;

/// Windows can only list all processes at once, so callers should share one snapshot
/// between all their lookups.
pub fn snapshot() -> Result<Processes> {
    // SAFETY: the returned handle is valid and ours to close, exactly once.
    let handle = unsafe { Owned::new(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut processes = Processes::new();

    // SAFETY: the handle is open, and `entry` is writable with its size filled in.
    unsafe { Process32FirstW(*handle, &mut entry)? };
    loop {
        let name = &entry.szExeFile;
        let length = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        processes.insert(
            entry.th32ProcessID,
            Process {
                parent: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(&name[..length]),
            },
        );
        // SAFETY: as above.
        if unsafe { Process32NextW(*handle, &mut entry) }.is_err() {
            return Ok(processes);
        }
    }
}

/// Walks up the parents of a WebView2 audio process to find the application it belongs to
/// (e.g. `Cider.exe`). `None` if `pid` isn't a WebView2 process or its host is gone.
pub fn webview_host(pid: u32, processes: &Processes) -> Option<&str> {
    let is_webview = |name: &str| name.eq_ignore_ascii_case(WEBVIEW_EXECUTABLE);

    let mut pid = pid;
    let mut process = processes.get(&pid).filter(|p| is_webview(&p.name))?;
    for _ in 0..6 {
        if process.parent == 0 || process.parent == pid {
            return None;
        }
        pid = process.parent;
        process = processes.get(&pid)?;
        let name = process.name.trim();
        if !name.is_empty() && !is_webview(name) {
            return Some(name);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webview_sessions_belong_to_their_host() {
        let process = |parent, name: &str| Process {
            parent,
            name: name.to_owned(),
        };
        let mut processes = Processes::from([
            (1, process(0, "Cider.exe")),
            (2, process(1, "msedgewebview2.exe")),
            (3, process(2, "MSedgeWebView2.exe")),
        ]);
        assert_eq!(webview_host(3, &processes), Some("Cider.exe"));
        assert_eq!(webview_host(1, &processes), None);

        processes.remove(&1);
        assert_eq!(webview_host(3, &processes), None);
    }

    #[test]
    fn snapshot_lists_this_process() {
        let path = std::env::current_exe().unwrap();
        let processes = snapshot().unwrap();
        assert_eq!(
            processes[&std::process::id()].name,
            path.file_name().unwrap().to_str().unwrap()
        );
    }
}
