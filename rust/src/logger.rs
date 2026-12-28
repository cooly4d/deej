//! A small logger that writes the same line format as the Go version (zap's console encoder).
//!
//! Release builds log info and above to `logs/deej-latest-run.log`; other builds log
//! everything to stderr in colour.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

pub const LOG_DIRECTORY: &str = "logs";
const LOG_FILENAME: &str = "deej-latest-run.log";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
            Level::Fatal => "fatal",
        }
    }

    fn color(self) -> u8 {
        match self {
            Level::Debug => 35,
            Level::Info => 34,
            Level::Warn => 33,
            Level::Error | Level::Fatal => 31,
        }
    }
}

/// A value attached to a log line, written as JSON.
pub enum Value {
    Str(String),
    Raw(String),
}

macro_rules! raw_values {
    ($($t:ty),*) => {$(
        impl From<$t> for Value {
            fn from(v: $t) -> Self { Value::Raw(v.to_string()) }
        }
    )*};
}
raw_values!(bool, i32, i64, u8, u16, u32, u64, usize, f32, f64);

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::Str(v.to_owned())
    }
}
impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::Str(v)
    }
}
impl From<&String> for Value {
    fn from(v: &String) -> Self {
        Value::Str(v.clone())
    }
}
/// The whole context chain, like Go's wrapped errors.
impl From<&anyhow::Error> for Value {
    fn from(v: &anyhow::Error) -> Self {
        Value::Str(format!("{v:#}"))
    }
}
impl From<&std::io::Error> for Value {
    fn from(v: &std::io::Error) -> Self {
        Value::Str(v.to_string())
    }
}
#[cfg(windows)]
impl From<&windows::core::Error> for Value {
    fn from(v: &windows::core::Error) -> Self {
        Value::Str(v.to_string())
    }
}
/// For anything with a useful `Display`: `format_args!("{x:?}")`.
impl From<fmt::Arguments<'_>> for Value {
    fn from(v: fmt::Arguments<'_>) -> Self {
        Value::Str(v.to_string())
    }
}

/// `log!(logger, Info, "Message", "key" => value, ...)`. Prefer `debug!`, `info!`, `warn!`, `error!`.
#[macro_export]
macro_rules! log {
    ($logger:expr, $level:ident, $msg:expr $(, $key:literal => $value:expr)* $(,)?) => {{
        let logger: &$crate::logger::Logger = &$logger;
        if logger.enabled($crate::logger::Level::$level) {
            logger.write(
                $crate::logger::Level::$level,
                $msg,
                &[$(($key, $crate::logger::Value::from($value))),*],
            );
        }
    }};
}
#[macro_export]
macro_rules! debug { ($l:expr, $($t:tt)*) => { $crate::log!($l, Debug, $($t)*) }; }
#[macro_export]
macro_rules! info { ($l:expr, $($t:tt)*) => { $crate::log!($l, Info, $($t)*) }; }
#[macro_export]
macro_rules! warn { ($l:expr, $($t:tt)*) => { $crate::log!($l, Warn, $($t)*) }; }
#[macro_export]
macro_rules! error { ($l:expr, $($t:tt)*) => { $crate::log!($l, Error, $($t)*) }; }

struct Sink {
    out: Box<dyn Write + Send>,
    sampler: Option<Sampler>,
}

struct Core {
    min_level: Level,
    color: bool,
    sink: Mutex<Sink>,
}

/// Cheap to clone. `named` appends a dot-separated component, as zap does.
#[derive(Clone)]
pub struct Logger {
    core: Arc<Core>,
    name: Arc<str>,
}

impl Logger {
    /// `build_type` is `release`, `dev` or empty.
    pub fn new(build_type: &str) -> Result<Self> {
        if build_type == "release" {
            std::fs::create_dir_all(LOG_DIRECTORY).context("ensure log directory exists")?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(Path::new(LOG_DIRECTORY).join(LOG_FILENAME))
                .context("open log file")?;
            Ok(Self::to_writer(Box::new(file), Level::Info, false, true))
        } else {
            Ok(Self::to_writer(
                Box::new(std::io::stderr()),
                Level::Debug,
                true,
                false,
            ))
        }
    }

    /// Discards everything. For tests.
    pub fn nop() -> Self {
        Self::to_writer(Box::new(std::io::sink()), Level::Debug, false, false)
    }

    /// Writes every level without colour. For tests that look at the output.
    pub fn plain(out: Box<dyn Write + Send>) -> Self {
        Self::to_writer(out, Level::Debug, false, false)
    }

    fn to_writer(out: Box<dyn Write + Send>, min_level: Level, color: bool, sample: bool) -> Self {
        let sink = Sink {
            out,
            sampler: sample.then(Sampler::default),
        };
        Self {
            core: Arc::new(Core {
                min_level,
                color,
                sink: Mutex::new(sink),
            }),
            name: "".into(),
        }
    }

    pub fn named(&self, name: &str) -> Self {
        let name = match (&*self.name, name) {
            (old, "") => old.to_owned(),
            ("", new) => new.to_owned(),
            (old, new) => format!("{old}.{new}"),
        };
        Self {
            core: self.core.clone(),
            name: name.into(),
        }
    }

    pub fn enabled(&self, level: Level) -> bool {
        level >= self.core.min_level
    }

    /// Use the macros instead.
    pub fn write(&self, level: Level, msg: &str, fields: &[(&str, Value)]) {
        // A panicking thread must not silence the others while the process ends.
        let mut sink = self.core.sink.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sampler) = &mut sink.sampler {
            if !sampler.allow(level, msg, Instant::now()) {
                return;
            }
        }
        let line = format_line(
            &timestamp(),
            level,
            self.core.color,
            &self.name,
            msg,
            fields,
        );
        let _ = sink.out.write_all(line.as_bytes());
        let _ = sink.out.flush();
    }
}

fn format_line(
    time: &str,
    level: Level,
    color: bool,
    name: &str,
    msg: &str,
    fields: &[(&str, Value)],
) -> String {
    let mut line = format!("{time}\t");
    if color {
        let _ = write!(
            line,
            "\x1b[{}m{}\x1b[0m",
            level.color(),
            level.name().to_uppercase()
        );
    } else {
        line.push_str(level.name());
    }
    if !name.is_empty() {
        let _ = write!(line, "\t{name:<27}");
    }
    let _ = write!(line, "\t{msg}");
    if !fields.is_empty() {
        line.push_str("\t{");
        for (i, (key, value)) in fields.iter().enumerate() {
            if i > 0 {
                line.push_str(", ");
            }
            push_json_string(&mut line, key);
            line.push_str(": ");
            match value {
                Value::Str(s) => push_json_string(&mut line, s),
                Value::Raw(s) => line.push_str(s),
            }
        }
        line.push('}');
    }
    line.push('\n');
    line
}

fn push_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Same limits as zap's production config: per message and second, the first 100 lines,
/// then every 100th. Keeps a repeating failure from filling the disk.
#[derive(Default)]
struct Sampler {
    window_start: Option<Instant>,
    counts: HashMap<(Level, String), u32>,
}

impl Sampler {
    fn allow(&mut self, level: Level, msg: &str, now: Instant) -> bool {
        const LIMIT: u32 = 100;
        if self
            .window_start
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1))
        {
            self.window_start = Some(now);
            self.counts.clear();
        }
        let n = self.counts.entry((level, msg.to_owned())).or_default();
        *n += 1;
        *n <= LIMIT || (*n).is_multiple_of(LIMIT)
    }
}

/// Local time as `2006-01-02 15:04:05.000`.
#[cfg(windows)]
pub fn timestamp() -> String {
    // SAFETY: no preconditions.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// Local time as `2006-01-02 15:04:05.000`.
#[cfg(unix)]
pub fn timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as libc::time_t;
    // SAFETY: both pointers are valid for the call; an all-zero tm is a valid value.
    let t = unsafe {
        let mut t: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut t);
        t
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec,
        now.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_matches_zap_console_format() {
        let fields = [
            ("comPort", Value::from("COM3")),
            ("amount", Value::from(6)),
            ("e", Value::from("a\"\\\n")),
        ];
        assert_eq!(
            format_line("T", Level::Info, false, "deej.serial", "Detected", &fields),
            "T\tinfo\tdeej.serial                \tDetected\t{\"comPort\": \"COM3\", \"amount\": 6, \"e\": \"a\\\"\\\\\\n\"}\n"
        );
        assert_eq!(
            format_line("T", Level::Warn, true, "", "m", &[]),
            "T\t\x1b[33mWARN\x1b[0m\tm\n"
        );
    }

    #[test]
    fn sampler_caps_repeated_messages() {
        let mut s = Sampler::default();
        let t = Instant::now();
        let allowed = (0..1000)
            .filter(|_| s.allow(Level::Warn, "same", t))
            .count();
        assert_eq!(allowed, 109);
        assert!(s.allow(Level::Warn, "other", t));
        assert!(s.allow(Level::Warn, "same", t + Duration::from_secs(1)));
    }
}
