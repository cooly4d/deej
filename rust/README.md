# deej in Rust

A port of the [Go client](../pkg/deej) with the same behaviour: it reads the same `config.yaml`, talks to
the same Arduino sketch, writes the same log files and works with the same launcher script. It includes a
port of the optional [Windows watchdog](../pkg/deej/scripts/windows/watchdog.md).

**Status:** builds and passes its tests on Windows and Linux in CI. Not yet tried with real hardware.

## Get it

The [Rust workflow](../.github/workflows/rust.yml) keeps a `deej-rust-windows` artifact with every run. Its
`README.txt` explains how to put it over an existing install and how to go back. There is also a
`deej-rust-linux` artifact (run `chmod +x deej-release` after unpacking).

## Build it

You need stable Rust from [rustup](https://rustup.rs), and on Windows the Visual Studio C++ build tools. Linux
needs no development packages. The scripts run from any directory and write to `rust/dist/`.

| Script | Result |
| --- | --- |
| `scripts/windows/build-dev.bat`, `scripts/linux/build-dev.sh` | `deej-dev`: debug logs in the console |
| `scripts/windows/build-release.bat`, `scripts/linux/build-release.sh` | `deej-release`: logs to `logs/`, no console window. On Windows also `deej-watchdog.exe` and `deej.pdb` |
| `build-all` in either folder | both |

For everyday work:

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo check --target x86_64-pc-windows-msvc   # checks the Windows code from Linux
```

`build.rs` reads `DEEJ_BUILD_TYPE` (`release`, `dev` or empty), and `DEEJ_GIT_COMMIT` and `DEEJ_VERSION_TAG`,
which default to what git says.

## Layout

| Path | What it does |
| --- | --- |
| `src/main.rs` | flags, logger, crash log, exit codes |
| `src/app.rs` | starts, connects and stops everything else |
| `src/config.rs` | `config.yaml`, `logs/preferences.yaml` and reloading on change |
| `src/serial/` | port detection, the connection and slider lines |
| `src/mixer.rs` | maps sliders to audio sessions, on its own thread |
| `src/audio/` | Windows (WASAPI) and Linux (PulseAudio) volume control |
| `src/tray/`, `src/notifier.rs` | tray icon and desktop notifications |
| `src/logger.rs`, `src/crash.rs` | the run log and the crash log |
| `src/watchdog.rs` | pauses the watchdog after a tray Quit |
| `src/bin/deej-watchdog.rs` | the watchdog itself, a separate program |
| `src/types.rs`, `src/util.rs` | shared types and volume math |

## Use it on Windows

Rename `deej-release.exe` to `deej.exe` and put it beside `config.yaml`. Keep `deej.pdb` there too if you
want function names in `logs/deej-crash.log`. It only fits the release build it came with.

The watchdog and [`start-deej.ps1`](../pkg/deej/scripts/windows/start-deej.ps1) go in the same folder. The launcher
is used as it is, there is no separate Rust copy. Setup and behaviour are described in
[watchdog.md](../pkg/deej/scripts/windows/watchdog.md). Skip the `gcc` step there, `build-release.bat` already builds
the watchdog.

To switch back, quit deej from the tray, end `deej-watchdog.exe` and restore the Go `deej.exe`. The C and Rust
watchdogs are interchangeable. Nothing else needs to change.

## Differences from the Go version

Meant to be better, or unavoidable. Everything else should match.

**Safety and stability**

- All audio work runs on one thread that joins COM once. Go joined and left COM for every scan while the sessions
  stayed in use on other threads.
- All connecting and reading of the serial port runs on one thread, so a config reload can no longer race with a
  reconnect. The CH340 workaround is unchanged: zero-wait timeouts that are read back and checked, polling every
  16 ms, and reads of already queued bytes only.
- If a changed config points to a busy port, deej keeps retrying in the background. Go gave up until the next save.
- After losing the PulseAudio server on Linux, the next scan connects again.
- Stopping takes 5 seconds at most. If a driver or audio call hangs, deej exits with code 1 instead of hanging too.
- Native faults on Windows are logged to `logs/deej-crash.log` as well, and also exit with code 2.
- `deej.current` no longer crashes when a process disappears during the lookup.

**Config**

- Saves that replace `config.yaml` (as many editors do) trigger a reload, and a second save within half a second is
  loaded afterwards instead of being ignored. Each reload updates `deej.unmapped`, even right after a scan.
- `config.json`, `config.toml` and similar files are ignored. Go preferred them over `config.yaml`.
- A few exotic YAML forms are read differently, for example a quoted string continued on a less indented line.

**Desktop**

- Notifications on Windows no longer start a PowerShell process. Windows versions before 10 get none.
- If the Windows taskbar isn't ready yet, the tray icon is retried every 3 seconds.
- The Linux tray uses StatusNotifierItem over D-Bus and needs no GTK. Some desktops, such as GNOME, need an
  extension to show it. The menu entries have no icons.

**Logs**

- No stack traces after warnings and errors. The wording of system, YAML and audio errors differs.
- `deej.exe` carries version info (visible in Properties, Details).
