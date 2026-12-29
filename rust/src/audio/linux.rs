//! PulseAudio backend (also PipeWire, through its PulseAudio server).
//!
//! Speaks the native protocol over one blocking connection: send a request, wait for its reply.

use std::cell::RefCell;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use pulseaudio::protocol::{
    encode_command_message, read_descriptor, AuthParams, AuthReply, ChannelMap, ChannelVolume,
    Command, CommandTag, GetSinkInfo, GetSourceInfo, Prop, Props, ProtocolError, PulseError,
    SampleSpec, SetDeviceVolumeParams, SetStreamVolumeParams, SinkInputInfo, TagStructRead,
    TagStructReader, Volume,
};

use crate::logger::Logger;
use crate::types::{AudioBackend, OutputSwitch, Session};
use crate::{debug, warn};

/// Normal PulseAudio volume (100%).
const MAX_VOLUME: f32 = 0x10000 as f32;

/// How long connecting, or any single read or write, may block.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// The newest protocol version we ask for. From 21 on, sink inputs carry a stream format, and the
/// crate rejects the whole list when it doesn't know one of them (e.g. TrueHD passthrough).
const PROTOCOL_VERSION: u16 = 20;

/// Same limit as PulseAudio itself. Anything larger means we are reading garbage.
const MAX_PACKET_SIZE: u32 = 16 * 1024 * 1024;

/// Encoded size of the command tag and sequence number that start each packet.
const PACKET_HEADER_SIZE: usize = 10;

/// Call on the thread that will use the backend.
pub fn new_backend(logger: &Logger) -> Result<Box<dyn AudioBackend>> {
    let servers = std::env::var("PULSE_SERVER").unwrap_or_else(|_| default_server());
    let backend = PulseBackend::new(logger, servers, read_cookie)?;
    Ok(Box::new(backend))
}

fn connect(logger: &Logger, servers: &str, cookie: fn() -> Result<Vec<u8>>) -> Result<Client> {
    let mut client = Client::connect(servers, cookie)
        .inspect_err(|e| warn!(logger, "Failed to establish PulseAudio connection", "error" => e))
        .context("establish PulseAudio connection")?;

    let mut props = Props::new();
    props.set(Prop::ApplicationName, c"deej");
    client.request(&Command::SetClientName(props))?;
    Ok(client)
}

struct PulseBackend {
    logger: Logger,
    session_logger: Logger,
    servers: String,
    cookie: fn() -> Result<Vec<u8>>,
    client: Rc<RefCell<Client>>,
}

impl PulseBackend {
    fn new(logger: &Logger, servers: String, cookie: fn() -> Result<Vec<u8>>) -> Result<Self> {
        let client = connect(logger, &servers, cookie)?;
        let backend = Self {
            logger: logger.named("session_finder"),
            session_logger: logger.named("sessions"),
            servers,
            cookie,
            client: Rc::new(RefCell::new(client)),
        };
        debug!(backend.logger, "Created PA session finder instance");
        Ok(backend)
    }

    fn master_sink_session(&self) -> Result<PulseSession> {
        let request = Command::GetSinkInfo(GetSinkInfo::default());
        let sink: DeviceInfo = self
            .query(&request)
            .inspect_err(|e| warn!(self.logger, "Failed to get master sink info", "error" => e))
            .context("get master sink info")?;
        Ok(self.session("master", Target::Sink(sink.index), sink.channels))
    }

    fn master_source_session(&self) -> Result<PulseSession> {
        let request = Command::GetSourceInfo(GetSourceInfo::default());
        let source: DeviceInfo = self
            .query(&request)
            .inspect_err(|e| warn!(self.logger, "Failed to get master source info", "error" => e))
            .context("get master source info")?;
        Ok(self.session("mic", Target::Source(source.index), source.channels))
    }

    fn add_sink_input_sessions(&self, sessions: &mut Vec<Box<dyn Session>>) -> Result<()> {
        let inputs: Vec<SinkInputInfo> = self
            .query(&Command::GetSinkInputInfoList)
            .inspect_err(|e| warn!(self.logger, "Failed to get sink input list", "error" => e))
            .context("get sink input list")?;

        for input in inputs {
            let Some(name) = input.props.get(Prop::ApplicationProcessBinary) else {
                warn!(self.logger, "Failed to get sink input's process name", "sinkInputIndex" => input.index);
                continue;
            };
            let name = String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name));
            let target = Target::SinkInput(input.index);
            sessions.push(Box::new(self.session(
                &name,
                target,
                input.sample_spec.channels,
            )));
        }
        Ok(())
    }

    fn query<T: TagStructRead>(&self, command: &Command) -> Result<T> {
        self.client.borrow_mut().query(command)
    }

    fn session(&self, name: &str, target: Target, channels: u8) -> PulseSession {
        let key = name.to_lowercase();
        let session = PulseSession {
            // a self-identifying logger name, e.g. deej.sessions.chrome
            logger: self.session_logger.named(&key),
            client: self.client.clone(),
            target,
            channels,
            key,
            description: name.to_owned(),
        };
        debug!(session.logger, "Created audio session instance",
            "session" => format_args!("<session: {name}, vol: {:.2}>", session.volume()));
        session
    }

    fn scan(&self) -> Result<Vec<Box<dyn Session>>> {
        let mut sessions: Vec<Box<dyn Session>> = Vec::new();

        match self.master_sink_session() {
            Ok(session) => sessions.push(Box::new(session)),
            Err(e) => warn!(self.logger, "Failed to get master audio sink session", "error" => &e),
        }
        match self.master_source_session() {
            Ok(session) => sessions.push(Box::new(session)),
            Err(e) => {
                warn!(self.logger, "Failed to get master audio source session", "error" => &e)
            }
        }
        self.add_sink_input_sessions(&mut sessions)
            .inspect_err(|e| warn!(self.logger, "Failed to enumerate audio sessions", "error" => e))
            .context("enumerate audio sessions")?;

        Ok(sessions)
    }
}

impl AudioBackend for PulseBackend {
    fn get_all_sessions(&mut self) -> Result<Vec<Box<dyn Session>>> {
        let sessions = self.scan();
        if sessions.is_ok() || self.client.borrow().stream.is_some() {
            return sessions;
        }
        // The connection is gone, for example because the server was restarted.
        let client = connect(&self.logger, &self.servers, self.cookie)?;
        self.client.replace(client);
        self.scan()
    }

    fn set_default_output(&mut self, _device_name: &str) -> Result<OutputSwitch> {
        bail!("audio output switching is only supported on Windows")
    }

    fn current_window_process_names(&mut self) -> Result<Vec<String>> {
        bail!("Not implemented")
    }
}

impl Drop for PulseBackend {
    fn drop(&mut self) {
        debug!(self.logger, "Released PA session finder instance");
    }
}

/// What a session controls, by server index. Master sessions stay on the device that was the
/// default when they were created.
#[derive(Clone, Copy)]
enum Target {
    Sink(u32),
    Source(u32),
    SinkInput(u32),
}

struct PulseSession {
    logger: Logger,
    client: Rc<RefCell<Client>>,
    target: Target,
    channels: u8,
    key: String,
    description: String,
}

impl PulseSession {
    fn query_volume(&self) -> Result<f32> {
        let mut client = self.client.borrow_mut();
        let volume = match self.target {
            Target::Sink(index) => {
                let request = GetSinkInfo {
                    index: Some(index),
                    name: None,
                };
                client
                    .query::<DeviceInfo>(&Command::GetSinkInfo(request))?
                    .volume
            }
            Target::Source(index) => {
                let request = GetSourceInfo {
                    index: Some(index),
                    name: None,
                };
                client
                    .query::<DeviceInfo>(&Command::GetSourceInfo(request))?
                    .volume
            }
            Target::SinkInput(index) => {
                client
                    .query::<SinkInputInfo>(&Command::GetSinkInputInfo(index))?
                    .cvolume
            }
        };
        // never empty: the crate rejects such replies
        let channels = volume.channels();
        let sum: u64 = channels.iter().map(|v| u64::from(v.as_u32())).sum();
        Ok(sum as f32 / channels.len() as f32 / MAX_VOLUME)
    }
}

impl Session for PulseSession {
    fn key(&self) -> &str {
        &self.key
    }

    fn volume(&self) -> f32 {
        self.query_volume().unwrap_or_else(|e| {
            warn!(self.logger, "Failed to get session volume", "error" => &e);
            match self.target {
                // Never equal to a slider value, so the mixer tries to set it, fails and refreshes.
                Target::SinkInput(_) => f32::NAN,
                Target::Sink(_) | Target::Source(_) => 0.0,
            }
        })
    }

    fn set_volume(&self, value: f32) -> Result<()> {
        let mut volume = ChannelVolume::empty();
        for _ in 0..self.channels {
            volume.push(Volume::from_u32_clamped((value * MAX_VOLUME) as u32));
        }
        let device = |index| SetDeviceVolumeParams {
            device_index: Some(index),
            device_name: None,
            volume,
        };
        let request = match self.target {
            Target::Sink(index) => Command::SetSinkVolume(device(index)),
            Target::Source(index) => Command::SetSourceVolume(device(index)),
            Target::SinkInput(index) => {
                Command::SetSinkInputVolume(SetStreamVolumeParams { index, volume })
            }
        };

        let result = self.client.borrow_mut().request(&request);
        if let Err(e) = result {
            match self.target {
                Target::SinkInput(_) => {
                    warn!(self.logger, "Failed to set session volume", "error" => &e)
                }
                _ => {
                    warn!(self.logger, "Failed to set session volume", "error" => &e, "volume" => value)
                }
            }
            return Err(e.context("adjust session volume"));
        }

        debug!(self.logger, "Adjusting session volume", "to" => format!("{value:.2}"));
        Ok(())
    }

    fn description(&self) -> &str {
        &self.description
    }
}

impl Drop for PulseSession {
    fn drop(&mut self) {
        debug!(self.logger, "Releasing audio session");
    }
}

/// The start of a sink or source description, which has the same layout for both. The rest is
/// left unread, so nothing the crate doesn't know in there can fail the request.
struct DeviceInfo {
    index: u32,
    channels: u8,
    volume: ChannelVolume,
}

impl TagStructRead for DeviceInfo {
    fn read(ts: &mut TagStructReader<'_>, _version: u16) -> Result<Self, ProtocolError> {
        let index = ts.read_u32()?;
        let _name = ts.read_string()?;
        let _description = ts.read_string()?;
        let channels = ts.read::<SampleSpec>()?.channels;
        let _channel_map: ChannelMap = ts.read()?;
        let _owner_module = ts.read_index()?;
        Ok(Self {
            index,
            channels,
            volume: ts.read()?,
        })
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

struct Client {
    /// Gone after the first I/O failure or timeout: a late reply must never be taken for the
    /// answer to a newer request.
    stream: Option<Box<dyn Stream>>,
    version: u16,
    next_seq: u32,
}

impl Client {
    /// Tries each server in the list until one accepts us.
    fn connect(servers: &str, cookie: impl Fn() -> Result<Vec<u8>>) -> Result<Self> {
        let mut last_error = anyhow!("pulseaudio: no valid server");
        for server in parse_server_string(servers) {
            if !server.host.is_empty() && server.host != hostname()? {
                continue;
            }
            match Self::open(&server, &cookie) {
                Ok(client) => return Ok(client),
                Err(e) => last_error = e,
            }
        }
        Err(last_error)
    }

    fn open(server: &Server, cookie: impl Fn() -> Result<Vec<u8>>) -> Result<Self> {
        let stream = server
            .dial()
            .with_context(|| format!("dial {} {}", server.protocol, server.address))?;
        let mut client = Self {
            stream: Some(stream),
            version: PROTOCOL_VERSION,
            next_seq: 0,
        };
        let reply: AuthReply = client.query(&Command::Auth(AuthParams {
            version: PROTOCOL_VERSION,
            supports_shm: false,
            supports_memfd: false,
            cookie: cookie()?,
        }))?;
        client.version = reply.version.min(PROTOCOL_VERSION);
        Ok(client)
    }

    fn query<T: TagStructRead>(&mut self, command: &Command) -> Result<T> {
        let reply = self.request(command)?;
        Ok(TagStructReader::new(&mut reply.as_slice(), self.version).read()?)
    }

    /// Returns the body of the reply.
    fn request(&mut self, command: &Command) -> Result<Vec<u8>> {
        let stream = self
            .stream
            .as_mut()
            .context("PulseAudio connection is closed")?;
        let seq = self.next_seq;
        self.next_seq = seq.wrapping_add(1);

        let (tag, body) = exchange(stream, seq, command, self.version).inspect_err(|_| {
            self.stream = None;
        })?;
        if tag == CommandTag::Error as u32 {
            let error: PulseError =
                TagStructReader::new(&mut body.as_slice(), self.version).read_enum()?;
            bail!("pulseaudio: {error}");
        }
        Ok(body)
    }
}

/// Sends a command and waits for its `Reply` or `Error`. The connection is unusable after an error.
fn exchange(
    stream: &mut dyn Stream,
    seq: u32,
    command: &Command,
    version: u16,
) -> Result<(u32, Vec<u8>)> {
    let mut request = Vec::new();
    encode_command_message(&mut request, seq, command, version)?;
    stream
        .write_all(&request)
        .context("send PulseAudio request")?;

    loop {
        // Collected first, so the 20 header bytes don't take five reads.
        let mut header = [0; pulseaudio::protocol::DESCRIPTOR_SIZE];
        stream
            .read_exact(&mut header)
            .context("wait for PulseAudio reply")?;
        let descriptor = read_descriptor(&mut header.as_slice())?;
        ensure!(
            descriptor.length <= MAX_PACKET_SIZE,
            "PulseAudio packet too large"
        );

        let mut packet = vec![0; descriptor.length as usize];
        stream
            .read_exact(&mut packet)
            .context("read PulseAudio reply")?;
        if descriptor.channel != u32::MAX {
            continue; // audio data
        }

        let mut unread = packet.as_slice();
        let mut reader = TagStructReader::new(&mut unread, version);
        let (tag, reply_seq) = (reader.read_u32()?, reader.read_u32()?);
        let is_reply = tag == CommandTag::Reply as u32 || tag == CommandTag::Error as u32;
        if is_reply && reply_seq == seq {
            return Ok((tag, packet.split_off(PACKET_HEADER_SIZE)));
        }
        // anything else is an event we have no use for
    }
}

/// One entry of a PulseAudio server string.
#[derive(Debug, PartialEq)]
struct Server<'a> {
    /// Only use this entry on the machine with this name. Empty for any.
    host: &'a str,
    protocol: &'a str,
    address: &'a str,
}

/// For the format see
/// <https://www.freedesktop.org/wiki/Software/PulseAudio/Documentation/User/ServerStrings/>.
/// Invalid entries are skipped.
fn parse_server_string(servers: &str) -> Vec<Server<'_>> {
    servers
        .split_whitespace()
        .filter_map(|entry| {
            let (host, entry) = match entry.strip_prefix('{') {
                Some(rest) => rest.split_once('}')?,
                None => ("", entry),
            };
            let (protocol, address) = match entry.starts_with('/') {
                true => ("unix", entry),
                false => entry.split_once(':')?,
            };
            matches!(protocol, "unix" | "tcp" | "tcp4" | "tcp6").then_some(Server {
                host,
                protocol,
                address,
            })
        })
        .collect()
}

impl Server<'_> {
    fn dial(&self) -> Result<Box<dyn Stream>> {
        if self.protocol == "unix" {
            let stream = UnixStream::connect(self.address)?;
            stream.set_read_timeout(Some(IO_TIMEOUT))?;
            stream.set_write_timeout(Some(IO_TIMEOUT))?;
            return Ok(Box::new(stream));
        }

        let mut last_error = anyhow!("no suitable address found");
        for address in self.address.to_socket_addrs()? {
            if (self.protocol == "tcp4" && !address.is_ipv4())
                || (self.protocol == "tcp6" && !address.is_ipv6())
            {
                continue;
            }
            match TcpStream::connect_timeout(&address, IO_TIMEOUT) {
                Ok(stream) => {
                    stream.set_read_timeout(Some(IO_TIMEOUT))?;
                    stream.set_write_timeout(Some(IO_TIMEOUT))?;
                    return Ok(Box::new(stream));
                }
                Err(e) => last_error = e.into(),
            }
        }
        Err(last_error)
    }
}

/// The current user's own server.
fn default_server() -> String {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
        // SAFETY: getuid has no preconditions and can't fail.
        .unwrap_or_else(|| format!("/run/user/{}", unsafe { libc::getuid() }));
    format!("unix:{runtime_dir}/pulse/native")
}

fn hostname() -> Result<String> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").context("get host name")?;
    Ok(name.trim_end().to_owned())
}

/// The secret that shows the server we belong to the same user.
fn read_cookie() -> Result<Vec<u8>> {
    let path = std::env::var_os("PULSE_COOKIE").unwrap_or_else(|| {
        let mut path = std::env::var_os("HOME").unwrap_or_default();
        path.push("/.config/pulse/cookie");
        path
    });
    match std::fs::read(&path) {
        // a server that allows anonymous clients accepts any 256 bytes
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(vec![0; 256]),
        result => result.with_context(|| format!("read {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    use pulseaudio::protocol::{
        read_command_message, write_ack_message, write_error, write_reply_message, CommandReply,
        SetClientNameReply, SinkInfo, SourceInfo,
    };

    use super::*;

    const COOKIE: [u8; 256] = [7; 256];

    /// Just enough of a PulseAudio server for one client.
    #[derive(Default)]
    struct FakeServer {
        /// The first one is the default. Asking for the default moves on to the next.
        sinks: Vec<SinkInfo>,
        sources: Vec<SourceInfo>,
        inputs: Vec<SinkInputInfo>,
    }

    impl FakeServer {
        /// Returns the server string to connect to.
        fn start(mut self) -> String {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let id = COUNT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("deej-{}-{id}.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let listener = UnixListener::bind(&path).unwrap();
            let address = format!("unix:{}", path.display());
            std::thread::spawn(move || {
                let mut stream = BufReader::new(listener.accept().unwrap().0);
                std::fs::remove_file(path).unwrap();
                while let Ok((seq, command)) = read_command_message(&mut stream, PROTOCOL_VERSION) {
                    let mut reply = Reply {
                        out: stream.get_mut(),
                        seq,
                    };
                    if self.answer(&mut reply, command).is_none() {
                        write_error(reply.out, seq, &PulseError::NoEntity).unwrap();
                    }
                }
            });
            address
        }

        /// `None` when the command names something that doesn't exist.
        fn answer(&mut self, reply: &mut Reply, command: Command) -> Option<()> {
            match command {
                Command::Auth(auth) => {
                    assert_eq!(auth.cookie, COOKIE);
                    reply.info(&AuthReply {
                        version: 35,
                        ..Default::default()
                    });
                }
                Command::SetClientName(props) => {
                    assert_eq!(props.get(Prop::ApplicationName), Some(&b"deej\0"[..]));
                    reply.info(&SetClientNameReply { client_id: 1 });
                }
                Command::GetSinkInfo(GetSinkInfo { index: None, .. }) => {
                    reply.info(self.sinks.first()?);
                    self.sinks.rotate_left(1);
                }
                Command::GetSinkInfo(GetSinkInfo { index, .. }) => {
                    reply.info(self.sinks.iter().find(|s| Some(s.index) == index)?)
                }
                Command::GetSourceInfo(GetSourceInfo { index: None, .. }) => {
                    reply.info(self.sources.first()?);
                    self.sources.rotate_left(1);
                }
                Command::GetSourceInfo(GetSourceInfo { index, .. }) => {
                    reply.info(self.sources.iter().find(|s| Some(s.index) == index)?)
                }
                Command::GetSinkInputInfoList => reply.info(&self.inputs),
                Command::GetSinkInputInfo(index) => {
                    reply.info(self.inputs.iter().find(|i| i.index == index)?)
                }
                Command::SetSinkVolume(set) => {
                    let sink = self
                        .sinks
                        .iter_mut()
                        .find(|s| Some(s.index) == set.device_index)?;
                    reply.set(&mut sink.cvolume, set.volume);
                }
                Command::SetSourceVolume(set) => {
                    let source = self
                        .sources
                        .iter_mut()
                        .find(|s| Some(s.index) == set.device_index)?;
                    reply.set(&mut source.cvolume, set.volume);
                }
                Command::SetSinkInputVolume(set) => {
                    let input = self.inputs.iter_mut().find(|i| i.index == set.index)?;
                    reply.set(&mut input.cvolume, set.volume);
                }
                other => panic!("unexpected command {other:?}"),
            }
            Some(())
        }
    }

    struct Reply<'a> {
        out: &'a mut UnixStream,
        seq: u32,
    }

    impl Reply<'_> {
        fn info<T: CommandReply>(&mut self, info: &T) {
            write_reply_message(self.out, self.seq, info, PROTOCOL_VERSION).unwrap();
        }

        fn set(&mut self, current: &mut ChannelVolume, new: ChannelVolume) {
            assert_eq!(current.channels().len(), new.channels().len());
            *current = new;
            write_ack_message(self.out, self.seq).unwrap();
        }
    }

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Log {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn volumes<const N: usize>(raw: [u32; N]) -> ChannelVolume {
        let mut volume = ChannelVolume::empty();
        for v in raw {
            volume.push(Volume::from_u32_clamped(v));
        }
        volume
    }

    fn stereo() -> SampleSpec {
        SampleSpec {
            channels: 2,
            ..Default::default()
        }
    }

    fn sink(index: u32, volume: ChannelVolume) -> SinkInfo {
        SinkInfo {
            sample_spec: stereo(),
            cvolume: volume,
            ..SinkInfo::new_dummy(index)
        }
    }

    fn input(index: u32, binary: Option<&std::ffi::CStr>, volume: ChannelVolume) -> SinkInputInfo {
        let mut props = Props::new();
        if let Some(binary) = binary {
            props.set(Prop::ApplicationProcessBinary, binary);
        }
        SinkInputInfo {
            index,
            props,
            sample_spec: stereo(),
            cvolume: volume,
            ..Default::default()
        }
    }

    fn connect(server: FakeServer) -> (PulseBackend, Log) {
        let log = Log::default();
        let logger = Logger::plain(Box::new(log.clone()));
        let backend = PulseBackend::new(&logger, server.start(), || Ok(COOKIE.to_vec())).unwrap();
        (backend, log)
    }

    #[test]
    fn finds_sessions_and_controls_their_volume() {
        let (mut backend, log) = connect(FakeServer {
            sinks: vec![sink(7, volumes([0x8000, 0x4000])), sink(8, volumes([0, 0]))],
            sources: vec![
                SourceInfo {
                    index: 3,
                    cvolume: volumes([0x10000]),
                    ..Default::default()
                },
                SourceInfo {
                    index: 4,
                    cvolume: volumes([0]),
                    ..Default::default()
                },
            ],
            inputs: vec![
                input(20, Some(c"Firefox"), volumes([0x4000, 0x4000])),
                input(21, None, volumes([0, 0])),
                input(22, Some(c"mpv"), volumes([0, 0])),
            ],
        });

        let sessions = backend.get_all_sessions().unwrap();

        let state = || {
            sessions
                .iter()
                .map(|s| (s.key(), s.volume()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            state(),
            [
                ("master", 0.375),
                ("mic", 1.0),
                ("firefox", 0.25),
                ("mpv", 0.0)
            ]
        );
        assert_eq!(sessions[2].description(), "Firefox");

        for (session, value) in sessions.iter().zip([0.5, 0.25, 0.75, 1.0]) {
            session.set_volume(value).unwrap();
        }
        assert_eq!(
            state(),
            [
                ("master", 0.5),
                ("mic", 0.25),
                ("firefox", 0.75),
                ("mpv", 1.0)
            ]
        );

        let log = log.text();
        for expected in [
            "sessions.firefox           \tCreated audio session instance\t{\"session\": \"<session: Firefox, vol: 0.25>\"}",
            "Failed to get sink input's process name\t{\"sinkInputIndex\": 21}",
            "sessions.master            \tAdjusting session volume\t{\"to\": \"0.50\"}",
        ] {
            assert!(log.contains(expected), "{expected:?} not in:\n{log}");
        }
    }

    #[test]
    fn default_devices_are_optional() {
        let (mut backend, log) = connect(FakeServer {
            inputs: vec![input(1, Some(c"mpv"), volumes([0, 0]))],
            ..Default::default()
        });
        let sessions = backend.get_all_sessions().unwrap();
        assert_eq!(
            sessions.iter().map(|s| s.key()).collect::<Vec<_>>(),
            ["mpv"]
        );
        assert!(log.text().contains(
            "Failed to get master audio sink session\t{\"error\": \"get master sink info: pulseaudio: No such entity\"}"
        ));
        assert!(log
            .text()
            .contains("Failed to get master audio source session"));
    }

    #[test]
    fn error_reply_fails_only_that_request() {
        let (backend, _) = connect(FakeServer {
            sinks: vec![sink(7, volumes([0x8000, 0x8000]))],
            ..Default::default()
        });
        let gone = backend.session("gone", Target::SinkInput(99), 2);
        assert!(gone.volume().is_nan());
        let error = gone.set_volume(0.5).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "adjust session volume: pulseaudio: No such entity"
        );
        assert_eq!(backend.master_sink_session().unwrap().volume(), 0.5);
    }

    #[test]
    fn a_scan_replaces_a_lost_connection() {
        let (mut backend, _) = connect(FakeServer::default());
        // Looks open until it is used, like after a server restart.
        let stream = std::os::unix::net::UnixStream::pair().unwrap().0;
        backend.client.borrow_mut().stream = Some(Box::new(stream));
        assert!(backend.get_all_sessions().is_err(), "no server");

        backend.servers = FakeServer {
            sinks: vec![sink(7, volumes([0x8000, 0x8000]))],
            ..Default::default()
        }
        .start();
        let sessions = backend.get_all_sessions().unwrap();
        assert_eq!(sessions[0].volume(), 0.5);
    }

    #[test]
    fn no_server_is_an_error() {
        for (servers, expected) in [
            (
                "",
                "establish PulseAudio connection: pulseaudio: no valid server",
            ),
            (
                "{no-such-host}/x",
                "establish PulseAudio connection: pulseaudio: no valid server",
            ),
            (
                "unix:/nonexistent/pulse",
                "establish PulseAudio connection: dial unix /nonexistent/pulse: ",
            ),
        ] {
            let error = PulseBackend::new(&Logger::nop(), servers.into(), || Ok(vec![]))
                .err()
                .unwrap();
            let error = format!("{error:#}");
            assert!(error.starts_with(expected), "{error}");
        }
    }

    #[test]
    fn replies_stay_matched_to_requests() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let mut client = Client {
            stream: Some(Box::new(ours)),
            version: 20,
            next_seq: 5,
        };

        // someone else's reply and an event are skipped
        write_error(&mut theirs, 4, &PulseError::NoEntity).unwrap();
        pulseaudio::protocol::write_command_message(
            &mut theirs,
            u32::MAX,
            &Command::Started(1),
            20,
        )
        .unwrap();
        write_ack_message(&mut theirs, 5).unwrap();
        assert!(client.request(&Command::Stat).unwrap().is_empty());

        // no reply in time: the connection is given up, even if one arrives later
        client.request(&Command::Stat).unwrap_err();
        let _ = write_ack_message(&mut theirs, 7);
        let error = client.request(&Command::Stat).unwrap_err();
        assert_eq!(error.to_string(), "PulseAudio connection is closed");
    }

    #[test]
    fn server_strings() {
        let server = |host, protocol, address| Server {
            host,
            protocol,
            address,
        };
        for (input, expected) in [
            (
                "/path/to/socket",
                vec![server("", "unix", "/path/to/socket")],
            ),
            ("tcp4:host:port", vec![server("", "tcp4", "host:port")]),
            ("tcp6:host:port", vec![server("", "tcp6", "host:port")]),
            ("tcp:address:port", vec![server("", "tcp", "address:port")]),
            (
                "{somewhere}/path/to/socket tcp:address:port",
                vec![
                    server("somewhere", "unix", "/path/to/socket"),
                    server("", "tcp", "address:port"),
                ],
            ),
            ("nonsense {unclosed {host} http://x", vec![]),
        ] {
            assert_eq!(parse_server_string(input), expected, "{input}");
        }
    }
}
