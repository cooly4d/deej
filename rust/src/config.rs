//! `config.yaml` loading and live reload.

mod yaml;

use std::collections::BTreeMap;
use std::num::IntErrorKind;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use anyhow::{anyhow, Context, Result};
use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::logger::{Logger, Value as LogValue, LOG_DIRECTORY};
use crate::types::Notifier;
use crate::{debug, info, warn};
use yaml::{find, Map, Value};

const USER_CONFIG: &str = "config.yaml";
const INTERNAL_CONFIG: &str = "preferences.yaml";

const DEFAULT_COM_PORT: &str = "COM4";
const DEFAULT_BAUD_RATE: u32 = 9600;

const MIN_TIME_BETWEEN_RELOADS: Duration = Duration::from_millis(500);
/// Lets the editor finish writing the file.
const DELAY_BEFORE_RELOAD: Duration = Duration::from_millis(50);

/// Slider index to target names. Indexes come from user input, so they may be negative.
pub type SliderMapping = BTreeMap<i64, Vec<String>>;

/// Uses one slider as a two-position default output switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSwitch {
    pub slider: usize,
    pub high_device: String,
    pub low_device: String,
    pub notify: bool,
}

/// One immutable, validated version of the configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub slider_mapping: SliderMapping,
    /// None when the section is missing or incomplete.
    pub audio_switch: Option<AudioSwitch>,
    pub com_port: String,
    pub baud_rate: u32,
    pub invert_sliders: bool,
    pub noise_reduction: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            slider_mapping: BTreeMap::new(),
            audio_switch: None,
            com_port: DEFAULT_COM_PORT.into(),
            baud_rate: DEFAULT_BAUD_RATE,
            invert_sliders: false,
            noise_reduction: String::new(),
        }
    }
}

/// The current configuration, shared between threads.
#[derive(Clone, Default)]
pub struct SharedConfig(Arc<RwLock<Arc<Config>>>);

impl SharedConfig {
    pub fn new(config: Config) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(config))))
    }

    /// A snapshot. Take one per operation so its values belong together.
    pub fn get(&self) -> Arc<Config> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(&self, config: Config) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(config);
    }
}

/// Loads the configuration from a directory into a [`SharedConfig`].
pub struct ConfigFile {
    dir: PathBuf,
    logger: Logger,
    notifier: Arc<dyn Notifier>,
    shared: SharedConfig,
    /// Last readable content of `logs/preferences.yaml`, kept while the file is broken.
    internal: Mutex<Map>,
}

impl ConfigFile {
    /// `dir` holds `config.yaml` and optionally `logs/preferences.yaml`. The app passes ".".
    pub fn new(dir: &Path, logger: &Logger, notifier: Arc<dyn Notifier>) -> Self {
        let logger = logger.named("config");
        debug!(logger, "Created config instance");
        Self {
            dir: dir.to_owned(),
            logger,
            notifier,
            shared: SharedConfig::default(),
            internal: Mutex::default(),
        }
    }

    pub fn shared(&self) -> SharedConfig {
        self.shared.clone()
    }

    /// Reads and validates the files. On failure notifies the user and leaves the shared config alone.
    pub fn load(&self) -> Result<()> {
        debug!(self.logger, "Loading config", "path" => USER_CONFIG);
        let path = self.dir.join(USER_CONFIG);

        let missing = match fs::metadata(&path) {
            Ok(metadata) => metadata.is_dir(),
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        };
        if missing {
            warn!(self.logger, "Config file not found", "path" => USER_CONFIG);
            self.notifier.notify(
                "Can't find configuration!",
                &format!("{USER_CONFIG} must be in the same directory as deej. Please re-launch"),
            );
            return Err(anyhow!("config file doesn't exist: {USER_CONFIG}"));
        }

        let user = read_yaml(&path).inspect_err(|e| {
            warn!(self.logger, "Viper failed to read user config", "error" => e);
            if e.is::<io::Error>() {
                self.notifier.notify(
                    "Error loading configuration!",
                    "Please check deej's logs for more details.",
                );
            } else {
                self.notifier.notify(
                    "Invalid configuration!",
                    &format!("Please make sure {USER_CONFIG} is in a valid YAML format."),
                );
            }
        });
        let user = user.context("read user config")?;

        // This file doesn't have to exist.
        let mut internal = self.internal.lock().unwrap_or_else(|e| e.into_inner());
        match read_yaml(&self.dir.join(LOG_DIRECTORY).join(INTERNAL_CONFIG)) {
            Ok(map) => *internal = map,
            Err(e) => {
                debug!(self.logger, "Viper failed to read internal config", "error" => &e, "reminder" => "this is fine")
            }
        }

        let config = populate(&user, &internal, &self.logger);
        info!(self.logger, "Loaded config successfully");
        log_values(&self.logger, &config);
        self.shared.set(config);
        Ok(())
    }

    /// Watches in the background until the returned value is dropped.
    /// `on_reload` runs on the watcher thread after each successful reload.
    /// If the system can't watch files, this logs a warning and live reload stays off.
    pub fn watch(self, on_reload: Box<dyn Fn() + Send>) -> Result<ConfigWatcher> {
        debug!(self.logger, "Starting to watch user config file for changes", "path" => USER_CONFIG);

        let (saves, receiver) = channel();
        let logger = self.logger.clone();
        let handler = move |event: notify::Result<notify::Event>| match event {
            Ok(event) if is_save(&event) => {
                let _ = saves.send(event.kind);
            }
            Ok(_) => {}
            Err(e) => {
                warn!(logger, "Config file watcher failed", "error" => format_args!("{e}"));
            }
        };
        // The directory, because many editors save by putting a new file in the old one's place.
        let watcher = notify::recommended_watcher(handler).and_then(|mut watcher| {
            watcher.watch(&self.dir, RecursiveMode::NonRecursive)?;
            Ok(watcher)
        });
        let watcher = match watcher {
            Ok(watcher) => watcher,
            Err(e) => {
                warn!(self.logger, "Failed to watch config file, live reload is off", "error" => format_args!("{e}"));
                return Ok(ConfigWatcher { _watcher: None });
            }
        };
        thread::Builder::new()
            .name("config-watcher".into())
            .spawn(move || self.reload_on_save(&receiver, &*on_reload))
            .context("start config watcher thread")?;
        Ok(ConfigWatcher {
            _watcher: Some(watcher),
        })
    }

    /// Ends when the file watcher, which owns the sender, is dropped.
    fn reload_on_save(&self, saves: &Receiver<EventKind>, on_reload: &dyn Fn()) {
        let mut next_attempt = Instant::now();
        while let Ok(event) = saves.recv() {
            // One save causes several events. Collect them until the file has settled and the
            // cooldown is over, so that the last save always gets loaded.
            let due = next_attempt.max(Instant::now() + DELAY_BEFORE_RELOAD);
            let stopped = loop {
                match saves.recv_timeout(due.saturating_duration_since(Instant::now())) {
                    Ok(_) if Instant::now() < due => {}
                    Ok(_) | Err(RecvTimeoutError::Timeout) => break false,
                    Err(RecvTimeoutError::Disconnected) => break true,
                }
            };
            if stopped {
                break;
            }
            next_attempt = Instant::now() + MIN_TIME_BETWEEN_RELOADS;

            debug!(self.logger, "Config file modified, attempting reload", "event" => format_args!("{event:?}"));
            if let Err(e) = self.load() {
                warn!(self.logger, "Failed to reload config file", "error" => &e);
                continue;
            }
            info!(self.logger, "Reloaded config successfully");
            self.notifier
                .notify("Configuration reloaded!", "Your changes have been applied.");
            debug!(
                self.logger,
                "Notifying consumers about configuration reload"
            );
            on_reload();
        }
        debug!(self.logger, "Stopping user config file watcher");
    }
}

/// Keeps live reload running. Dropping it stops the watcher and its thread.
pub struct ConfigWatcher {
    _watcher: Option<RecommendedWatcher>,
}

/// Whether config.yaml got new content: written in place (Linux reports `Data`, Windows `Any`),
/// created, or renamed over. Reading it only causes access events.
fn is_save(event: &notify::Event) -> bool {
    matches!(
        event.kind,
        EventKind::Create(_)
            | EventKind::Modify(
                ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Name(RenameMode::To)
            )
    ) && event
        .paths
        .iter()
        .any(|path| path.file_name() == Some(USER_CONFIG.as_ref()))
}

fn read_yaml(path: &Path) -> Result<Map> {
    yaml::parse(&fs::read(path)?).context("While parsing config")
}

fn populate(user: &Map, internal: &Map, logger: &Logger) -> Config {
    let string = |key| find(user, key).map(Value::to_str);
    let int = |key| find(user, key).map(Value::to_int);
    let bool = |key| find(user, key).is_some_and(Value::to_bool);

    let baud_rate = int("baud_rate").unwrap_or(DEFAULT_BAUD_RATE.into());
    let baud_rate = u32::try_from(baud_rate)
        .ok()
        .filter(|b| *b > 0)
        .unwrap_or_else(|| {
            warn!(logger, "Invalid baud rate specified, using default value",
            "key" => "baud_rate", "invalidValue" => baud_rate, "defaultValue" => DEFAULT_BAUD_RATE);
            DEFAULT_BAUD_RATE
        });

    let device = |key| {
        string(key)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let audio_switch = || {
        find(user, "audio_switch")?;
        Some(AudioSwitch {
            slider: int("audio_switch.slider")?.try_into().ok()?,
            high_device: device("audio_switch.high_device")?,
            low_device: device("audio_switch.low_device")?,
            notify: bool("audio_switch.notify"),
        })
    };

    let config = Config {
        slider_mapping: merge_mappings(slider_targets(user), slider_targets(internal)),
        audio_switch: audio_switch(),
        com_port: string("com_port").unwrap_or(DEFAULT_COM_PORT.into()),
        baud_rate,
        invert_sliders: bool("invert_sliders"),
        noise_reduction: string("noise_reduction").unwrap_or_default(),
    };
    debug!(logger, "Populated config fields from vipers");
    config
}

/// The `slider_mapping` section with empty targets left out. A slider without targets stays in.
fn slider_targets(map: &Map) -> SliderMapping {
    let mut mapping = SliderMapping::new();
    let Some(Value::Map(section)) = find(map, "slider_mapping") else {
        return mapping;
    };
    for (key, value) in section {
        let targets = match value {
            Value::List(items) => items.iter().map(Value::to_str).collect(),
            value => vec![value.to_str()],
        };
        let targets = targets.into_iter().filter(|t| !t.is_empty()).collect();
        // Several keys can mean the same slider ("0" and "abc"). Go picks one at random;
        // here the first in sort order wins, which puts numbers before words.
        mapping.entry(slider_index(key)).or_insert(targets);
    }
    mapping
}

/// Go's `strconv.Atoi` with the error ignored.
fn slider_index(key: &str) -> i64 {
    key.parse()
        .unwrap_or_else(|e: std::num::ParseIntError| match e.kind() {
            IntErrorKind::PosOverflow => i64::MAX,
            IntErrorKind::NegOverflow => i64::MIN,
            _ => 0,
        })
}

/// Adds the internal targets that the user's mapping doesn't have yet.
fn merge_mappings(mut user: SliderMapping, internal: SliderMapping) -> SliderMapping {
    for (slider, mut targets) in internal {
        let existing = user.entry(slider).or_default();
        targets.retain(|t| !existing.contains(t));
        existing.append(&mut targets);
    }
    user
}

fn log_values(logger: &Logger, config: &Config) {
    let sliders = config.slider_mapping.len();
    let targets: usize = config.slider_mapping.values().map(Vec::len).sum();
    let (slider, high, low, notify) = match &config.audio_switch {
        Some(s) => (
            s.slider,
            s.high_device.as_str(),
            s.low_device.as_str(),
            s.notify,
        ),
        None => (0, "", "", false),
    };
    let audio_switch = format!(
        r#"{{"Enabled":{},"Slider":{slider},"HighDevice":{high:?},"LowDevice":{low:?},"Notify":{notify}}}"#,
        config.audio_switch.is_some()
    );
    let connection_info = format!(
        r#"{{"COMPort":{:?},"BaudRate":{}}}"#,
        config.com_port, config.baud_rate
    );
    info!(logger, "Config values",
        "sliderMapping" => format!("<{sliders} sliders mapped to {targets} targets>"),
        "audioSwitch" => LogValue::Raw(audio_switch),
        "connectionInfo" => LogValue::Raw(connection_info),
        "invertSliders" => config.invert_sliders);
}

#[cfg(test)]
mod tests;
