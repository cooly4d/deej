//! Optional Windows watchdog. Lives beside `deej.exe` and `start-deej.ps1`, waits on the running deej
//! process, logs its exit code to `logs/watchdog.log` and has the launcher bring it back.
//! A tray Quit pauses it through `.deej-paused`.

#![cfg_attr(not(test), windows_subsystem = "windows")]

#[cfg(any(windows, test))]
use std::{fs, io, io::Write, path::Path};

#[cfg(windows)]
use windows::{
    core::{Owned, HSTRING, PCWSTR, PWSTR},
    Win32::Foundation::{GetLastError, HANDLE, WAIT_OBJECT_0, WIN32_ERROR},
    Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    },
    Win32::System::SystemInformation::GetLocalTime,
    Win32::System::Threading::{
        CreateProcessW, GetExitCodeProcess, GetProcessId, OpenProcess, QueryFullProcessImageNameW,
        WaitForSingleObject, CREATE_NO_WINDOW, INFINITE, PROCESS_INFORMATION, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, STARTUPINFOW,
    },
};

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("deej-watchdog only works on Windows");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    // The launcher, the logs and the pause marker are all found relative to the install directory.
    let exe = std::env::current_exe().ok();
    let Some(dir) = exe.as_deref().and_then(Path::parent) else {
        return std::process::ExitCode::FAILURE;
    };
    if std::env::set_current_dir(dir).is_err() {
        return std::process::ExitCode::FAILURE;
    }
    // Neither our log nor the launcher's stderr redirection can work without it.
    let _ = fs::create_dir_all("logs");
    watch(&dir.join("deej.exe"))
}

#[cfg(windows)]
fn watch(target: &Path) -> ! {
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    let mut paused = false;
    let mut next_launch = Instant::now();
    loop {
        if Path::new(".deej-paused").exists() {
            if !paused {
                record("paused by tray Quit", 0, 0);
            }
            paused = true;
            sleep(Duration::from_secs(30));
            continue;
        }
        paused = false;

        let Some(process) = find_process(target) else {
            let now = Instant::now();
            if now < next_launch {
                sleep(next_launch - now);
                continue;
            }
            record("requesting Ensure", 0, 0);
            next_launch = now + Duration::from_secs(30);
            ensure();
            sleep(Duration::from_millis(500));
            continue;
        };

        // SAFETY: `process` is an open process handle with query access.
        let pid = unsafe { GetProcessId(*process) };
        record("monitoring", pid, 0);
        match wait_for_exit(*process) {
            Ok(code) => record("exited", pid, code),
            Err(error) => record("wait failed", pid, error.0),
        }
        drop(process);
        sleep(Duration::from_secs(2));
    }
}

/// Only takes a process snapshot when looking for something to attach to, never while waiting.
#[cfg(windows)]
fn find_process(target: &Path) -> Option<Owned<HANDLE>> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};

    let name = target.file_name()?;
    // SAFETY: the snapshot was just created and nothing else owns it.
    let snapshot = unsafe { Owned::new(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: the snapshot handle is open and `entry` is a writable struct with its size filled in.
    let mut found = unsafe { Process32FirstW(*snapshot, &mut entry) };
    while found.is_ok() {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        if OsString::from_wide(&entry.szExeFile[..len]).eq_ignore_ascii_case(name) {
            let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
            // SAFETY: no pointers involved. The returned handle is owned by us alone.
            let process = unsafe {
                OpenProcess(access, false, entry.th32ProcessID).map(|handle| Owned::new(handle))
            };
            if let Ok(process) = process {
                if image_path(*process).is_some_and(|path| path.eq_ignore_ascii_case(target)) {
                    return Some(process);
                }
            }
        }
        // SAFETY: as for Process32FirstW.
        found = unsafe { Process32NextW(*snapshot, &mut entry) };
    }
    None
}

#[cfg(windows)]
fn image_path(process: HANDLE) -> Option<std::ffi::OsString> {
    use std::os::windows::ffi::OsStringExt;

    // The longest path Windows supports.
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    // SAFETY: `path` is writable for `len` characters and outlives the call.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    Some(std::ffi::OsString::from_wide(&path[..len as usize]))
}

#[cfg(windows)]
fn wait_for_exit(process: HANDLE) -> Result<u32, WIN32_ERROR> {
    let mut code = 0;
    // SAFETY: the handle is open with synchronize and query access; `code` is writable.
    unsafe {
        if WaitForSingleObject(process, INFINITE) != WAIT_OBJECT_0 {
            return Err(GetLastError());
        }
        GetExitCodeProcess(process, &mut code).map_err(|e| win32_error(&e))?;
    }
    Ok(code)
}

/// Runs the launcher, which handles its own mutex, port readiness and log rotation.
#[cfg(windows)]
fn ensure() {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let powershell = Path::new(&root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    // CreateProcessW wants a writable buffer.
    let mut command: Vec<u16> =
        "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass \
                                 -File .\\start-deej.ps1 -Mode Ensure\0"
            .encode_utf16()
            .collect();
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: every pointer refers to a live local, and both strings are null-terminated.
    let started = unsafe {
        CreateProcessW(
            &HSTRING::from(powershell.as_path()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR::null(),
            &startup,
            &mut info,
        )
    };
    if let Err(e) = started {
        record("launcher failed", 0, win32_error(&e).0);
        return;
    }
    // SAFETY: CreateProcessW succeeded, so both handles are open and ours to close.
    unsafe {
        let (_thread, process) = (Owned::new(info.hThread), Owned::new(info.hProcess));
        WaitForSingleObject(*process, 25_000);
    }
}

#[cfg(windows)]
fn win32_error(error: &windows::core::Error) -> WIN32_ERROR {
    WIN32_ERROR::from_error(error).unwrap_or_default()
}

/// There is nobody to tell if logging fails.
#[cfg(windows)]
fn record(message: &str, pid: u32, code: u32) {
    // SAFETY: no preconditions.
    let t = unsafe { GetLocalTime() };
    let time = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    let _ = append(
        Path::new(r"logs\watchdog.log"),
        &format_line(&time, message, pid, code),
    );
}

#[cfg(any(windows, test))]
fn format_line(time: &str, message: &str, pid: u32, code: u32) -> String {
    format!("{time} {message} pid={pid} code=0x{code:08X}\r\n")
}

/// Keeps one previous log once the current one is over 1 MiB.
#[cfg(any(windows, test))]
fn append(path: &Path, line: &str) -> io::Result<()> {
    if fs::metadata(path).is_ok_and(|info| info.len() > 1024 * 1024) {
        let _ = fs::rename(path, path.with_extension("log.previous"));
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_format() {
        assert_eq!(
            format_line("2025-01-02 03:04:05", "exited", 1234, 0xC0000005),
            "2025-01-02 03:04:05 exited pid=1234 code=0xC0000005\r\n"
        );
        assert_eq!(
            format_line("T", "monitoring", 7, 2),
            "T monitoring pid=7 code=0x00000002\r\n"
        );
    }

    #[test]
    fn rotates_only_above_one_mebibyte() {
        let dir = std::env::temp_dir().join(format!("deej-watchdog-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("watchdog.log");
        let previous = dir.join("watchdog.log.previous");

        fs::write(&log, vec![b'x'; 1024 * 1024 - 1]).unwrap();
        append(&log, "a").unwrap();
        append(&log, "b").unwrap();
        assert!(!previous.exists());

        append(&log, "c").unwrap();
        assert_eq!(fs::read(&log).unwrap(), b"c");
        assert_eq!(fs::metadata(&previous).unwrap().len(), 1024 * 1024 + 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn finds_a_process_by_its_full_path() {
        let exe = std::env::current_exe().unwrap();
        let process = find_process(&exe).unwrap();
        // SAFETY: the handle is open with query access.
        assert_eq!(unsafe { GetProcessId(*process) }, std::process::id());

        let elsewhere = Path::new(r"C:\elsewhere").join(exe.file_name().unwrap());
        assert!(find_process(&elsewhere).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn reports_the_exit_code() {
        use std::os::windows::io::AsRawHandle;

        let child = std::process::Command::new("cmd")
            .args(["/C", "exit 3"])
            .spawn()
            .unwrap();
        assert_eq!(wait_for_exit(HANDLE(child.as_raw_handle())), Ok(3));
    }
}
