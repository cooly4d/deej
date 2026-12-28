//! Direct access to Windows COM ports.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};

use anyhow::{ensure, Context, Result};
use windows::core::HSTRING;
use windows::Win32::Devices::Communication::{
    ClearCommError, GetCommState, GetCommTimeouts, SetCommState, SetCommTimeouts, SetupComm,
    CLEAR_COMM_ERROR_FLAGS, COMMTIMEOUTS, COMSTAT, DCB, NOPARITY, ONESTOPBIT,
};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, OPEN_EXISTING,
};

use super::queued::Device;

/// Makes `ReadFile` return immediately, even on an empty queue.
///
/// Do not switch to a serial port crate or to other timeouts. With interval and multiplier at
/// MAXDWORD and a constant in between, as the serial library deej used to rely on sets them, a
/// read means "wait for the first byte". In that mode CH341S64.SYS 4.0.2026.2 reloads its current
/// read IRP without re-checking it for NULL at +0x48a1, which blue-screened Windows (0xD1, address
/// 0x38) four times between 2026-12-08 and 2026-12-20. Zero multiplier and constant return
/// immediately and never reach that instruction. On top of that, `queued.rs` only reads bytes that
/// have already arrived.
/// <https://learn.microsoft.com/windows/win32/api/winbase/ns-winbase-commtimeouts>
const IMMEDIATE_TIMEOUTS: COMMTIMEOUTS = COMMTIMEOUTS {
    ReadIntervalTimeout: u32::MAX,
    ReadTotalTimeoutMultiplier: 0,
    ReadTotalTimeoutConstant: 0,
    WriteTotalTimeoutMultiplier: 0,
    WriteTotalTimeoutConstant: 0,
};

pub fn open(name: &str, baud_rate: u32) -> Result<Box<dyn Device>> {
    // Windows would silently cut the name off there.
    ensure!(!name.contains('\0'), "invalid port name");
    let path = if name.starts_with('\\') {
        name.to_owned()
    } else {
        format!(r"\\.\{name}")
    };
    // Exclusive and synchronous: no overlapped operation can outlive a ReadFile call.
    // SAFETY: the path outlives the call; the other arguments are plain values.
    let handle = unsafe {
        CreateFileW(
            &HSTRING::from(path),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    // This conversion unwraps the HRESULT, so ErrorKind is right (see `is_port_busy`).
    .map_err(io::Error::from)?;
    // SAFETY: the handle is valid and nothing else owns it.
    let device = ComDevice(unsafe { OwnedHandle::from_raw_handle(handle.0) });
    configure(device.handle(), baud_rate)?;
    Ok(Box::new(device))
}

/// 8N1 with DTR on and no flow control.
fn configure(handle: HANDLE, baud_rate: u32) -> Result<()> {
    const BINARY_MODE: u32 = 1; // fBinary, bit 0
    const DTR_ENABLE: u32 = 1 << 4; // fDtrControl = DTR_CONTROL_ENABLE, bits 4 and 5

    let mut dcb = DCB {
        DCBlength: size_of::<DCB>() as u32,
        ..Default::default()
    };
    // SAFETY: the handle is open and dcb is a valid DCB with its length set.
    unsafe { GetCommState(handle, &mut dcb) }
        .map_err(io::Error::from)
        .context("get serial settings")?;
    dcb.BaudRate = baud_rate;
    dcb.ByteSize = 8;
    dcb._bitfield = BINARY_MODE | DTR_ENABLE;
    dcb.Parity = NOPARITY;
    dcb.StopBits = ONESTOPBIT;
    // SAFETY: as above.
    unsafe { SetCommState(handle, &dcb) }
        .map_err(io::Error::from)
        .context("set serial settings")?;
    // SAFETY: the handle is open.
    unsafe { SetupComm(handle, 4096, 64) }
        .map_err(io::Error::from)
        .context("set serial buffers")?;
    // SAFETY: the handle is open and the pointer is valid for the call.
    unsafe { SetCommTimeouts(handle, &IMMEDIATE_TIMEOUTS) }
        .map_err(io::Error::from)
        .context("set immediate reads")?;
    let mut got = COMMTIMEOUTS::default();
    // SAFETY: the handle is open and the pointer is valid for the call.
    unsafe { GetCommTimeouts(handle, &mut got) }
        .map_err(io::Error::from)
        .context("verify immediate reads")?;
    ensure!(
        got == IMMEDIATE_TIMEOUTS,
        "serial driver did not accept immediate reads: {got:?}"
    );
    Ok(())
}

struct ComDevice(OwnedHandle);

impl ComDevice {
    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }
}

impl Device for ComDevice {
    fn queued(&mut self) -> io::Result<usize> {
        let mut flags = CLEAR_COMM_ERROR_FLAGS::default();
        let mut status = COMSTAT::default();
        // SAFETY: the handle is open and both pointers are valid for the call.
        unsafe { ClearCommError(self.handle(), Some(&mut flags), Some(&mut status)) }?;
        Ok(status.cbInQue as usize)
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut n = 0;
        // SAFETY: the handle is open and synchronous, so buf and n are not used after the call.
        unsafe { ReadFile(self.handle(), Some(buf), Some(&mut n), None) }?;
        Ok(n as usize)
    }

    fn close(self: Box<Self>) -> io::Result<()> {
        // SAFETY: into_raw_handle gives up ownership, so this is the only close.
        unsafe { CloseHandle(HANDLE(self.0.into_raw_handle())) }?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::ERROR_ACCESS_DENIED;

    #[test]
    fn reads_never_wait_for_a_future_byte() {
        assert_eq!(IMMEDIATE_TIMEOUTS.ReadIntervalTimeout, u32::MAX);
        assert_eq!(IMMEDIATE_TIMEOUTS.ReadTotalTimeoutMultiplier, 0);
        assert_eq!(IMMEDIATE_TIMEOUTS.ReadTotalTimeoutConstant, 0);
    }

    #[test]
    fn errors_keep_their_kind() {
        let err = open("COM_missing", 9600)
            .err()
            .expect("port must not exist");
        let err = err.downcast_ref::<io::Error>().expect("an io::Error");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        let busy = windows::core::Error::from(ERROR_ACCESS_DENIED);
        assert_eq!(
            io::Error::from(busy).kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
