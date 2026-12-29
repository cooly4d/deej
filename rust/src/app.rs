//! Wires the components together and owns startup and shutdown.

use std::path::Path;
use std::process::{self, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Once, OnceLock};
use std::thread;
use std::time::Duration;

use anyhow::{ensure, Context, Result};

use crate::config::{ConfigFile, ConfigWatcher};
use crate::logger::Logger;
use crate::mixer::Mixer;
use crate::notifier::ToastNotifier;
use crate::serial::SerialIo;
use crate::tray::{self, TrayEvent};
use crate::types::Notifier;
use crate::{audio, debug, error, info, warn, watchdog};

/// When this is set to anything, deej runs without a tray icon.
const ENV_NO_TRAY: &str = "DEEJ_NO_TRAY_ICON";

/// How long an orderly stop may take before the process just exits.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Asks the run loop to stop. Never blocks, and a request made before the loop waits is kept.
#[derive(Clone)]
struct StopSignal {
    logger: Logger,
    requests: Sender<()>,
    deadline: Arc<Once>,
}

impl StopSignal {
    fn send(&self) {
        debug!(self.logger, "Signalling stop channel");
        // Counted from the first request, in case the run loop itself is what hangs.
        self.deadline
            .call_once(|| exit_after_timeout(self.logger.clone()));
        // Fails only when the app is already past its run loop.
        let _ = self.requests.send(());
    }
}

pub struct App {
    logger: Logger,
    notifier: Arc<dyn Notifier>,
    config: ConfigFile,
    serial: Arc<SerialIo>,
    mixer: Mixer,
}

impl App {
    /// Creates all components. Nothing runs yet.
    pub fn new(logger: &Logger, verbose: bool) -> Result<Self> {
        let logger = logger.named("deej");
        let notifier: Arc<dyn Notifier> = Arc::new(ToastNotifier::new(&logger));
        let config = ConfigFile::new(Path::new("."), &logger, notifier.clone());

        // Serial comes first, so it gets the mixer once there is one. It only connects after that.
        let mixer_slot = Arc::new(OnceLock::<Mixer>::new());
        let serial = SerialIo::new(config.shared(), &logger, notifier.clone(), verbose, {
            let mixer_slot = mixer_slot.clone();
            Box::new(move |event| {
                if let Some(mixer) = mixer_slot.get() {
                    mixer.slider_moved(event);
                }
            })
        });

        let mixer = Mixer::spawn(config.shared(), &logger, notifier.clone(), {
            let logger = logger.clone();
            move || audio::new_backend(&logger)
        })
        .inspect_err(|err| error!(logger, "Failed to create SessionFinder", "error" => err))
        .context("create new SessionFinder")?;
        let _ = mixer_slot.set(mixer.clone());

        debug!(logger, "Created deej instance");
        Ok(Self {
            logger,
            notifier,
            config,
            serial,
            mixer,
        })
    }

    /// Runs until stopped. Call on the main thread, because the tray needs it.
    pub fn run(self, version: Option<&str>) -> Result<()> {
        let logger = self.logger.clone();
        debug!(logger, "Initializing");

        self.config
            .load()
            .inspect_err(
                |err| error!(logger, "Failed to load config during initialization", "error" => err),
            )
            .context("load config during init")?;
        self.mixer
            .initialize()
            .inspect_err(|err| error!(logger, "Failed to initialize session map", "error" => err))
            .context("init session map")?;

        // Resume monitoring also when the user starts the executable directly.
        if let Err(err) = watchdog::set_paused(false) {
            warn!(logger, "Could not resume watchdog", "error" => &err);
        }

        let (requests, stop_requests) = mpsc::channel();
        let stop = StopSignal {
            logger: logger.clone(),
            requests,
            deadline: Arc::new(Once::new()),
        };
        let interrupted = stop.clone();
        if let Err(err) = ctrlc::set_handler(move || {
            debug!(interrupted.logger, "Interrupted");
            interrupted.send();
        }) {
            warn!(logger, "Failed to install the interrupt handler", "error" => err.to_string());
        }

        let on_tray_event =
            tray_event_handler(logger.named("tray"), self.mixer.clone(), stop.clone());
        let (tray_ready, tray_stopper) = mpsc::channel();
        let run_loop = thread::Builder::new()
            .name("run loop".into())
            .spawn(move || self.run_loop(stop, stop_requests, tray_stopper))
            .context("start run loop")?;

        if std::env::var_os(ENV_NO_TRAY).is_some() {
            debug!(logger, "Running without tray icon", "reason" => "envvar set");
            drop(tray_ready);
        } else if let Err(err) = tray::run(&logger, version, on_tray_event, move |stopper| {
            let _ = tray_ready.send(stopper);
        }) {
            warn!(logger, "Failed to run the tray, continuing without it", "error" => &err);
        }

        // Without a tray this is where the main thread waits. A panic in there has already ended the process.
        let _ = run_loop.join();
        Ok(())
    }

    /// `tray_stopper` disconnects without a value when there is no tray to stop.
    fn run_loop(
        self,
        stop: StopSignal,
        stop_requests: Receiver<()>,
        tray_stopper: Receiver<tray::Stopper>,
    ) {
        let logger = self.logger.clone();
        info!(logger, "Run loop starting");

        self.connect_serial(stop.clone());
        let Self {
            config,
            serial,
            mixer,
            ..
        } = self;
        let watcher = watch_config(&logger, config, serial.clone(), mixer.clone());

        // `stop` is still in scope, so this can't fail before a request arrives.
        let _ = stop_requests.recv();
        debug!(logger, "Stop channel signaled, terminating");

        info!(logger, "Stopping");
        drop(watcher);
        serial.stop();
        mixer.shutdown();

        debug!(logger, "Quitting tray");
        if let Ok(tray) = tray_stopper.recv() {
            tray.stop();
        }
    }

    /// First connection, in the background because it can take seconds.
    fn connect_serial(&self, stop: StopSignal) {
        let logger = self.logger.clone();
        let notifier = self.notifier.clone();
        let serial = self.serial.clone();
        let config = self.config.shared();
        thread::spawn(move || {
            // Only a busy port is an error here: something else is connected, so notify and quit.
            let Err(err) = serial.start() else { return };
            warn!(logger, "Failed to start first-time serial connection", "error" => &err);

            let com_port = &config.get().com_port;
            warn!(logger, "Serial port seems busy, notifying user and closing", "comPort" => com_port);
            notifier.notify(
                &format!("Can't connect to {com_port}!"),
                "This serial port is busy, make sure to close any serial monitor or other deej instance.",
            );
            stop.send();
        });
    }
}

/// deej works without live reload, so a failure here is only logged.
fn watch_config(
    logger: &Logger,
    config: ConfigFile,
    serial: Arc<SerialIo>,
    mixer: Mixer,
) -> Option<ConfigWatcher> {
    config
        .watch(Box::new(move || {
            serial.config_reloaded();
            mixer.config_reloaded();
        }))
        .inspect_err(|err| warn!(logger, "Failed to watch config file for changes", "error" => err))
        .ok()
}

/// A hung driver, audio or tray call must not leave a half-stopped deej behind: nothing would restart it.
fn exit_after_timeout(logger: Logger) {
    thread::spawn(move || {
        thread::sleep(STOP_TIMEOUT);
        warn!(logger, "Failed to stop deej", "error" => "timed out");
        process::exit(1);
    });
}

fn tray_event_handler(
    logger: Logger,
    mixer: Mixer,
    stop: StopSignal,
) -> Box<dyn Fn(TrayEvent) + Send> {
    Box::new(move |event| match event {
        TrayEvent::Quit => {
            // Before stopping, or the watchdog could start deej again.
            if let Err(err) = watchdog::set_paused(true) {
                warn!(logger, "Could not pause watchdog", "error" => &err);
            }
            info!(logger, "Quit menu item clicked, stopping");
            stop.send();
        }
        TrayEvent::EditConfig => {
            info!(
                logger,
                "Edit config menu item clicked, opening config for editing"
            );
            // On its own thread, because on Linux this lasts until the editor is closed.
            let logger = logger.clone();
            thread::spawn(move || {
                if let Err(err) = edit_config() {
                    warn!(logger, "Failed to open config file for editing", "error" => &err);
                }
            });
        }
        TrayEvent::RescanSessions => {
            info!(
                logger,
                "Refresh sessions menu item clicked, triggering session map refresh"
            );
            // On its own thread, so a hung audio call can't keep a later Quit from being seen.
            let mixer = mixer.clone();
            thread::spawn(move || mixer.rescan());
        }
    })
}

fn edit_config() -> Result<()> {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        use windows::Win32::Foundation::{
            SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT,
        };
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;

        // Notepad would inherit the log that start-deej.ps1 redirects stderr to, and keep the
        // launcher from moving it for as long as it is open.
        let stderr = HANDLE(std::io::stderr().as_raw_handle());
        // SAFETY: no pointers involved. Fails without harm when there is no stderr.
        let _ = unsafe { SetHandleInformation(stderr, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) };

        let mut command = process::Command::new("cmd.exe");
        command
            .args(["/C", "start", "/b", "notepad.exe", "config.yaml"])
            .creation_flags(CREATE_NO_WINDOW.0);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = process::Command::new("/bin/bash");
        command.args(["-c", "gedit config.yaml"]);
        command
    };

    let status = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("spawn detached proc")?;
    ensure!(status.success(), "spawn detached proc: {status}");
    Ok(())
}
