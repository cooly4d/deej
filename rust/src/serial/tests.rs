//! Connection handling against fake ports.

use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};

/// Long enough to never pass by accident, short enough to fail a test in reasonable time.
const LONG: Duration = Duration::from_secs(5);
const MS: Duration = Duration::from_millis(1);

/// The board's side of one opened port.
struct Board {
    name: String,
    baud_rate: u32,
    link: Arc<Link>,
}

#[derive(Default)]
struct Link {
    queue: Mutex<VecDeque<u8>>,
    unplugged: AtomicBool,
    closes: AtomicUsize,
}

impl Board {
    fn send(&self, data: &str) {
        self.link.queue.lock().unwrap().extend(data.as_bytes());
    }

    fn closes(&self) -> usize {
        self.link.closes.load(SeqCst)
    }
}

/// `open_ports` proves that there is never more than one.
struct FakeDevice(Arc<Link>, Arc<AtomicUsize>);

impl Device for FakeDevice {
    fn queued(&mut self) -> io::Result<usize> {
        match self.0.queue.lock().unwrap().len() {
            0 if self.0.unplugged.load(SeqCst) => Err(io::ErrorKind::BrokenPipe.into()),
            n => Ok(n),
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        io::Read::read(&mut *self.0.queue.lock().unwrap(), buf)
    }

    fn close(self: Box<Self>) -> io::Result<()> {
        self.0.closes.fetch_add(1, SeqCst);
        self.1.fetch_sub(1, SeqCst);
        Ok(())
    }
}

struct FakeNotifier(Sender<String>);

impl Notifier for FakeNotifier {
    fn notify(&self, title: &str, message: &str) {
        let _ = self.0.send(format!("{title}: {message}"));
    }
}

struct Rig {
    serial: Arc<SerialIo>,
    config: SharedConfig,
    /// One per successful open.
    boards: Receiver<Board>,
    /// Outcomes of the next opens; succeeds when empty.
    failures: Arc<Mutex<VecDeque<io::ErrorKind>>>,
    opens: Arc<AtomicUsize>,
    moves: Receiver<(usize, f32)>,
    notifications: Receiver<String>,
}

fn intervals() -> Intervals {
    Intervals {
        poll: MS,
        busy_retry: 5 * MS,
        reconnect: 20 * MS,
        settle: 5 * MS,
    }
}

fn rig(failures: &[io::ErrorKind], intervals: Intervals) -> Rig {
    let (moves_tx, moves) = mpsc::channel();
    let on_move = move |e: SliderMoveEvent| {
        let _ = moves_tx.send((e.slider_id, e.percent_value));
    };
    rig_with(failures, intervals, Box::new(on_move), moves, || {})
}

fn rig_with(
    failures: &[io::ErrorKind],
    intervals: Intervals,
    on_move: Box<dyn Fn(SliderMoveEvent) + Send + Sync>,
    moves: Receiver<(usize, f32)>,
    before_open: impl Fn() + Send + Sync + 'static,
) -> Rig {
    let config = SharedConfig::default();
    let failures = Arc::new(Mutex::new(
        failures.iter().copied().collect::<VecDeque<_>>(),
    ));
    let opens = Arc::new(AtomicUsize::new(0));
    let open_ports = Arc::new(AtomicUsize::new(0));
    let (boards_tx, boards) = mpsc::channel();
    let (notifications_tx, notifications) = mpsc::channel();
    let open = {
        let (failures, opens) = (failures.clone(), opens.clone());
        move |name: &str, baud_rate: u32| -> Result<Box<dyn Device>> {
            opens.fetch_add(1, SeqCst);
            before_open();
            if let Some(kind) = failures.lock().unwrap().pop_front() {
                return Err(io::Error::from(kind).into());
            }
            assert_eq!(open_ports.fetch_add(1, SeqCst), 0, "two ports open at once");
            let link = Arc::new(Link::default());
            let _ = boards_tx.send(Board {
                name: name.into(),
                baud_rate,
                link: link.clone(),
            });
            Ok(Box::new(FakeDevice(link, open_ports.clone())))
        }
    };
    let notifier = Arc::new(FakeNotifier(notifications_tx));
    let serial = SerialIo::with_port(
        config.clone(),
        &Logger::nop(),
        notifier,
        true,
        on_move,
        Box::new(open),
        intervals,
    );
    Rig {
        serial,
        config,
        boards,
        failures,
        opens,
        moves,
        notifications,
    }
}

impl Rig {
    fn board(&self) -> Board {
        self.boards.recv_timeout(LONG).expect("no connection")
    }

    fn moves(&self, n: usize) -> Vec<(usize, f32)> {
        (0..n)
            .map(|_| self.moves.recv_timeout(LONG).expect("no slider move"))
            .collect()
    }

    fn reload(&self, com_port: &str, baud_rate: u32) {
        self.config.set(Config {
            com_port: com_port.into(),
            baud_rate,
            ..Config::default()
        });
        self.serial.config_reloaded();
    }

    fn assert_quiet(&self) {
        let quiet = self.moves.recv_timeout(30 * MS);
        assert_eq!(quiet, Err(RecvTimeoutError::Timeout));
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.serial.stop();
    }
}

fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < LONG, "timed out: {what}");
        thread::sleep(MS);
    }
}

use io::ErrorKind::{NotFound, PermissionDenied};

#[test]
fn port_that_stays_busy_is_an_error() {
    let rig = rig(&[PermissionDenied; 3], intervals());
    let err = rig.serial.start().unwrap_err();
    assert!(is_port_busy(&err));
    assert!(err.to_string().contains("open serial connection"));
    thread::sleep(60 * MS);
    assert_eq!(rig.opens.load(SeqCst), 3, "no background retries");

    // After a reload it does keep trying, even when the new port is busy as well.
    rig.failures.lock().unwrap().extend([PermissionDenied; 4]);
    rig.reload("COM7", 9600);
    assert_eq!(rig.board().name, "COM7");
}

#[test]
fn going_back_from_a_busy_port_reconnects_at_once() {
    let mut intervals = intervals();
    intervals.reconnect = Duration::from_secs(60);
    let rig = rig(&[], intervals);
    rig.serial.start().unwrap();
    rig.board();
    rig.failures.lock().unwrap().extend([PermissionDenied; 3]);
    rig.reload("COM7", 9600);
    while rig.opens.load(SeqCst) < 4 {
        thread::sleep(MS);
    }
    rig.reload("COM4", 9600);
    assert_eq!(rig.board().name, "COM4");
}

#[test]
fn briefly_busy_port_connects() {
    let rig = rig(&[PermissionDenied; 2], intervals());
    rig.serial.start().unwrap();
    let board = rig.board();
    assert_eq!((board.name.as_str(), board.baud_rate), ("COM4", 9600));
    assert_eq!(rig.opens.load(SeqCst), 3);
}

#[test]
fn missing_board_connects_later_without_notification() {
    // Being busy doesn't end the background retries.
    let rig = rig(&[NotFound, NotFound, PermissionDenied], intervals());
    rig.serial.start().unwrap();
    let board = rig.board();
    board.send("0|1023\r\n");
    assert_eq!(rig.moves(2), [(0, 0.0), (1, 1.0)]);
    assert!(rig.notifications.try_recv().is_err());
}

#[test]
fn lost_connection_is_restored_and_announced() {
    let rig = rig(&[], intervals());
    rig.serial.start().unwrap();
    let board = rig.board();
    board.send("0|1023\r\n51");
    rig.moves(2);
    rig.failures.lock().unwrap().push_back(NotFound);
    board.link.unplugged.store(true, SeqCst);

    let new = rig.board();
    assert_eq!(
        rig.notifications.recv_timeout(LONG).unwrap(),
        "deej reconnected: Connected to COM4."
    );
    assert_eq!(board.closes(), 1);
    // The half line of the old connection is gone, and every slider is reported again.
    new.send("0|1023\r\n");
    assert_eq!(rig.moves(2), [(0, 0.0), (1, 1.0)]);
}

#[test]
fn reload_reports_all_sliders_again_without_reconnecting() {
    let rig = rig(&[], intervals());
    rig.serial.start().unwrap();
    let board = rig.board();
    board.send("0|1023\r\n0|1023\r\n");
    rig.moves(2);
    rig.assert_quiet();
    rig.reload(" com4 ", 9600);
    rig.reload("auto", 9600);
    thread::sleep(20 * MS);
    board.send("0|1023\r\n");
    assert_eq!(rig.moves(2), [(0, 0.0), (1, 1.0)]);
    assert_eq!((rig.opens.load(SeqCst), board.closes()), (1, 0));
}

#[test]
fn reload_with_new_settings_reconnects_once() {
    let rig = rig(&[], intervals());
    rig.serial.start().unwrap();
    let old = rig.board();
    rig.reload("COM4", 115_200);
    let new = rig.board();
    assert_eq!((new.name.as_str(), new.baud_rate), ("COM4", 115_200));
    assert_eq!(old.closes(), 1);
    // Not mistaken for a lost connection.
    thread::sleep(60 * MS);
    assert_eq!((rig.opens.load(SeqCst), new.closes()), (2, 0));
    assert!(rig.notifications.try_recv().is_err());
}

#[test]
fn reload_interrupts_background_retries() {
    let rig = rig(
        &[NotFound],
        Intervals {
            reconnect: Duration::from_secs(60),
            ..intervals()
        },
    );
    rig.serial.start().unwrap();
    rig.reload("COM5", 9600);
    assert_eq!(rig.board().name, "COM5");
}

/// Blocks each open until the returned sender says to go on.
fn slow_rig() -> (Rig, Receiver<()>, Sender<()>) {
    let (opening_tx, opening) = mpsc::channel();
    let (go, go_rx) = mpsc::channel();
    let go_rx = Mutex::new(go_rx);
    let before_open = move || {
        let _ = opening_tx.send(());
        let _ = go_rx.lock().unwrap().recv();
    };
    let (moves_tx, moves) = mpsc::channel();
    let on_move = move |e: SliderMoveEvent| {
        let _ = moves_tx.send((e.slider_id, e.percent_value));
    };
    let rig = rig_with(&[], intervals(), Box::new(on_move), moves, before_open);
    (rig, opening, go)
}

#[test]
fn reload_while_connecting() {
    let (rig, opening, go) = slow_rig();
    thread::scope(|s| {
        s.spawn(|| rig.serial.start().unwrap());
        opening.recv_timeout(LONG).unwrap();
        rig.reload("COM5", 9600);
        go.send(()).unwrap();
        // The outdated port is closed unused before the new one is opened.
        let outdated = rig.board();
        assert_eq!(outdated.name, "COM4");
        opening.recv_timeout(LONG).unwrap();
        assert_eq!(outdated.closes(), 1);
        // This reload changes nothing about the port being opened.
        rig.reload("COM5", 9600);
        go.send(()).unwrap();
        let board = rig.board();
        assert_eq!(board.name, "COM5");
        board.send("0\r\n");
        rig.moves(1);
        assert_eq!((rig.opens.load(SeqCst), board.closes()), (2, 0));
    });
}

#[test]
fn stop_while_connecting_closes_the_new_port() {
    let (rig, opening, go) = slow_rig();
    thread::scope(|s| {
        let start = s.spawn(|| rig.serial.start());
        opening.recv_timeout(LONG).unwrap();
        rig.serial.stop();
        go.send(()).unwrap();
        start.join().unwrap().unwrap();
    });
    assert_eq!(rig.board().closes(), 1);
    assert_eq!(rig.opens.load(SeqCst), 1);
}

#[test]
fn stop_cuts_retry_waits_short() {
    let slow = || {
        let minute = Duration::from_secs(60);
        Intervals {
            busy_retry: minute,
            reconnect: minute,
            ..intervals()
        }
    };
    for kind in [PermissionDenied, NotFound] {
        let rig = rig(&[kind], slow());
        thread::scope(|s| {
            let start = s.spawn(|| rig.serial.start());
            wait_until("first attempt", || rig.opens.load(SeqCst) == 1);
            thread::sleep(10 * MS);
            rig.serial.stop();
            start.join().unwrap().unwrap();
        });
        // The thread, the only other owner, ends too.
        wait_until("thread end", || Arc::strong_count(&rig.serial) == 1);
        rig.reload("COM5", 9600);
        assert_eq!(rig.opens.load(SeqCst), 1);
    }
}

/// `on_move` reports the move, then blocks until the returned sender says to go on.
fn blocking_rig() -> (Rig, Sender<()>) {
    let (moves_tx, moves) = mpsc::channel();
    let (go, go_rx) = mpsc::channel();
    let go_rx = Mutex::new(go_rx);
    let on_move = move |e: SliderMoveEvent| {
        let _ = moves_tx.send((e.slider_id, e.percent_value));
        let _ = go_rx.lock().unwrap().recv();
    };
    (
        rig_with(&[], intervals(), Box::new(on_move), moves, || {}),
        go,
    )
}

#[test]
fn stop_does_not_wait_for_a_blocked_move() {
    let (rig, go) = blocking_rig();
    rig.serial.start().unwrap();
    let board = rig.board();
    board.send("0|0|0\r\n5\r\n");
    assert_eq!(rig.moves(1), [(0, 0.0)]);
    rig.serial.stop();
    assert_eq!(board.closes(), 1);
    drop(go);
    wait_until("thread end", || Arc::strong_count(&rig.serial) == 1);
    assert!(rig.moves.try_recv().is_err(), "moved after stop");
    assert_eq!((rig.opens.load(SeqCst), board.closes()), (1, 1));
}

#[test]
fn reload_during_a_blocked_move_drops_the_old_frame() {
    let (rig, go) = blocking_rig();
    rig.serial.start().unwrap();
    let old = rig.board();
    old.send("0|0|0\r\n");
    assert_eq!(rig.moves(1), [(0, 0.0)]);
    rig.reload("COM5", 9600);
    assert_eq!(old.closes(), 1);
    drop(go);
    let new = rig.board();
    new.send("1023\r\n");
    assert_eq!(rig.moves(1), [(0, 1.0)]);
}

#[test]
fn change_detection() {
    let config = |com_port: &str| Config {
        com_port: com_port.into(),
        ..Config::default()
    };
    let last = ("COM4".to_owned(), 9600);
    for same in ["COM4", " com4", "auto", " AUTO ", ""] {
        assert!(!settings_changed(&config(same), Some(&last)), "{same:?}");
    }
    assert!(settings_changed(&config("COM5"), Some(&last)));
    assert!(settings_changed(
        &config("COM4"),
        Some(&("COM4".to_owned(), 115_200))
    ));
    assert!(settings_changed(&config("COM4"), None));
}
