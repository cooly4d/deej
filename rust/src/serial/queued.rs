//! A serial port that only ever asks the driver for bytes it already has.
//! See `port_windows.rs` for why that matters.

use std::io::{self, Read};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

/// An open, configured serial port. Dropping it closes it as well.
pub trait Device: Send {
    /// How many received bytes are waiting. Fails when the board is gone.
    fn queued(&mut self) -> io::Result<usize>;
    /// Only called with a non-empty buffer no longer than what `queued` just returned.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn close(self: Box<Self>) -> io::Result<()>;
}

/// Lets one thread read while any other closes.
pub struct QueuedPort {
    /// Held during every device call, so the handle is never closed under a status check or read.
    device: Mutex<Option<Box<dyn Device>>>,
    poll_interval: Duration,
}

impl QueuedPort {
    pub fn new(device: Box<dyn Device>, poll_interval: Duration) -> Self {
        Self {
            device: Mutex::new(Some(device)),
            poll_interval,
        }
    }

    fn device(&self) -> MutexGuard<'_, Option<Box<dyn Device>>> {
        self.device.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_open(&self) -> bool {
        self.device().is_some()
    }

    /// Does nothing when already closed. A waiting reader notices at its next poll.
    pub fn close(&self) -> io::Result<()> {
        match self.device().take() {
            Some(device) => device.close(),
            None => Ok(()),
        }
    }

    /// Returns 0 when nothing is queued.
    fn read_available(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut guard = self.device();
        let Some(device) = guard.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "serial port closed",
            ));
        };
        let n = device.queued()?.min(buf.len());
        if n == 0 {
            return Ok(0);
        }
        device.read(&mut buf[..n])
    }
}

impl Read for &QueuedPort {
    /// Waits here between polls, not in the driver. An empty queue (including a board reset) is
    /// not an end of file, so a partly received line stays buffered in the caller.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            // Not a timed lock wait: on Windows only `sleep` is precise enough for 16 ms.
            thread::sleep(self.poll_interval);
            match self.read_available(buf)? {
                0 => {}
                n => return Ok(n),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};

    #[derive(Default)]
    struct Counts {
        reads: AtomicUsize,
        closes: AtomicUsize,
    }

    /// Each input is what one status check finds queued. Disconnects when they run out.
    struct FakeDevice {
        input: VecDeque<&'static [u8]>,
        counts: Arc<Counts>,
        /// Announces a read, then blocks it until released.
        gate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    }

    impl Device for FakeDevice {
        fn queued(&mut self) -> io::Result<usize> {
            let n = self.input.front().ok_or(io::ErrorKind::BrokenPipe)?.len();
            if n == 0 {
                self.input.pop_front();
            }
            Ok(n)
        }

        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.counts.reads.fetch_add(1, Ordering::SeqCst);
            let queued = self.input.front_mut().expect("read without queued data");
            assert!(
                !buf.is_empty() && buf.len() <= queued.len(),
                "read of unavailable data"
            );
            if let Some((started, release)) = &self.gate {
                started.send(()).unwrap();
                release.recv().unwrap();
            }
            queued.read(buf)
        }

        fn close(self: Box<Self>) -> io::Result<()> {
            self.counts.closes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn port(input: &[&'static [u8]], poll: Duration) -> (QueuedPort, Arc<Counts>) {
        let counts = Arc::new(Counts::default());
        let input = input.iter().copied().collect();
        let device = FakeDevice {
            input,
            counts: counts.clone(),
            gate: None,
        };
        (QueuedPort::new(Box::new(device), poll), counts)
    }

    #[test]
    fn joins_split_frames_and_reports_disconnect() {
        let input: [&[u8]; 5] = [b"", b"1|2|3", b"", b"|4|5|6\r", b"\n7|8\r\n"];
        let (port, counts) = port(&input, Duration::from_millis(1));
        let mut reader = BufReader::new(&port);
        for want in ["1|2|3|4|5|6\r\n", "7|8\r\n"] {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, want);
        }
        let err = reader.read_line(&mut String::new()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(counts.reads.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn close_waits_for_a_running_read_and_happens_once() {
        let counts = Arc::new(Counts::default());
        let (started_tx, started) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let device = FakeDevice {
            input: VecDeque::from([&b"abc"[..]]),
            counts: counts.clone(),
            gate: Some((started_tx, release_rx)),
        };
        let port = QueuedPort::new(Box::new(device), Duration::ZERO);
        thread::scope(|s| {
            let reader = s.spawn(|| {
                let mut buf = [0; 2];
                (port.read_available(&mut buf).unwrap(), buf)
            });
            started.recv().unwrap();
            assert!(
                port.device.try_lock().is_err(),
                "handle exposed to close during read"
            );
            let closer = s.spawn(|| port.close());
            thread::sleep(Duration::from_millis(20));
            assert_eq!(counts.closes.load(Ordering::SeqCst), 0);
            release.send(()).unwrap();
            assert_eq!(
                reader.join().unwrap(),
                (2, *b"ab"),
                "read capped to the buffer"
            );
            closer.join().unwrap().unwrap();
        });
        port.close().unwrap();
        assert_eq!(counts.closes.load(Ordering::SeqCst), 1);
        let err = port.read_available(&mut [0; 4]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
        assert_eq!(counts.reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn close_stops_an_idle_reader() {
        let (port, counts) = port(&[&b""[..]; 10_000], Duration::from_millis(1));
        thread::scope(|s| {
            let reader = s.spawn(|| (&port).read(&mut [0; 1]));
            thread::sleep(Duration::from_millis(10));
            port.close().unwrap();
            assert_eq!(
                reader.join().unwrap().unwrap_err().kind(),
                io::ErrorKind::NotConnected
            );
        });
        assert_eq!(
            counts.reads.load(Ordering::SeqCst),
            0,
            "read from an empty queue"
        );
    }
}
