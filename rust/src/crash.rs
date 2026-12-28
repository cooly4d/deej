//! Crash log. Any panic, on any thread, ends the process.
//!
//! Nothing here touches the logger: the crashing thread may be holding its lock.

use std::backtrace::Backtrace;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::logger::{timestamp, LOG_DIRECTORY};

const CRASH_LOG_FILENAME: &str = "deej-crash.log";
const MAX_LOG_SIZE: u64 = 1 << 20;
/// The code Go programs exit with after a panic.
const EXIT_CODE: u8 = 2;

/// Opened at startup, so that a crash has as little left to do as possible.
static CRASH_LOG: OnceLock<File> = OnceLock::new();
static REPORTING: AtomicBool = AtomicBool::new(false);

/// Always call this first. Prints the panic to stderr and, when `to_file` is set (release builds),
/// appends it to `logs/deej-crash.log`; then exits with code 2 like a Go panic.
///
/// An error only means that there is no log file; crashes still end the process.
pub fn install(to_file: bool) -> Result<()> {
    std::panic::set_hook(Box::new(on_panic));
    #[cfg(windows)]
    windows::install();

    if to_file {
        let file = open_log(Path::new(LOG_DIRECTORY))?;
        let _ = CRASH_LOG.set(file);
    }
    Ok(())
}

/// Keeps the last report across restarts. Rotates only large logs.
fn open_log(dir: &Path) -> Result<File> {
    std::fs::create_dir_all(dir).context("create log directory")?;
    let path = dir.join(CRASH_LOG_FILENAME);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= MAX_LOG_SIZE) {
        let mut previous = PathBuf::from(&path).into_os_string();
        previous.push(".previous");
        std::fs::rename(&path, previous).context("rotate crash log")?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .context("open crash log")
}

fn on_panic(info: &PanicHookInfo) {
    begin_report();
    log_to_file(format!("{}\n", timestamp()).as_bytes());

    let message = info.payload_as_str().unwrap_or("(no message)");
    let thread = thread::current();
    let thread = thread.name().unwrap_or("<unnamed>");
    let location = info.location().map(ToString::to_string).unwrap_or_default();
    // Written before the backtrace, which is the part most likely to go wrong.
    report(format!("panic: {message}\n\nthread '{thread}' at {location}:\n").as_bytes());
    report_backtrace();
    end_process();
}

/// Only the first crash is reported. Others wait for it to finish, though not forever:
/// this may be the reporting thread itself, crashing again.
fn begin_report() {
    if REPORTING.swap(true, Ordering::SeqCst) {
        thread::sleep(Duration::from_secs(5));
        end_process();
    }
}

/// Includes addresses, which are all there is in a Windows build without its symbol file.
fn report_backtrace() {
    #[cfg(windows)]
    report(format!("deej is loaded at {:p}\n", windows::image_base()).as_bytes());
    report(format!("{:#}\n", Backtrace::force_capture()).as_bytes());
}

fn report(text: &[u8]) {
    // The file first: writing to a stderr that nobody reads could block.
    log_to_file(text);
    let _ = std::io::stderr().write_all(text);
}

fn log_to_file(text: &[u8]) {
    if let Some(mut file) = CRASH_LOG.get() {
        let _ = file.write_all(text);
    }
}

/// Ends the process on the spot. Destructors and exit handlers could wait for a lock
/// that the crashed thread holds.
fn end_process() -> ! {
    #[cfg(unix)]
    // SAFETY: no preconditions.
    unsafe {
        libc::_exit(EXIT_CODE.into())
    }
    #[cfg(windows)]
    windows::end_process()
}

#[cfg(windows)]
mod windows {
    use std::io::{Cursor, Write};

    use windows::Win32::Foundation::EXCEPTION_STACK_OVERFLOW;
    use windows::Win32::System::Diagnostics::Debug::{
        GetErrorMode, SetErrorMode, SetUnhandledExceptionFilter, EXCEPTION_POINTERS,
        SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, THREAD_ERROR_MODE,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

    use super::EXIT_CODE;

    extern "C" {
        /// Provided by the linker: where the executable is loaded.
        static __ImageBase: u8;
    }

    pub fn image_base() -> *const u8 {
        &raw const __ImageBase
    }

    pub fn install() {
        // SAFETY: no preconditions, and `on_fault` has the required signature.
        unsafe {
            // No error dialog may keep a crashed deej around. Go's runtime sets the same flags.
            SetErrorMode(
                THREAD_ERROR_MODE(GetErrorMode())
                    | SEM_FAILCRITICALERRORS
                    | SEM_NOGPFAULTERRORBOX
                    | SEM_NOOPENFILEERRORBOX,
            );
            SetUnhandledExceptionFilter(Some(on_fault));
        }
    }

    /// Reports native faults, such as an access violation inside a driver's DLL.
    unsafe extern "system" fn on_fault(info: *const EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows passes valid pointers.
        let record = unsafe { &*(*info).ExceptionRecord };
        let code = record.ExceptionCode;

        // On the stack, as the heap may be what is broken.
        let mut line = Cursor::new([0u8; 128]);
        let _ = writeln!(
            line,
            "fatal: unhandled exception {:#010x} at {:p}, deej is loaded at {:p}",
            code.0,
            record.ExceptionAddress,
            image_base(),
        );
        super::begin_report();
        super::report(&line.get_ref()[..line.position() as usize]);
        super::log_to_file(format!("{}\n", super::timestamp()).as_bytes());
        // There is no stack left to walk the stack with.
        if code != EXCEPTION_STACK_OVERFLOW {
            super::report_backtrace();
        }
        end_process()
    }

    pub fn end_process() -> ! {
        // SAFETY: the pseudo handle is always valid.
        let _ = unsafe { TerminateProcess(GetCurrentProcess(), EXIT_CODE.into()) };
        std::process::abort()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CRASH_VAR: &str = "DEEJ_TEST_CRASH";

    /// For the start of a test that `crash_log_of_child` runs again: crashes if this is that run.
    fn crash_if_child(crash: fn()) {
        if std::env::var_os(CRASH_VAR).is_some() {
            install(true).unwrap();
            crash();
            loop {
                thread::park();
            }
        }
    }

    /// Runs one test of this binary as a process that is to crash. Returns its crash log and stderr.
    fn crash_log_of_child(test: &str, dir: &Path) -> (String, String) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("crash::tests::{test}")])
            .current_dir(dir)
            .env(CRASH_VAR, "1")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(EXIT_CODE.into()));
        let log = std::fs::read_to_string(dir.join("logs").join(CRASH_LOG_FILENAME)).unwrap();
        (log, String::from_utf8_lossy(&output.stderr).into_owned())
    }

    fn temp_dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("deej-{test}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        dir
    }

    fn panic_on_two_threads() {
        for _ in 0..2 {
            let worker = thread::Builder::new().name("worker".into());
            worker.spawn(|| panic!("deej test worker panic")).unwrap();
        }
    }

    #[test]
    fn worker_panic_is_logged_once_and_ends_the_process() {
        crash_if_child(panic_on_two_threads);
        let dir = temp_dir("panic");
        let old_log = File::create(dir.join("logs").join(CRASH_LOG_FILENAME)).unwrap();
        old_log.set_len(MAX_LOG_SIZE).unwrap();
        drop(old_log);

        let test = "worker_panic_is_logged_once_and_ends_the_process";
        let (log, stderr) = crash_log_of_child(test, &dir);
        assert_eq!(
            log.matches("panic: deej test worker panic\n").count(),
            1,
            "{log}"
        );
        assert!(log.contains("thread 'worker' at "), "{log}");
        assert!(log.contains("crash.rs:"), "{log}");
        assert!(log.contains("panic_on_two_threads"), "no backtrace: {log}");
        assert!(stderr.contains("panic: deej test worker panic"), "{stderr}");

        let rotated = std::fs::metadata(dir.join("logs/deej-crash.log.previous")).unwrap();
        assert_eq!(rotated.len(), MAX_LOG_SIZE);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn native_fault_is_logged_and_ends_the_process() {
        fn access_violation() {
            // SAFETY: none. This crashes on purpose; the first page is never mapped.
            unsafe { std::ptr::without_provenance_mut::<u8>(8).write_volatile(1) };
        }

        crash_if_child(access_violation);
        let dir = temp_dir("fault");
        let test = "native_fault_is_logged_and_ends_the_process";
        let (log, _) = crash_log_of_child(test, &dir);
        assert!(
            log.starts_with("fatal: unhandled exception 0xc0000005 at 0x"),
            "{log}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
