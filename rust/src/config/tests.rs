use std::io::Write;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};

use super::*;

/// The settings that differ from the defaults, or `error`.
fn describe(yaml: &[u8]) -> String {
    let Ok(map) = yaml::parse(yaml) else {
        return "error".into();
    };
    let config = populate(&map, &Map::new(), &Logger::nop());
    let mut parts: Vec<String> = config
        .slider_mapping
        .iter()
        .map(|(k, v)| format!("{k}={}", v.join("|")))
        .collect();
    if config.com_port != "COM4" {
        parts.push(format!("com={}", config.com_port));
    }
    if config.baud_rate != 9600 {
        parts.push(format!("baud={}", config.baud_rate));
    }
    if config.invert_sliders {
        parts.push("invert".into());
    }
    if !config.noise_reduction.is_empty() {
        parts.push(format!("noise={}", config.noise_reduction));
    }
    if let Some(s) = config.audio_switch {
        parts.push(format!(
            "switch={}/{}/{}/{}",
            s.slider, s.high_device, s.low_device, s.notify
        ));
    }
    parts.join("; ")
}

/// The expected values were printed by a Go program with deej's exact viper version.
#[rustfmt::skip]
const SAME_AS_GO: &[(&str, &str)] = &[
    ("", ""),
    ("# only a comment\n", ""),
    ("~\n", ""),
    ("- a\n", "error"),
    ("hello\n", "error"),
    ("slider_mapping:\n", ""),
    ("slider_mapping:\n  0:\n  1: master\n", "0=; 1=master"),
    ("slider_mapping:\n  0: []\n  1: [a, ~, b]\n  2: [\"\", x]\n  3: \"\"\n", "0=; 1=a|b; 2=x; 3="),
    ("slider_mapping:\n  0: {a: b}\n", "0="),
    ("slider_mapping:\n  - a\n", ""),
    ("slider_mapping:\n  0: a b.exe\n", "0=a b.exe"),
    ("slider_mapping:\n  0:\n  - a\n  - b\n", "0=a|b"),
    ("slider_mapping:\n  0: [1, 1.10, 1e3, 0x10, 010, 08, 1_000, yes, null, 2001-01-01, .5, .inf]\n", "0=1|1.1|1000|16|8|8|1000|true|2001-01-01|0.5|+Inf"),
    ("slider_mapping:\n  010: a\n  0x10: b\n  09: c\n  -1: d\n  +2: e\n", "-1=d; 2=e; 8=a; 9=c; 16=b"),
    ("slider_mapping:\n  \"3\": a\n  '010': b\n", "3=a; 10=b"),
    ("slider_mapping:\n  one: a\n", "0=a"),
    ("slider_mapping:\n  0: a\n  0: b\n", "0=b"),
    ("slider_mapping:\n  0:a\n", ""),
    ("slider_mapping:\n0: a\n", ""),
    ("slider_mapping:\n  0:\ta\n  1: b\t# x\n  2: \"c\"#x\n", "0=a; 1=b; 2=c"),
    ("slider_mapping:\n\t0: a\n", "error"),
    ("slider_mapping:\n  0: a: b\n", "error"),
    ("slider_mapping:\n  0: C:\\x\\y.exe\n  1: a#b\n  2: 'it''s'\n  3: \"a # b\"\n", "0=C:\\x\\y.exe; 1=a#b; 2=it's; 3=a # b"),
    ("slider_mapping:\n  0: \"C:\\x\\y.exe\"\n", "error"),
    ("slider_mapping:\n  0: Speakers (Realtek(R) Audio)\n", "0=Speakers (Realtek(R) Audio)"),
    ("slider_mapping:\n  0: [a\n", "error"),
    ("slider_mapping: {\n  0: a,\n  1: [\n    b,\n    c\n  ]\n}\n", "0=a; 1=b|c"),
    ("slider_mapping:\n  0: [a,\n  b,\n c]\n", "0=a|b|c"),
    ("{\"slider_mapping\": {\"0\": \"a\", \"1\": [\"b\"]}, \"com_port\": \"COM3\"}\n", "0=a; 1=b; com=COM3"),
    ("Slider_Mapping:\n  0: A.exe\nCOM_PORT: com3\nINVERT_SLIDERS: yes\nNoise_Reduction: HIGH\nAudio_Switch:\n  Slider: 2\n  HIGH_device: H\n  low_DEVICE: L\n  Notify: on\n", "0=A.exe; com=com3; invert; noise=HIGH; switch=2/H/L/true"),
    ("com_port:\n", ""),
    ("com_port: \"\"\n", "com="),
    ("com_port: 3\n", "com=3"),
    ("com_port: [COM3]\n", "com="),
    ("com_port: COM3\ncom_port: COM5\n", "com=COM5"),
    ("com_port: COM3\n---\ncom_port: COM5\n", "com=COM3"),
    ("com_port:COM3\n", "error"),
    ("com_port: COM3\n baud_rate: 5\n", "error"),
    ("com_port: COM3\x07\n", "error"),
    ("com_port: !!str 5\n", "com=5"),
    ("com_port: !!int x\n", "error"),
    ("com_port: *x\n", "error"),
    ("a: &x COM7\ncom_port: *x\n", "com=COM7"),
    ("a: &x {0: q, 1: z}\nslider_mapping:\n  1: w\n  <<: *x\n", "0=q; 1=z"),
    ("a: &x {0: q}\nb: &y {0: r, 1: s}\nslider_mapping:\n  <<: [*x, *y]\n  1: t\n", "0=q; 1=t"),
    ("<<: 5\n", "error"),
    ("a: &a [*a]\n", "error"),
    ("? [a]\n: b\n", "error"),
    ("baud_rate: \n", ""),
    ("baud_rate: \"115200\"\n", "baud=115200"),
    ("baud_rate: 0x1c200\n", "baud=115200"),
    ("baud_rate: 0341000\n", "baud=115200"),
    ("baud_rate: \"0341000\"\n", "baud=115200"),
    ("baud_rate: 115_200\n", "baud=115200"),
    ("baud_rate: 19200.9\n", "baud=19200"),
    ("baud_rate: 0\n", ""),
    ("baud_rate: -5\n", ""),
    ("baud_rate: abc\n", ""),
    ("baud_rate: true\n", "baud=1"),
    ("baud_rate: 1e30\n", ""),
    ("baud_rate: \"9600.0\"\n", ""),
    ("invert_sliders: \n", ""),
    ("invert_sliders: y\n", "invert"),
    ("invert_sliders: On\n", "invert"),
    ("invert_sliders: yEs\n", ""),
    ("invert_sliders: 1\n", "invert"),
    ("invert_sliders: 1.0\n", ""),
    ("invert_sliders: \"true\"\n", "invert"),
    ("invert_sliders: \"yes\"\n", ""),
    ("invert_sliders: \"1\"\n", "invert"),
    ("invert_sliders: [true]\n", ""),
    ("noise_reduction: no\n", "noise=false"),
    ("audio_switch:\n  slider: 1\n  high_device: a\n", ""),
    ("audio_switch:\n  slider: \"1\"\n  high_device: \" a \"\n  low_device: b\n  notify: \"true\"\n", "switch=1/a/b/true"),
    ("audio_switch:\n  slider: x\n  high_device: a\n  low_device: b\n", "switch=0/a/b/false"),
    ("audio_switch:\n  slider: -1\n  high_device: a\n  low_device: b\n", ""),
    ("audio_switch:\n  slider:\n  high_device: a\n  low_device: b\n", ""),
    ("audio_switch:\n  slider: 1\n  high_device: \"  \"\n  low_device: b\n", ""),
    ("audio_switch:\n  high_device: a\n  low_device: b\n", ""),
    ("audio_switch:\n  slider: 0\n  high_device: 1\n  low_device: yes\n  notify: 1\n", "switch=0/1/true/true"),
    ("audio_switch:\n  slider: 1.9\n  high_device: a\n  low_device: b\n", "switch=1/a/b/false"),
    ("audio_switch: 5\n", ""),
    ("audio_switch: {}\naudio_switch.slider: 1\naudio_switch.high_device: a\naudio_switch.low_device: b\n", "switch=1/a/b/false"),
];

#[test]
fn reads_yaml_like_the_go_version() {
    for (yaml, expected) in SAME_AS_GO {
        assert_eq!(describe(yaml.as_bytes()), *expected, "{yaml}");
        let crlf = yaml.replace('\n', "\r\n");
        assert_eq!(describe(crlf.as_bytes()), *expected, "with CRLF: {yaml}");
    }
}

const EXAMPLE_CONFIG: &str = r#"# process names are case-insensitive
# you can use 'master' to indicate the master channel, or a list of process names to create a group
# you can use 'mic' to control your mic input level (uses the default recording device)
# you can use 'deej.unmapped' to control all apps that aren't bound to any slider (this ignores master, system, mic and device-targeting sessions)
# windows only - you can use 'deej.current' to control the currently active app (whether full-screen or not)
# windows only - you can use a device's full name, i.e. "Speakers (Realtek High Definition Audio)", to bind it. this works for both output and input devices
# windows only - you can use 'system' to control the "system sounds" volume
# important: slider indexes start at 0, regardless of which analog pins you're using!
slider_mapping:
  0: discord.exe
  1: deej.unmapped
  2: mic
  3:
    - firefox.exe
    - zen.exe
  4:
    - Cider.exe
    - spotify.exe
    - AppleMusic.exe
    - AMPLibraryAgent.exe

# use a slider as a 2-position default audio output switcher (30%-70% deadzone)
# 100% (>= 70%) switches to high_device, 0% (<= 30%) switches to low_device
audio_switch:
  slider: 5
  high_device: Speakers (Yeti Classic)
  low_device: Speakers (Realtek(R) Audio)
  notify: false

# set this to true if you want the controls inverted (i.e. top is 0%, bottom is 100%)
invert_sliders: false

# settings for connecting to the arduino board
# use "auto" to auto-detect CH340/Arduino boards, or set an explicit port like COM3
com_port: auto
baud_rate: 9600

# adjust the amount of signal noise reduction depending on your hardware quality
# supported values are "low" (excellent hardware), "default" (regular hardware) or "high" (bad, noisy hardware)
noise_reduction: default
"#;

const DEFAULT_CONFIG: &str = r#"# process names are case-insensitive
# you can use 'master' to indicate the master channel, or a list of process names to create a group
# you can use 'mic' to control your mic input level (uses the default recording device)
# you can use 'deej.unmapped' to control all apps that aren't bound to any slider (this ignores master, system, mic and device-targeting sessions)
# windows only - you can use 'deej.current' to control the currently active app (whether full-screen or not)
# windows only - you can use a device's full name, i.e. "Speakers (Realtek High Definition Audio)", to bind it. this works for both output and input devices
# windows only - you can use 'system' to control the "system sounds" volume
# important: slider indexes start at 0, regardless of which analog pins you're using!
slider_mapping:
  0: master
  1: chrome.exe
  2: spotify.exe
  3:
    - pathofexile_x64.exe
    - rocketleague.exe
  4: discord.exe

# set this to true if you want the controls inverted (i.e. top is 0%, bottom is 100%)
invert_sliders: false

# settings for connecting to the arduino board
com_port: COM4
baud_rate: 9600

# adjust the amount of signal noise reduction depending on your hardware quality
# supported values are "low" (excellent hardware), "default" (regular hardware) or "high" (bad, noisy hardware)
noise_reduction: default
"#;

#[test]
fn reads_shipped_configs_in_every_encoding() {
    let example = "0=discord.exe; 1=deej.unmapped; 2=mic; 3=firefox.exe|zen.exe; \
        4=Cider.exe|spotify.exe|AppleMusic.exe|AMPLibraryAgent.exe; com=auto; noise=default; \
        switch=5/Speakers (Yeti Classic)/Speakers (Realtek(R) Audio)/false";
    let default = "0=master; 1=chrome.exe; 2=spotify.exe; \
        3=pathofexile_x64.exe|rocketleague.exe; 4=discord.exe; noise=default";
    for (text, expected) in [(EXAMPLE_CONFIG, example), (DEFAULT_CONFIG, default)] {
        assert_eq!(describe(text.as_bytes()), expected);
        assert_eq!(describe(text.replace('\n', "\r\n").as_bytes()), expected);

        let with_bom = format!("\u{feff}{text}");
        assert_eq!(describe(with_bom.as_bytes()), expected);
        let utf16_le: Vec<u8> = with_bom.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(describe(&utf16_le), expected);
        let utf16_be: Vec<u8> = with_bom.encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert_eq!(describe(&utf16_be), expected);
    }
    assert_eq!(describe(b"com_port: \xe4\n"), "error");
}

#[test]
fn adds_new_targets_from_preferences() {
    let user = yaml::parse(b"slider_mapping: {0: a, 1: [b, c], 2: }").unwrap();
    let internal =
        yaml::parse(b"com_port: COM9\nslider_mapping: {0: [a, x, x], 2: w, 5: ['', z]}").unwrap();
    let config = populate(&user, &internal, &Logger::nop());
    let expected: SliderMapping = [
        (0, vec!["a", "x", "x"]),
        (1, vec!["b", "c"]),
        (2, vec!["w"]),
        (5, vec!["z"]),
    ]
    .map(|(slider, targets)| (slider, targets.into_iter().map(String::from).collect()))
    .into();
    assert_eq!(config.slider_mapping, expected);
    assert_eq!(config.com_port, "COM4");
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("deej-config-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.0.join(name), text).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Forwards notification titles.
struct Titles(Mutex<Sender<String>>);

impl Notifier for Titles {
    fn notify(&self, title: &str, _message: &str) {
        let _ = self.0.lock().unwrap().send(title.to_owned());
    }
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn config_file(dir: &TempDir, logger: &Logger) -> (ConfigFile, Receiver<String>) {
    let (sender, titles) = channel();
    (
        ConfigFile::new(&dir.0, logger, Arc::new(Titles(Mutex::new(sender)))),
        titles,
    )
}

#[test]
fn load_reports_problems_and_keeps_old_values() {
    let dir = TempDir::new("load");
    let log = LogBuffer::default();
    let (file, titles) = config_file(&dir, &Logger::plain(Box::new(log.clone())));

    let error = file.load().unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "config file doesn't exist: config.yaml"
    );
    assert_eq!(titles.try_recv().unwrap(), "Can't find configuration!");

    dir.write(USER_CONFIG, EXAMPLE_CONFIG);
    file.load().unwrap();
    let loaded = file.shared().get();
    assert_eq!(loaded.com_port, "auto");
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("Loaded config successfully\n"), "{text}");
    // As logged by Go.
    let values = r#"Config values	{"sliderMapping": "<5 sliders mapped to 9 targets>", "audioSwitch": {"Enabled":true,"Slider":5,"HighDevice":"Speakers (Yeti Classic)","LowDevice":"Speakers (Realtek(R) Audio)","Notify":false}, "connectionInfo": {"COMPort":"auto","BaudRate":9600}, "invertSliders": false}"#;
    assert!(text.contains(values), "{text}");

    dir.write(USER_CONFIG, "com_port: [");
    let error = file.load().unwrap_err();
    assert!(format!("{error:#}").starts_with("read user config: While parsing config: yaml: "));
    assert_eq!(titles.try_recv().unwrap(), "Invalid configuration!");
    assert_eq!(file.shared().get(), loaded);
}

/// A socket exists but can't be read, even by root.
#[cfg(unix)]
#[test]
fn load_tells_unreadable_from_invalid() {
    let dir = TempDir::new("unreadable");
    let _socket = std::os::unix::net::UnixListener::bind(dir.0.join(USER_CONFIG)).unwrap();
    let (file, titles) = config_file(&dir, &Logger::nop());
    file.load().unwrap_err();
    assert_eq!(titles.try_recv().unwrap(), "Error loading configuration!");
}

#[test]
fn live_reload() {
    const TIMEOUT: Duration = Duration::from_secs(10);
    let dir = TempDir::new("reload");
    dir.write(USER_CONFIG, "com_port: COM1");
    let (file, titles) = config_file(&dir, &Logger::nop());
    file.load().unwrap();
    let shared = file.shared();

    let (sender, reloads) = channel();
    let on_reload = {
        let shared = shared.clone();
        move || sender.send(shared.get().com_port.clone()).unwrap()
    };
    let watcher = file.watch(Box::new(on_reload)).unwrap();
    // A slow machine may reload more than once per save, so wait for the wanted value.
    let wait_for = |port| while reloads.recv_timeout(TIMEOUT).unwrap() != port {};

    dir.write(USER_CONFIG, "com_port: COM2");
    wait_for("COM2");
    // Within the cooldown, the way many editors save.
    dir.write("config.tmp", "com_port: COM3");
    fs::rename(dir.0.join("config.tmp"), dir.0.join(USER_CONFIG)).unwrap();
    wait_for("COM3");

    dir.write(USER_CONFIG, "com_port: [");
    while titles.recv_timeout(TIMEOUT).unwrap() != "Invalid configuration!" {}
    assert_eq!(shared.get().com_port, "COM3");

    // Reading the file must not count as a change.
    let quiet = MIN_TIME_BETWEEN_RELOADS + Duration::from_millis(200);
    assert!((0..5).any(|_| titles.recv_timeout(quiet) == Err(RecvTimeoutError::Timeout)));

    // The thread owns the sender, so this sees it end.
    drop(watcher);
    assert_eq!(
        reloads.recv_timeout(TIMEOUT),
        Err(RecvTimeoutError::Disconnected)
    );
}

#[test]
fn watch_failure_only_turns_live_reload_off() {
    let dir = TempDir::new("gone");
    let (file, _titles) = config_file(&dir, &Logger::nop());
    drop(dir);
    assert!(file.watch(Box::new(|| {})).unwrap()._watcher.is_none());
}
