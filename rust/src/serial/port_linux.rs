//! Linux serial ports through termios2, which accepts any baud rate.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result};

use super::queued::Device;

pub fn open(name: &str, baud_rate: u32) -> Result<Box<dyn Device>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(name)?;
    configure(&file, baud_rate).context("set serial settings")?;
    Ok(Box::new(TtyDevice(file)))
}

/// Raw 8N1 without flow control.
fn configure(file: &File, baud_rate: u32) -> io::Result<()> {
    // SAFETY: all-zero is a valid termios2.
    let mut settings: libc::termios2 = unsafe { std::mem::zeroed() };
    settings.c_cflag = libc::CLOCAL | libc::CREAD | libc::BOTHER | libc::CS8;
    settings.c_ispeed = baud_rate;
    settings.c_ospeed = baud_rate;
    settings.c_cc[libc::VMIN] = 1;
    // SAFETY: the descriptor is open and TCSETS2 reads one termios2.
    check(unsafe { libc::ioctl(file.as_raw_fd(), libc::TCSETS2, &settings) })
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The descriptor stays non-blocking: if another process takes the queued bytes first,
/// a read must not hang while `QueuedPort` holds its lock.
struct TtyDevice(File);

impl Device for TtyDevice {
    fn queued(&mut self) -> io::Result<usize> {
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd; a zero timeout never waits.
        check(unsafe { libc::poll(&mut poll, 1, 0) })?;
        let mut n: libc::c_int = 0;
        // SAFETY: the descriptor is open and FIONREAD writes one int.
        check(unsafe { libc::ioctl(self.0.as_raw_fd(), libc::FIONREAD, &mut n) })?;
        // FIONREAD alone may report an unplugged board as an empty queue.
        if n == 0 && poll.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(n as usize)
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(0),
            result => result,
        }
    }

    fn close(self: Box<Self>) -> io::Result<()> {
        // SAFETY: into_raw_fd gives up ownership, so this is the only close.
        check(unsafe { libc::close(self.0.into_raw_fd()) })
    }
}

#[cfg(test)]
mod tests {
    use super::super::queued::QueuedPort;
    use super::*;
    use std::ffi::CStr;
    use std::io::{BufRead, BufReader, Write};
    use std::os::fd::FromRawFd;
    use std::ptr::null_mut;
    use std::time::Duration;

    /// Returns the board's side, and the port's name with a descriptor that keeps it alive.
    fn pty() -> (File, File, String) {
        let (mut master, mut slave) = (0, 0);
        let mut name = [0; 64];
        // SAFETY: the pointers are valid; the name buffer is larger than any /dev/pts path;
        // both descriptors are new and owned by nobody else.
        unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    name.as_mut_ptr(),
                    null_mut(),
                    null_mut()
                ),
                0
            );
            let name = CStr::from_ptr(name.as_ptr()).to_str().unwrap().to_owned();
            (File::from_raw_fd(master), File::from_raw_fd(slave), name)
        }
    }

    #[test]
    fn reads_raw_lines_until_hang_up() {
        let (mut board, keep, name) = pty();
        let port = QueuedPort::new(open(&name, 9600).unwrap(), Duration::from_millis(1));
        drop(keep);
        let mut reader = BufReader::new(&port);
        let mut line = Vec::new();
        for want in ["1|2\r\n", "\r\n", "1023|0\r\n"] {
            board.write_all(want.as_bytes()).unwrap();
            line.clear();
            reader.read_until(b'\n', &mut line).unwrap();
            assert_eq!(line, want.as_bytes());
        }
        drop(board);
        assert!(reader.read_until(b'\n', &mut line).is_err());
        port.close().unwrap();
    }

    #[test]
    fn close_stops_an_idle_reader() {
        let (_board, _keep, name) = pty();
        let port = QueuedPort::new(open(&name, 9600).unwrap(), Duration::from_millis(1));
        std::thread::scope(|s| {
            let reader = s.spawn(|| (&port).read(&mut [0; 8]));
            std::thread::sleep(Duration::from_millis(10));
            port.close().unwrap();
            assert_eq!(
                reader.join().unwrap().unwrap_err().kind(),
                io::ErrorKind::NotConnected
            );
        });
    }

    #[test]
    fn sets_uncommon_baud_rates() {
        let (_board, keep, name) = pty();
        let _device = open(&name, 250_000).unwrap();
        // SAFETY: all-zero is a valid termios2, and TCGETS2 fills one in.
        let settings = unsafe {
            let mut settings: libc::termios2 = std::mem::zeroed();
            check(libc::ioctl(keep.as_raw_fd(), libc::TCGETS2, &mut settings)).unwrap();
            settings
        };
        assert_eq!((settings.c_ispeed, settings.c_ospeed), (250_000, 250_000));
    }

    #[test]
    fn errors_keep_their_kind() {
        let err = open("/dev/does-not-exist", 9600).err().unwrap();
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(open("/dev/null", 9600).is_err(), "not a serial port");
    }
}
