//! Finds the board's COM port when none is configured.

/// A port name and what it was recognised by.
pub type Match = (String, String);

#[cfg(windows)]
pub use registry::detect;

#[cfg(not(windows))]
pub fn detect() -> anyhow::Result<Match> {
    anyhow::bail!("automatic COM port detection is only supported on Windows")
}

/// Common USB-to-serial VID/PID prefixes in priority order.
#[cfg(any(windows, test))]
const KNOWN_USB_PREFIXES: [&str; 7] = [
    "VID_1A86&PID_7523", // CH340 (Nano/Uno clones)
    "VID_1A86&PID_5523", // CH341
    "VID_2341&",         // Official Arduino
    "VID_2A03&",         // Arduino.org
    "VID_0403&PID_6001", // FTDI FT232R
    "VID_10C4&PID_EA60", // Silicon Labs CP210x
    "VID_2E8A&",         // Raspberry Pi Pico / RP2040
];

/// `active` holds the uppercase names of all present ports, `usb_ids` the USB devices Windows
/// has ever seen, and `ports_of` returns the ports assigned to one of those.
#[cfg(any(windows, test))]
fn choose(
    active: &[String],
    usb_ids: &[String],
    ports_of: impl Fn(&str) -> Vec<String>,
) -> Option<Match> {
    // In priority order, so CH340 and Arduino boards win over Bluetooth ports.
    for prefix in KNOWN_USB_PREFIXES {
        for id in usb_ids
            .iter()
            .filter(|id| id.to_uppercase().starts_with(prefix))
        {
            for port in ports_of(id) {
                let port = port.trim().to_uppercase();
                if active.contains(&port) {
                    return Some((port, id.clone()));
                }
            }
        }
    }
    // With a single port on the machine there is nothing to confuse it with.
    match active {
        [port] => Some((port.clone(), "single-active-port".to_owned())),
        _ => None,
    }
}

#[cfg(windows)]
mod registry {
    use std::io;

    use anyhow::{Context, Result};
    use windows::core::{Owned, HSTRING, PWSTR};
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, WIN32_ERROR};
    use windows::Win32::System::Registry::{
        RegEnumKeyExW, RegEnumValueW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE,
        KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE, REG_SAM_FLAGS, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ,
        RRF_RT_REG_SZ,
    };

    use super::{choose, Match};

    const ACTIVE_PORTS: &str = r"HARDWARE\DEVICEMAP\SERIALCOMM";
    const USB_DEVICES: &str = r"SYSTEM\CurrentControlSet\Enum\USB";
    /// Longest value name the registry allows, plus the terminator.
    const MAX_NAME: usize = 16384;

    pub fn detect() -> Result<Match> {
        let active = active_ports().context("read active serial ports")?;
        // Without the USB list, a single port can still be used.
        let usb_ids = match active.is_empty() {
            true => Vec::new(),
            false => sub_keys(USB_DEVICES).unwrap_or_default(),
        };
        choose(&active, &usb_ids, usb_ports).context("no active Arduino/USB-serial COM port found")
    }

    fn active_ports() -> io::Result<Vec<String>> {
        let key = match open(ACTIVE_PORTS, KEY_QUERY_VALUE) {
            Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32) => {
                return Ok(Vec::new()); // no port has existed since boot
            }
            key => key?,
        };
        let names = names(|index, name, len| {
            // SAFETY: the key is open; name has room for the len characters it is said to have.
            unsafe { RegEnumValueW(*key, index, Some(name), len, None, None, None, None) }
        })?;
        let mut ports: Vec<String> = names
            .iter()
            .filter_map(|name| string_value(ACTIVE_PORTS, name))
            .map(|port| port.trim().to_uppercase())
            .filter(|port| !port.is_empty())
            .collect();
        ports.sort();
        ports.dedup();
        Ok(ports)
    }

    fn usb_ports(usb_id: &str) -> Vec<String> {
        let device = format!(r"{USB_DEVICES}\{usb_id}");
        let mut instances = sub_keys(&device).unwrap_or_default();
        instances.sort();
        instances
            .iter()
            .filter_map(|i| string_value(&format!(r"{device}\{i}\Device Parameters"), "PortName"))
            .collect()
    }

    fn sub_keys(path: &str) -> io::Result<Vec<String>> {
        let key = open(path, KEY_ENUMERATE_SUB_KEYS)?;
        names(|index, name, len| {
            // SAFETY: the key is open; name has room for the len characters it is said to have.
            unsafe { RegEnumKeyExW(*key, index, Some(name), len, None, None, None, None) }
        })
    }

    fn open(path: &str, access: REG_SAM_FLAGS) -> io::Result<Owned<HKEY>> {
        let mut key = HKEY::default();
        // SAFETY: the pointers are valid for the call.
        let result = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                &HSTRING::from(path),
                None,
                access,
                &mut key,
            )
        };
        result.ok()?;
        // SAFETY: the key was just opened and nothing else owns it.
        Ok(unsafe { Owned::new(key) })
    }

    /// Collects names from `next(index, buffer, length)` until it reports the end.
    fn names(next: impl Fn(u32, PWSTR, *mut u32) -> WIN32_ERROR) -> io::Result<Vec<String>> {
        let mut buf = vec![0u16; MAX_NAME];
        let mut names = Vec::new();
        for index in 0.. {
            let mut len = buf.len() as u32;
            let result = next(index, PWSTR(buf.as_mut_ptr()), &mut len);
            if result == ERROR_NO_MORE_ITEMS {
                break;
            }
            result.ok()?;
            names.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        Ok(names)
    }

    /// None when missing or not a string.
    fn string_value(path: &str, name: &str) -> Option<String> {
        let mut buf = [0u16; 256];
        let mut bytes = size_of_val(&buf) as u32;
        // SAFETY: the pointers are valid for the call and bytes is the size of buf.
        let result = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                &HSTRING::from(path),
                &HSTRING::from(name),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        };
        result.ok().ok()?;
        let text = buf.split(|&c| c == 0).next()?;
        Some(String::from_utf16_lossy(text))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reads_the_registry() {
            active_ports().unwrap();
            assert!(!sub_keys(r"SYSTEM\CurrentControlSet").unwrap().is_empty());
            let version = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
            assert!(string_value(version, "SystemRoot").unwrap().contains(":\\"));
            assert_eq!(string_value(version, "no such value"), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn found(active: &[&str], usb_ids: &[&str]) -> Option<Match> {
        choose(&strings(active), &strings(usb_ids), |id| {
            strings(match id {
                "VID_2341&PID_0043" => &["COM5"],
                "vid_1a86&pid_7523" => &["COM9", " com3 "],
                "VID_FFFF&PID_0001" => &["COM8"],
                _ => &[],
            })
        })
    }

    #[test]
    fn known_boards_win_in_priority_order() {
        let ids = [
            "VID_FFFF&PID_0001",
            "VID_2341&PID_0043",
            "vid_1a86&pid_7523",
        ];
        let matched = |port: &str, by: &str| Some((port.to_owned(), by.to_owned()));
        assert_eq!(
            found(&["COM3", "COM5", "COM8"], &ids),
            matched("COM3", "vid_1a86&pid_7523")
        );
        assert_eq!(
            found(&["COM5", "COM8"], &ids),
            matched("COM5", "VID_2341&PID_0043")
        );
        assert_eq!(
            found(&["COM8"], &ids),
            matched("COM8", "single-active-port")
        );
        assert_eq!(found(&["COM1", "COM8"], &ids), None);
        assert_eq!(found(&[], &ids), None);
    }
}
