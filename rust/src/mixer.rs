//! Maps slider moves to audio sessions. All audio work happens on one thread.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use regex_lite::Regex;

use crate::config::{AudioSwitch, Config, SharedConfig};
use crate::logger::Logger;
use crate::types::{AudioBackend, Notifier, Session, SliderMoveEvent};
use crate::{debug, info, warn};

/// Targets with this prefix are transformed into session names, so that they can't clash with a process.
const SPECIAL_TARGET_PREFIX: &str = "deej.";

/// Re-acquiring all sessions is expensive, so unforced refreshes are limited to one per this long.
const MIN_TIME_BETWEEN_REFRESHES: Duration = Duration::from_secs(5);

/// A slider move refreshes a map older than this. Otherwise one running session would keep new
/// processes on the same slider from ever being found.
const MAX_TIME_BETWEEN_REFRESHES: Duration = Duration::from_secs(45);

/// The audio switch ignores everything between these two, so noise can't make it flicker.
const AUDIO_SWITCH_HIGH_THRESHOLD: f32 = 0.70;
const AUDIO_SWITCH_LOW_THRESHOLD: f32 = 0.30;

/// Time for the system to move audio streams to the new default device.
const AUDIO_SWITCH_SETTLE_TIME: Duration = Duration::from_millis(150);

/// Friendly device names on Windows, e.g. "Headphones (Realtek Audio)".
static DEVICE_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^.+ \(.+\)$").expect("the pattern is valid"));

enum Command {
    Initialize(mpsc::Sender<Result<()>>),
    SliderMoved(SliderMoveEvent),
    ConfigReloaded,
    Rescan,
    Shutdown(mpsc::Sender<()>),
}

/// Handle to the mixer thread. After `shutdown`, all calls return without doing anything.
#[derive(Clone)]
pub struct Mixer {
    /// Rendezvous channel: a busy mixer holds the serial reader back instead of queueing old moves.
    commands: SyncSender<Command>,
}

impl Mixer {
    /// Starts the mixer thread and creates the backend on it. Fails if the backend can't be created.
    pub fn spawn(
        config: SharedConfig,
        logger: &Logger,
        notifier: Arc<dyn Notifier>,
        new_backend: impl FnOnce() -> Result<Box<dyn AudioBackend>> + Send + 'static,
    ) -> Result<Self> {
        let logger = logger.named("sessions");
        let (commands, receiver) = mpsc::sync_channel(0);
        let (created, creation) = mpsc::channel();

        thread::Builder::new()
            .name("mixer".into())
            .spawn(move || match new_backend() {
                Ok(backend) => {
                    let state = State::new(config, logger, notifier, backend);
                    debug!(state.logger, "Created session map instance");
                    let _ = created.send(Ok(()));
                    state.run(receiver);
                }
                Err(err) => {
                    let _ = created.send(Err(err));
                }
            })
            .context("start mixer thread")?;

        creation.recv().context("mixer thread ended")??;
        Ok(Self { commands })
    }

    /// First session scan. Call once, after the config is loaded.
    pub fn initialize(&self) -> Result<()> {
        let (reply, result) = mpsc::channel();
        self.send(Command::Initialize(reply));
        result.recv().context("mixer thread ended")?
    }

    /// Blocks until the mixer thread picks the event up.
    pub fn slider_moved(&self, event: SliderMoveEvent) {
        self.send(Command::SliderMoved(event));
    }

    pub fn config_reloaded(&self) {
        self.send(Command::ConfigReloaded);
    }

    /// Forced refresh, from the tray menu.
    pub fn rescan(&self) {
        self.send(Command::Rescan);
    }

    /// Releases all sessions and the backend, and waits for that to finish.
    pub fn shutdown(&self) {
        let (reply, done) = mpsc::channel();
        self.send(Command::Shutdown(reply));
        let _ = done.recv();
    }

    /// Fails only when the thread has already shut down, and then there is nothing left to do.
    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    High,
    Low,
}

impl Zone {
    fn name(self) -> &'static str {
        match self {
            Zone::High => "high",
            Zone::Low => "low",
        }
    }
}

struct State {
    config: SharedConfig,
    logger: Logger,
    notifier: Arc<dyn Notifier>,
    // Declared before the backend because sessions must be dropped first.
    sessions: HashMap<String, Vec<Box<dyn Session>>>,
    backend: Box<dyn AudioBackend>,
    last_refresh: Instant,
    unmapped_keys: Vec<String>,
    last_audio_switch_zone: Option<Zone>,
}

impl State {
    fn new(
        config: SharedConfig,
        logger: Logger,
        notifier: Arc<dyn Notifier>,
        backend: Box<dyn AudioBackend>,
    ) -> Self {
        Self {
            config,
            logger,
            notifier,
            sessions: HashMap::new(),
            backend,
            last_refresh: Instant::now(),
            unmapped_keys: Vec::new(),
            last_audio_switch_zone: None,
        }
    }

    fn run(mut self, commands: Receiver<Command>) {
        while let Ok(command) = commands.recv() {
            match command {
                Command::Initialize(reply) => {
                    let _ = reply.send(self.initialize());
                }
                Command::SliderMoved(event) => self.slider_moved(event),
                Command::ConfigReloaded => self.config_reloaded(),
                Command::Rescan => self.refresh(true, &self.config.get()),
                Command::Shutdown(reply) => {
                    self.clear();
                    drop(self);
                    let _ = reply.send(());
                    return;
                }
            }
        }
    }

    fn initialize(&mut self) -> Result<()> {
        self.acquire(&self.config.get())
            .inspect_err(|err| {
                warn!(self.logger, "Failed to get all sessions during session map initialization", "error" => err);
            })
            .context("get all sessions during init")
    }

    fn config_reloaded(&mut self) {
        info!(
            self.logger,
            "Detected config reload, attempting to re-acquire all audio sessions"
        );
        self.last_audio_switch_zone = None;
        self.refresh(false, &self.config.get());
    }

    /// Fills the map, which must be empty.
    fn acquire(&mut self, config: &Config) -> Result<()> {
        // Before anything that can fail, so that a failing scan is not repeated on every move.
        self.last_refresh = Instant::now();
        self.unmapped_keys.clear();

        let sessions = self
            .backend
            .get_all_sessions()
            .inspect_err(|err| {
                warn!(self.logger, "Failed to get sessions from session finder", "error" => err);
            })
            .context("get sessions from SessionFinder")?;

        let count = sessions.len();
        for session in sessions {
            let key = session.key().to_owned();
            if !is_mapped(&key, config) {
                debug!(self.logger, "Tracking unmapped session",
                    "session" => format_args!("<session: {}, vol: {:.2}>", session.description(), session.volume()));
                self.unmapped_keys.push(key.clone());
            }
            self.sessions.entry(key).or_default().push(session);
        }

        info!(self.logger, "Got all audio sessions successfully",
            "sessionMap" => format_args!("<{count} audio sessions>"));
        Ok(())
    }

    /// Unforced refreshes are skipped when the last one was too recent. Force one only where it can't
    /// happen on every slider move.
    fn refresh(&mut self, force: bool, config: &Config) {
        if !force && self.last_refresh.elapsed() < MIN_TIME_BETWEEN_REFRESHES {
            return;
        }

        self.clear();
        match self.acquire(config) {
            Ok(()) => debug!(self.logger, "Re-acquired sessions successfully"),
            Err(err) => {
                warn!(self.logger, "Failed to re-acquire all audio sessions", "error" => &err);
            }
        }
    }

    fn clear(&mut self) {
        debug!(self.logger, "Releasing and clearing all audio sessions");
        self.sessions.clear();
        debug!(self.logger, "Session map cleared");
    }

    fn slider_moved(&mut self, event: SliderMoveEvent) {
        let config = self.config.get();

        // The audio switch slider takes no part in normal volume routing.
        if let Some(switch) = &config.audio_switch {
            if switch.slider == event.slider_id {
                self.audio_switch_moved(event.percent_value, switch, &config);
                return;
            }
        }

        if self.last_refresh.elapsed() > MAX_TIME_BETWEEN_REFRESHES {
            debug!(
                self.logger,
                "Stale session map detected on slider move, refreshing"
            );
            self.refresh(true, &config);
        }

        let Some(targets) = config.slider_mapping.get(&(event.slider_id as i64)) else {
            return;
        };

        let mut target_found = false;
        let mut adjustment_failed = false;
        for target in targets {
            for name in self.resolve_target(target) {
                let Some(sessions) = self.sessions.get(&name) else {
                    continue;
                };
                target_found = true;
                for session in sessions {
                    if session.volume() == event.percent_value {
                        continue;
                    }
                    if let Err(err) = session.set_volume(event.percent_value) {
                        warn!(self.logger, "Failed to set target session volume", "error" => &err);
                        adjustment_failed = true;
                    }
                }
            }
        }

        if !target_found {
            // The process may have started since the last scan. The cooldown keeps this from spamming.
            self.refresh(false, &config);
        } else if adjustment_failed {
            // Forcing is fine: this needs a failing session, such as a stale master, and those are now replaced.
            self.refresh(true, &config);
        }
    }

    fn audio_switch_moved(&mut self, value: f32, switch: &AudioSwitch, config: &Config) {
        let (zone, target) = if value >= AUDIO_SWITCH_HIGH_THRESHOLD {
            (Zone::High, &switch.high_device)
        } else if value <= AUDIO_SWITCH_LOW_THRESHOLD {
            (Zone::Low, &switch.low_device)
        } else {
            return;
        };
        if self.last_audio_switch_zone == Some(zone) {
            return;
        }

        let output = match self.backend.set_default_output(target) {
            Ok(output) => output,
            // The zone stays as it was, so the next move tries again.
            Err(err) => {
                warn!(self.logger, "Failed to switch default audio output device",
                    "targetDevice" => target, "zone" => zone.name(), "error" => &err);
                return;
            }
        };
        self.last_audio_switch_zone = Some(zone);
        if !output.changed {
            return;
        }

        info!(self.logger, "Switched default audio output device",
            "device" => &output.device_name, "zone" => zone.name());
        if switch.notify {
            self.notifier.notify(
                "Audio output switched",
                &format!("Now using {}", output.device_name),
            );
        }

        thread::sleep(AUDIO_SWITCH_SETTLE_TIME);
        self.refresh(true, config);
    }

    /// The session names a configured target stands for right now.
    fn resolve_target(&mut self, target: &str) -> Vec<String> {
        let target = target.to_lowercase();
        match target.strip_prefix(SPECIAL_TARGET_PREFIX) {
            None => vec![target],
            Some("current") => {
                // Errors are ignored: this runs on every move, and Linux doesn't support it at all.
                let windows = self
                    .backend
                    .current_window_process_names()
                    .unwrap_or_default();
                let mut names: Vec<String> = Vec::new();
                for name in windows.iter().map(|name| name.to_lowercase()) {
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                names
            }
            Some("unmapped") => self.unmapped_keys.clone(),
            Some(_) => Vec::new(),
        }
    }
}

/// Whether a session belongs to a slider and so is left out of `deej.unmapped`. Master, system, mic
/// and devices always count as mapped, even when the config doesn't mention them.
fn is_mapped(key: &str, config: &Config) -> bool {
    matches!(key, "master" | "system" | "mic")
        || DEVICE_NAME.is_match(key)
        || config.slider_mapping.values().flatten().any(|target| {
            let target = target.to_lowercase();
            !target.starts_with(SPECIAL_TARGET_PREFIX) && target == key
        })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::sync::{Mutex, MutexGuard};

    use anyhow::anyhow;

    use super::*;
    use crate::types::OutputSwitch;

    /// What the fake backend finds, and everything the mixer did with it.
    #[derive(Default)]
    struct World {
        calls: Vec<String>,
        running: Vec<&'static str>,
        volumes: HashMap<String, f32>,
        broken: HashSet<&'static str>,
        scan_fails: bool,
        foreground: Vec<String>,
        output: Option<OutputSwitch>,
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<World>>);

    impl Fake {
        fn running(keys: &[&'static str]) -> Self {
            let fake = Self::default();
            fake.world().running = keys.to_vec();
            fake
        }

        fn world(&self) -> MutexGuard<'_, World> {
            self.0.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn record(&self, call: String) {
            self.world().calls.push(call);
        }

        /// The calls since the last time this was asked.
        fn calls(&self) -> Vec<String> {
            std::mem::take(&mut self.world().calls)
        }

        /// A mixer after its first scan, without the thread.
        fn state(&self, config: Config) -> State {
            let mut state = State::new(
                SharedConfig::new(config),
                Logger::nop(),
                Arc::new(self.clone()),
                Box::new(FakeBackend(self.clone())),
            );
            state.initialize().unwrap();
            assert_eq!(self.calls(), ["scan"]);
            state
        }

        fn mixer(&self, config: Config) -> Mixer {
            let backend = self.clone();
            Mixer::spawn(
                SharedConfig::new(config),
                &Logger::nop(),
                Arc::new(self.clone()),
                move || Ok(Box::new(FakeBackend(backend))),
            )
            .unwrap()
        }
    }

    struct FakeBackend(Fake);

    impl AudioBackend for FakeBackend {
        fn get_all_sessions(&mut self) -> Result<Vec<Box<dyn Session>>> {
            self.0.record("scan".into());
            let world = self.0.world();
            if world.scan_fails {
                return Err(anyhow!("no audio"));
            }
            let session = |key: &&'static str| -> Box<dyn Session> {
                Box::new(FakeSession {
                    key,
                    volume: Cell::new(world.volumes.get(*key).copied().unwrap_or(0.0)),
                    fake: self.0.clone(),
                })
            };
            Ok(world.running.iter().map(session).collect())
        }

        fn set_default_output(&mut self, device_name: &str) -> Result<OutputSwitch> {
            self.0.record(format!("output {device_name}"));
            self.0
                .world()
                .output
                .clone()
                .ok_or_else(|| anyhow!("not found"))
        }

        fn current_window_process_names(&mut self) -> Result<Vec<String>> {
            Ok(self.0.world().foreground.clone())
        }
    }

    impl Notifier for Fake {
        fn notify(&self, title: &str, message: &str) {
            self.record(format!("notify {title}: {message}"));
        }
    }

    struct FakeSession {
        key: &'static str,
        volume: Cell<f32>,
        fake: Fake,
    }

    impl Session for FakeSession {
        fn key(&self) -> &str {
            self.key
        }
        fn volume(&self) -> f32 {
            self.volume.get()
        }
        fn set_volume(&self, value: f32) -> Result<()> {
            self.fake.record(format!("{}={value}", self.key));
            let mut world = self.fake.world();
            if world.broken.contains(self.key) {
                return Err(anyhow!("stale session"));
            }
            world.volumes.insert(self.key.into(), value);
            self.volume.set(value);
            Ok(())
        }
        fn description(&self) -> &str {
            self.key
        }
    }

    impl Drop for FakeSession {
        fn drop(&mut self) {
            self.fake.record(format!("drop {}", self.key));
        }
    }

    impl Drop for FakeBackend {
        fn drop(&mut self) {
            self.0.record("drop backend".into());
        }
    }

    fn config(mapping: &[(i64, &[&str])]) -> Config {
        let slider_mapping = mapping
            .iter()
            .map(|(id, targets)| (*id, targets.iter().map(|t| t.to_string()).collect()))
            .collect();
        Config {
            slider_mapping,
            ..Config::default()
        }
    }

    fn with_audio_switch(mut config: Config, notify: bool) -> Config {
        config.audio_switch = Some(AudioSwitch {
            slider: 3,
            high_device: "Speakers".into(),
            low_device: "Headphones".into(),
            notify,
        });
        config
    }

    fn event(slider_id: usize, percent_value: f32) -> SliderMoveEvent {
        SliderMoveEvent {
            slider_id,
            percent_value,
        }
    }

    /// Pretends the last refresh was longer ago.
    fn age(state: &mut State, seconds: u64) {
        state.last_refresh -= Duration::from_secs(seconds);
    }

    #[test]
    fn moves_every_session_of_every_target() {
        let fake = Fake::running(&["chrome.exe", "vlc.exe", "chrome.exe", "other.exe"]);
        let mut state = fake.state(config(&[(0, &["Chrome.EXE", "gone.exe", "vlc.exe"])]));

        state.slider_moved(event(0, 0.5));
        assert_eq!(
            fake.calls(),
            ["chrome.exe=0.5", "chrome.exe=0.5", "vlc.exe=0.5"]
        );

        state.slider_moved(event(7, 0.5));
        assert!(fake.calls().is_empty(), "unknown slider");
    }

    #[test]
    fn skips_sessions_that_already_have_the_volume() {
        let fake = Fake::running(&["master", "mic"]);
        fake.world().volumes.insert("master".into(), 0.5);
        let mut state = fake.state(config(&[(0, &["master", "mic"])]));
        state.slider_moved(event(0, 0.5));
        assert_eq!(fake.calls(), ["mic=0.5"]);
    }

    #[test]
    fn unmapped_covers_what_the_config_leaves_out() {
        let fake = Fake::running(&[
            "master",
            "system",
            "mic",
            "speakers (realtek audio)",
            "chrome.exe",
            "game.exe",
            "deej.exe",
        ]);
        let mut state = fake.state(config(&[(0, &["Chrome.exe"]), (1, &["Deej.Unmapped"])]));
        state.slider_moved(event(1, 0.5));
        assert_eq!(fake.calls(), ["game.exe=0.5", "deej.exe=0.5"]);
    }

    #[test]
    fn device_names_need_text_before_and_inside_the_parentheses() {
        let config = Config::default();
        assert!(is_mapped("headphones (usb (2) audio)", &config));
        for key in [" (x)", "a ()", "a(x)", "a (x) b", "chrome.exe"] {
            assert!(!is_mapped(key, &config), "{key}");
        }
    }

    #[test]
    fn current_window_names_are_lowercased_and_deduplicated() {
        let fake = Fake::running(&["game.exe", "helper.exe"]);
        let mut state = fake.state(config(&[(0, &["deej.current"])]));
        fake.world().foreground = vec!["Game.exe".into(), "GAME.exe".into(), "Helper.exe".into()];
        // The volume can never be reached, so a repeated name would show up as a repeated call.
        fake.world().broken.extend(["game.exe", "helper.exe"]);
        state.slider_moved(event(0, 0.5));
        assert_eq!(fake.calls()[..2], ["game.exe=0.5", "helper.exe=0.5"]);
        assert_eq!(
            state.resolve_target("deej.current"),
            ["game.exe", "helper.exe"]
        );
        assert!(state.resolve_target("deej.nonsense").is_empty());
    }

    #[test]
    fn missing_target_rescans_after_the_cooldown() {
        let fake = Fake::running(&["master"]);
        let mut state = fake.state(config(&[(0, &["game.exe"])]));
        fake.world().running.push("game.exe");

        age(&mut state, 4);
        state.slider_moved(event(0, 0.4));
        assert!(fake.calls().is_empty());

        age(&mut state, 1);
        state.slider_moved(event(0, 0.5));
        assert_eq!(fake.calls(), ["drop master", "scan"]);
        state.slider_moved(event(0, 0.6));
        assert_eq!(fake.calls(), ["game.exe=0.6"]);
    }

    #[test]
    fn failed_adjustment_rescans_at_once() {
        let fake = Fake::running(&["master"]);
        let mut state = fake.state(config(&[(0, &["master"])]));
        fake.world().broken.insert("master");
        state.slider_moved(event(0, 0.5));
        assert_eq!(fake.calls(), ["master=0.5", "drop master", "scan"]);
    }

    #[test]
    fn stale_map_is_refreshed_before_the_move() {
        let fake = Fake::running(&["master"]);
        let mut state = fake.state(config(&[(0, &["master"])]));
        age(&mut state, 40);
        state.slider_moved(event(0, 0.5));
        assert_eq!(fake.calls(), ["master=0.5"]);
        age(&mut state, 5);
        state.slider_moved(event(0, 0.6));
        assert_eq!(fake.calls(), ["drop master", "scan", "master=0.6"]);
    }

    #[test]
    fn failed_scan_leaves_an_empty_map_and_recovers() {
        let fake = Fake::running(&["master"]);
        let mut state = fake.state(config(&[(0, &["master"])]));
        fake.world().scan_fails = true;
        state.refresh(true, &state.config.get());
        assert_eq!(fake.calls(), ["drop master", "scan"]);

        fake.world().scan_fails = false;
        state.slider_moved(event(0, 0.5));
        assert!(fake.calls().is_empty(), "still cooling down");
        age(&mut state, 5);
        state.slider_moved(event(0, 0.5));
        state.slider_moved(event(0, 0.5));
        assert_eq!(fake.calls(), ["scan", "master=0.5"]);
    }

    #[test]
    fn audio_switch_changes_once_per_zone() {
        let fake = Fake::running(&["master"]);
        let mut state = fake.state(with_audio_switch(config(&[(3, &["master"])]), true));
        fake.world().output = Some(OutputSwitch {
            changed: true,
            device_name: "Full name".into(),
        });
        let switched = |device: &str| {
            [
                device.to_string(),
                "notify Audio output switched: Now using Full name".into(),
                "drop master".into(),
                "scan".into(),
            ]
        };

        for value in [0.69, 0.5, 0.31] {
            state.slider_moved(event(3, value));
        }
        assert!(fake.calls().is_empty(), "deadzone");
        for value in [0.70, 1.0, 0.5, 0.8] {
            state.slider_moved(event(3, value));
        }
        assert_eq!(fake.calls(), switched("output Speakers"));
        for value in [0.30, 0.0] {
            state.slider_moved(event(3, value));
        }
        assert_eq!(fake.calls(), switched("output Headphones"));
    }

    #[test]
    fn audio_switch_retries_after_a_failure_and_stays_quiet_without_a_change() {
        let fake = Fake::running(&["master"]);
        let mut state = fake.state(with_audio_switch(Config::default(), true));
        state.slider_moved(event(3, 0.9));
        state.slider_moved(event(3, 0.8));
        assert_eq!(fake.calls(), ["output Speakers", "output Speakers"]);

        fake.world().output = Some(OutputSwitch {
            changed: false,
            device_name: "x".into(),
        });
        state.slider_moved(event(3, 0.9));
        state.slider_moved(event(3, 0.8));
        assert_eq!(fake.calls(), ["output Speakers"]);
    }

    #[test]
    fn config_reload_forgets_the_audio_switch_zone() {
        let fake = Fake::running(&["master"]);
        let mut state = fake.state(with_audio_switch(Config::default(), false));
        fake.world().output = Some(OutputSwitch {
            changed: true,
            device_name: "x".into(),
        });
        state.slider_moved(event(3, 0.9));
        assert_eq!(fake.calls(), ["output Speakers", "drop master", "scan"]);

        // The scan is too recent to repeat, but the switch still starts over.
        state.config_reloaded();
        assert!(fake.calls().is_empty());
        state.slider_moved(event(3, 0.9));
        assert_eq!(fake.calls(), ["output Speakers", "drop master", "scan"]);
        age(&mut state, 5);
        state.config_reloaded();
        assert_eq!(fake.calls(), ["drop master", "scan"]);
    }

    #[test]
    fn shutdown_drops_sessions_before_the_backend_and_later_calls_return() {
        let fake = Fake::running(&["master"]);
        let mixer = fake.mixer(config(&[(0, &["master"])]));
        mixer.initialize().unwrap();
        mixer.slider_moved(event(0, 0.5));
        mixer.rescan();
        mixer.shutdown();
        assert_eq!(
            fake.calls(),
            [
                "scan",
                "master=0.5",
                "drop master",
                "scan",
                "drop master",
                "drop backend"
            ]
        );

        mixer.slider_moved(event(0, 0.6));
        mixer.config_reloaded();
        mixer.rescan();
        mixer.shutdown();
        assert!(mixer.initialize().is_err());
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn startup_errors_reach_the_caller() {
        let fake = Fake::default();
        let result = Mixer::spawn(
            SharedConfig::default(),
            &Logger::nop(),
            Arc::new(fake.clone()),
            || Err(anyhow!("no backend")),
        );
        assert_eq!(
            result.err().map(|err| err.to_string()).as_deref(),
            Some("no backend")
        );

        fake.world().scan_fails = true;
        let err = fake.mixer(Config::default()).initialize().unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "get all sessions during init: get sessions from SessionFinder: no audio"
        );
    }
}
