//! Reads slider values from the board and keeps the connection alive.
//!
//! One thread does all connecting, reading and reconnecting, so attempts never overlap and lines
//! of an old connection never mix with those of a new one. Other threads only change `State` and
//! close the port, which makes that thread move on.

use std::io::{self, BufRead, BufReader};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};

use crate::config::{Config, SharedConfig};
use crate::logger::{Logger, Value};
use crate::types::{Notifier, SliderMoveEvent};
use crate::{debug, info, warn};

mod autodetect;
mod frame;
#[cfg(target_os = "linux")]
#[path = "port_linux.rs"]
mod port;
#[cfg(windows)]
#[path = "port_windows.rs"]
mod port;
mod queued;

use frame::Sliders;
use queued::{Device, QueuedPort};

const READER_MODE: &str = "synchronous, queued bytes only";
const BUSY_ATTEMPTS: u32 = 3;

struct Intervals {
    poll: Duration,
    /// Between attempts while the port is busy.
    busy_retry: Duration,
    /// Between attempts in the background.
    reconnect: Duration,
    /// After a config reload, before reconnecting or reporting all sliders again.
    settle: Duration,
}

const INTERVALS: Intervals = Intervals {
    poll: Duration::from_millis(16),
    busy_retry: Duration::from_millis(1500),
    reconnect: Duration::from_secs(3),
    settle: Duration::from_millis(50),
};

type OpenPort = Box<dyn Fn(&str, u32) -> Result<Box<dyn Device>> + Send + Sync>;

pub struct SerialIo {
    config: SharedConfig,
    logger: Logger,
    notifier: Arc<dyn Notifier>,
    verbose: bool,
    on_move: Box<dyn Fn(SliderMoveEvent) + Send + Sync>,
    open: OpenPort,
    intervals: Intervals,
    /// Never held while connecting, reading or in `on_move`.
    state: Mutex<State>,
    /// Signalled when `stopping` or `renew` is set.
    wake: Condvar,
}

#[derive(Default)]
struct State {
    started: bool,
    stopping: bool,
    /// The connection settings changed: reconnect with the new ones.
    renew: bool,
    /// The open port. Whoever takes it closes it, so a reader whose port is gone knows that the
    /// close was intentional.
    port: Option<Arc<QueuedPort>>,
    /// Name and baud rate of the last successful connection.
    settings: Option<(String, u32)>,
    /// When to report all sliders again after a config reload.
    reset_at: Option<Instant>,
}

struct Connection {
    port: Arc<QueuedPort>,
    logger: Logger,
}

enum Next {
    Stop,
    Renew,
    Retry,
}

impl SerialIo {
    /// `on_move` is called on the reader thread and may block; that is the intended back-pressure.
    pub fn new(
        config: SharedConfig,
        logger: &Logger,
        notifier: Arc<dyn Notifier>,
        verbose: bool,
        on_move: Box<dyn Fn(SliderMoveEvent) + Send + Sync>,
    ) -> Arc<Self> {
        let open = Box::new(port::open);
        Self::with_port(config, logger, notifier, verbose, on_move, open, INTERVALS)
    }

    fn with_port(
        config: SharedConfig,
        logger: &Logger,
        notifier: Arc<dyn Notifier>,
        verbose: bool,
        on_move: Box<dyn Fn(SliderMoveEvent) + Send + Sync>,
        open: OpenPort,
        intervals: Intervals,
    ) -> Arc<Self> {
        let logger = logger.named("serial");
        debug!(logger, "Created serial i/o instance");
        Arc::new(Self {
            config,
            logger,
            notifier,
            verbose,
            on_move,
            open,
            intervals,
            state: Mutex::default(),
            wake: Condvar::new(),
        })
    }

    /// Connects, or keeps retrying in the background. Only fails when the port is busy.
    /// Call once.
    pub fn start(self: &Arc<Self>) -> Result<()> {
        let already_started = std::mem::replace(&mut self.state().started, true);
        ensure!(!already_started, "serial: already started");
        let (result_tx, result) = mpsc::sync_channel(1);
        let this = self.clone();
        thread::Builder::new()
            .name("serial".into())
            .spawn(move || this.run(result_tx))
            .context("start serial thread")?;
        // Without an answer the thread has panicked, which ends the process.
        result.recv().unwrap_or(Ok(()))
    }

    /// Returns immediately; reconnects in the background if the connection settings changed.
    pub fn config_reloaded(self: &Arc<Self>) {
        let port = {
            let mut state = self.state();
            if state.stopping {
                return;
            }
            // Report all sliders again, so volumes get re-applied. Not right away: the mixer also
            // re-acquires its sessions on a reload and must not get these moves before that.
            state.reset_at = Some(Instant::now() + self.intervals.settle);
            if !settings_changed(&self.config.get(), state.settings.as_ref()) {
                return;
            }
            state.renew = true;
            // So that going back to the old settings counts as a change too.
            state.settings = None;
            state.port.take()
        };
        info!(
            self.logger,
            "Detected change in connection parameters, attempting to renew connection"
        );
        if let Some(port) = port {
            let _ = port.close();
        }
        self.wake.notify_all();
    }

    /// Closes the port and stops reconnecting for good. Doesn't wait for a running `on_move`.
    pub fn stop(&self) {
        debug!(self.logger, "Shutting down serial connection");
        let port = {
            let mut state = self.state();
            state.stopping = true;
            state.port.take()
        };
        self.wake.notify_all();
        if let Some(port) = port {
            let _ = port.close();
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The serial thread. Reports the outcome of the first connection to `started`.
    fn run(&self, started: mpsc::SyncSender<Result<()>>) {
        let mut sliders = Sliders::default();
        // Set while reconnecting in the background: whether to notify the user on success.
        let mut retry = None;
        let mut connection = match self.connect_first(&mut retry) {
            Ok(connection) => {
                let _ = started.send(Ok(()));
                connection
            }
            Err(e) => {
                let _ = started.send(Err(e));
                None
            }
        };
        loop {
            if let Some(connection) = connection.take() {
                let error = self.read_lines(&connection, &mut sliders);
                if self.close_lost(&connection) {
                    warn!(
                        connection.logger,
                        "Serial connection lost, waiting to reconnect", "error" => &error
                    );
                    retry = Some(true);
                }
            }
            match (self.next(retry.is_some()), retry) {
                (Next::Stop, _) => return,
                (Next::Renew, _) => {
                    // Let the connection close.
                    if !self.sleep(self.intervals.settle) {
                        return;
                    }
                    match self.connect_first(&mut retry) {
                        Ok(new) => {
                            debug!(self.logger, "Renewed connection successfully");
                            connection = new;
                        }
                        Err(e) => {
                            warn!(
                                self.logger,
                                "Failed to renew connection after parameter change", "error" => &e
                            );
                            // Unlike at startup nobody is told and deej goes on, so keep trying.
                            retry.get_or_insert(false);
                        }
                    }
                }
                (Next::Retry, notify) => {
                    // Failures are logged where they happen.
                    connection = self.connect(notify == Some(true)).unwrap_or(None);
                    if connection.is_some() {
                        retry = None;
                    }
                }
            }
        }
    }

    /// Waits until it's time for the next attempt, or without a limit when not `retrying`.
    fn next(&self, retrying: bool) -> Next {
        let idle = |s: &mut State| !s.stopping && !s.renew;
        let state = self.state();
        let mut state = if retrying {
            let limit = self.intervals.reconnect;
            self.wake
                .wait_timeout_while(state, limit, idle)
                .unwrap_or_else(|e| e.into_inner())
                .0
        } else {
            self.wake
                .wait_while(state, idle)
                .unwrap_or_else(|e| e.into_inner())
        };
        if state.stopping {
            Next::Stop
        } else if std::mem::take(&mut state.renew) {
            Next::Renew
        } else {
            Next::Retry
        }
    }

    /// Returns false, without delay, when stopping.
    fn sleep(&self, duration: Duration) -> bool {
        let (state, _) = self
            .wake
            .wait_timeout_while(self.state(), duration, |s| !s.stopping)
            .unwrap_or_else(|e| e.into_inner());
        !state.stopping
    }

    /// Connects with the current settings. On failure leaves the rest to the background retries,
    /// except when the port stays busy (Arduino Serial Monitor, another deej): that is an error.
    fn connect_first(&self, retry: &mut Option<bool>) -> Result<Option<Connection>> {
        let mut attempt = 1;
        loop {
            match self.connect(false) {
                Ok(connection) => {
                    if connection.is_some() {
                        *retry = None;
                    }
                    return Ok(connection);
                }
                // The port may still be releasing after sleep or a restart.
                Err(e) if is_port_busy(&e) => {
                    if attempt == BUSY_ATTEMPTS {
                        return Err(e);
                    }
                    debug!(
                        self.logger,
                        "Serial port temporarily busy on startup, retrying",
                        "attempt" => attempt, "error" => &e
                    );
                    if !self.sleep(self.intervals.busy_retry) {
                        return Ok(None);
                    }
                    attempt += 1;
                }
                // The board is missing, or its CH340 is still waking up ("Incorrect function.",
                // "A device attached to the system is not functioning.").
                Err(e) => {
                    warn!(
                        self.logger,
                        "Serial connection not ready yet, will keep retrying in the background",
                        "error" => &e
                    );
                    retry.get_or_insert(false);
                    return Ok(None);
                }
            }
        }
    }

    /// Returns None when stopped or reloaded in the meantime; `next` then says what to do.
    fn connect(&self, reconnect: bool) -> Result<Option<Connection>> {
        if self.state().stopping {
            return Ok(None);
        }
        let config = self.config.get();
        let name = self.resolve_port(&config)?;
        let baud_rate = config.baud_rate;
        debug!(
            self.logger,
            "Attempting serial connection", "comPort" => &name, "baudRate" => baud_rate
        );
        let device = (self.open)(&name, baud_rate)
            .inspect_err(|e| {
                warn!(
                    self.logger,
                    "Failed to open serial connection", "comPort" => &name, "error" => e
                );
            })
            .context("open serial connection")?;

        let port = Arc::new(QueuedPort::new(device, self.intervals.poll));
        let settings = (name.clone(), baud_rate);
        let wanted = {
            let mut state = self.state();
            // A reload while opening only matters if it changed what was just opened.
            state.renew &= settings_changed(&self.config.get(), Some(&settings));
            let wanted = !state.stopping && !state.renew;
            if wanted {
                state.port = Some(port.clone());
                state.settings = Some(settings);
            }
            wanted
        };
        if !wanted {
            let _ = port.close();
            return Ok(None);
        }

        let logger = self.logger.named(&name.to_lowercase());
        if reconnect {
            info!(logger, "Reconnected", "reader" => READER_MODE);
            self.notifier
                .notify("deej reconnected", &format!("Connected to {name}."));
        } else {
            info!(logger, "Connected", "reader" => READER_MODE);
        }
        Ok(Some(Connection { port, logger }))
    }

    /// The configured port, or the one a board was found on.
    fn resolve_port(&self, config: &Config) -> Result<String> {
        if let Some(name) = configured_port(config) {
            return Ok(name.to_owned());
        }
        let (name, matched_by) = autodetect::detect()?;
        info!(
            self.logger,
            "Auto-detected serial port", "comPort" => &name, "matchedBy" => &matched_by
        );
        Ok(name)
    }

    /// Handles lines until the port fails or is closed.
    fn read_lines(&self, connection: &Connection, sliders: &mut Sliders) -> io::Error {
        let Connection { port, logger } = connection;
        let mut reader = BufReader::with_capacity(4096, &**port);
        let mut line = Vec::new();
        sliders.reset();
        loop {
            line.clear();
            // Always ends in a newline: the port has no end of file.
            if let Err(e) = reader.read_until(b'\n', &mut line) {
                if self.verbose {
                    warn!(
                        logger,
                        "Failed to read line from serial",
                        "error" => &e, "line" => &*String::from_utf8_lossy(&line)
                    );
                }
                return e;
            }
            if self.verbose {
                debug!(logger, "Read new line", "line" => &*String::from_utf8_lossy(&line));
            }
            if self.take_due_reset() {
                sliders.reset();
            }
            sliders.handle_line(&line, &self.config.get(), logger, |event| {
                // `on_move` may have blocked for long; drop what a closed port left behind.
                if !port.is_open() {
                    return false;
                }
                if self.verbose {
                    let json = format!(
                        r#"{{"SliderID":{},"PercentValue":{}}}"#,
                        event.slider_id, event.percent_value
                    );
                    debug!(logger, "Slider moved", "event" => Value::Raw(json));
                }
                (self.on_move)(event);
                true
            });
        }
    }

    fn take_due_reset(&self) -> bool {
        self.state()
            .reset_at
            .take_if(|at| *at <= Instant::now())
            .is_some()
    }

    /// Cleans up after a read error. Returns false if the port was closed on purpose.
    fn close_lost(&self, connection: &Connection) -> bool {
        if self.state().port.take().is_none() {
            return false;
        }
        match connection.port.close() {
            Ok(()) => debug!(connection.logger, "Serial connection closed"),
            Err(e) => debug!(
                connection.logger,
                "Serial connection close returned error (may already be closed)", "error" => &e
            ),
        }
        true
    }
}

/// Whether `start` failed because another program has the port open.
pub fn is_port_busy(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|e| e.downcast_ref::<io::Error>())
        .any(|e| e.kind() == io::ErrorKind::PermissionDenied)
}

/// None means auto-detect.
fn configured_port(config: &Config) -> Option<&str> {
    let name = config.com_port.trim();
    (!name.is_empty() && !name.eq_ignore_ascii_case("auto")).then_some(name)
}

/// Whether `config` asks for another connection than the last one. An auto-detected port is
/// kept when the config still (or now) says to detect it.
fn settings_changed(config: &Config, last: Option<&(String, u32)>) -> bool {
    last.is_none_or(|(name, baud_rate)| {
        config.baud_rate != *baud_rate
            || configured_port(config).is_some_and(|port| !port.eq_ignore_ascii_case(name))
    })
}

#[cfg(test)]
mod tests;
