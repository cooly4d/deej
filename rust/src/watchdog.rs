//! The app's side of the contract with the optional Windows watchdog.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};

/// Creates or removes `.deej-paused` next to the executable. Does nothing without a watchdog there.
///
/// Only an explicit Quit from the tray pauses automatic launches.
pub fn set_paused(paused: bool) -> Result<()> {
    let exe = std::env::current_exe().context("find own executable")?;
    let dir = exe.parent().context("find own directory")?;
    set_paused_in(dir, paused)
}

/// Same, for a given install directory. Split out for tests.
pub fn set_paused_in(dir: &Path, paused: bool) -> Result<()> {
    if let Ok(false) = dir.join("deej-watchdog.exe").try_exists() {
        return Ok(());
    }
    let marker = dir.join(".deej-paused");
    if paused {
        return std::fs::write(marker, "").context("create pause marker");
    }
    match std::fs::remove_file(marker) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).context("remove pause marker"),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_exists_only_beside_a_watchdog() {
        let dir = std::env::temp_dir().join(format!("deej-watchdog-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join(".deej-paused");

        set_paused_in(&dir, true).unwrap();
        assert!(!marker.exists());

        std::fs::write(dir.join("deej-watchdog.exe"), "").unwrap();
        set_paused_in(&dir, false).unwrap();
        set_paused_in(&dir, true).unwrap();
        set_paused_in(&dir, true).unwrap();
        assert_eq!(std::fs::read(&marker).unwrap(), b"");
        set_paused_in(&dir, false).unwrap();
        assert!(!marker.exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
