use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use anyhow::Result;
use async_channel::Sender;
use futures::future::BoxFuture;
use tokio::sync::oneshot;

use super::{LocalLaunch, LocalShell, TerminalSize};
use crate::connection::Latency;
use crate::connection::{ConnectionPrompt, ConnectionPromptReply};
use crate::host::{HostConnection, HostLogin, HostOs, SerialLine, TelnetLogin};

/// Commands accepted by every terminal byte-stream transport.
pub enum TerminalTransportCommand {
    Write(Vec<u8>),
    ResumeCommandPrompt(Vec<u8>),
    /// A file transfer's bytes (ZMODEM): written as they are, which for
    /// a Telnet terminal means past its local line editing.
    WriteData(Vec<u8>),
    SerialWriteChecked {
        bytes: Vec<u8>,
        reply: mpsc::Sender<Result<(), String>>,
    },
    SerialExchange(SerialExchangeRequest),
    SerialIsp(crate::serial::isp::IspRequest),
    CommandGroupWrite {
        id: u64,
        bytes: zeroize::Zeroizing<Vec<u8>>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    },
    SetSerialBaud {
        baud: u32,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Resize(TerminalSize),
    PromptReply {
        request_id: u64,
        reply: ConnectionPromptReply,
    },
    /// Run a command beside the shell. Only a transport with a connection of
    /// its own runs it; the others drop the request.
    Exec(ExecRequest),
    Monitor(ExecRequest),
    SerialTransfer(ExecRequest),
    ShareSerialDebug(Arc<shellrs_lan::SerialDebugShare>),
    /// Open an SFTP channel beside the shell, for the right sidebar's
    /// 文件. Dropped like `Exec` by a transport without a connection.
    OpenSftp(SftpChannelRequest),
    /// Start a command beside the shell and hand back its channel, for the
    /// AI assistant: a command that runs for minutes is read where the
    /// asker reads it, not in the line the sidebar's tools wait in. Dropped
    /// like `Exec` by a transport without a connection.
    OpenExec(ExecChannelRequest),
    /// 发送 Break: a serial transport holds its line in the break condition
    /// for a moment, a Telnet one sends Telnet's break (which a console
    /// server passes on to its line). SSH has none and drops it.
    SendBreak,
    Shutdown,
}

/// What a command run beside the shell printed, or why it did not run.
pub type ExecResult = Result<String, String>;
pub(crate) const MONITOR_PAUSED: &str = "shelllf:monitor-paused";

/// A command to run beside the shell, on the terminal's own SSH connection:
/// how the right sidebar's tools read the host, with no login of their own.
/// The command gets no terminal and no input.
///
/// Answered once on `reply` with the command's standard output, or with
/// why it could not run. A transport without a connection (a local PTY)
/// drops the request, which the asker sees as the reply channel closing.
pub struct ExecRequest {
    pub command: String,
    pub reply: mpsc::Sender<ExecResult>,
}

/// What an assistant serial exchange waits for after an optional write.
pub enum SerialExpect {
    /// Any output; finish after `idle_gap` once the first bytes arrive.
    Any,
    /// This byte sequence, matched across separate serial reads.
    Pattern(Vec<u8>),
    /// At least this many received bytes.
    AtLeast(usize),
}

/// One bounded read or write-and-read on a serial connection. The transport
/// installs this state before writing so an immediate device reply cannot be
/// missed.
pub struct SerialExchangeRequest {
    pub bytes: Option<Vec<u8>>,
    pub expect: SerialExpect,
    pub idle_gap: Duration,
    pub deadline: Instant,
    pub cancelled: Arc<AtomicBool>,
    pub reply: mpsc::Sender<Result<SerialExchangeOutcome, String>>,
    pub(super) reservation: Option<Arc<()>>,
}

/// Why a serial exchange stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerialExchangeEnd {
    PatternFound,
    ByteCountReached,
    Idle,
    TimedOut,
    UserTookOver,
    Disconnected,
    Cancelled,
}

/// The wire bytes a serial exchange sent and received.
pub struct SerialExchangeOutcome {
    pub sent: Option<Vec<u8>>,
    pub received: KeptBytes,
    pub end: SerialExchangeEnd,
}

/// Mutable exchange state owned by a serial transport loop.
pub(crate) struct ActiveSerialExchange {
    request: SerialExchangeRequest,
    received: KeptBytes,
    matcher: SerialMatcher,
    last_received: Option<Instant>,
    finished: bool,
}

impl ActiveSerialExchange {
    pub(crate) fn new(request: SerialExchangeRequest) -> Self {
        let matcher = match &request.expect {
            SerialExpect::Pattern(pattern) => SerialMatcher::new(pattern),
            SerialExpect::Any | SerialExpect::AtLeast(_) => SerialMatcher::disabled(),
        };
        Self {
            request,
            received: KeptBytes::new(ExecLimits {
                head: 8 * 1024,
                tail: 8 * 1024,
            }),
            matcher,
            last_received: None,
            finished: false,
        }
    }

    pub(crate) fn bytes_to_write(&mut self) -> Option<&[u8]> {
        if self.request.cancelled.load(Ordering::Acquire) || Instant::now() >= self.request.deadline
        {
            self.request.bytes = None;
            self.poll(Instant::now());
            return None;
        }
        self.request.bytes.as_deref()
    }

    pub(crate) fn receive(&mut self, bytes: &[u8], now: Instant) {
        self.poll(now);
        if self.finished || bytes.is_empty() {
            return;
        }
        self.last_received = Some(now);
        self.received.push(bytes);
        if self.matcher.feed(bytes) {
            self.finish(SerialExchangeEnd::PatternFound);
        } else if matches!(
            self.request.expect,
            SerialExpect::AtLeast(minimum) if self.received.total() >= minimum as u64
        ) {
            self.finish(SerialExchangeEnd::ByteCountReached);
        }
    }

    pub(crate) fn poll(&mut self, now: Instant) {
        if self.finished {
            return;
        }
        if self.request.cancelled.load(Ordering::Acquire) {
            self.finish(SerialExchangeEnd::Cancelled);
        } else if now >= self.request.deadline {
            self.finish(SerialExchangeEnd::TimedOut);
        } else if matches!(self.request.expect, SerialExpect::Any)
            && self
                .last_received
                .is_some_and(|last| now.saturating_duration_since(last) >= self.request.idle_gap)
        {
            self.finish(SerialExchangeEnd::Idle);
        }
    }

    pub(crate) fn take_over(&mut self) {
        self.finish(SerialExchangeEnd::UserTookOver);
    }

    pub(crate) fn disconnected(&mut self) {
        self.finish(SerialExchangeEnd::Disconnected);
    }

    pub(crate) fn cancelled(&mut self) {
        self.finish(SerialExchangeEnd::Cancelled);
    }

    pub(crate) fn fail(&mut self, reason: impl Into<String>) {
        if !self.finished {
            self.finished = true;
            self.request.reservation.take();
            let _ = self.request.reply.send(Err(reason.into()));
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    fn finish(&mut self, end: SerialExchangeEnd) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.request.reservation.take();
        let _ = self.request.reply.send(Ok(SerialExchangeOutcome {
            sent: self.request.bytes.take(),
            received: self.received.clone(),
            end,
        }));
    }
}

struct SerialMatcher {
    pattern: Vec<u8>,
    prefixes: Vec<usize>,
    matched: usize,
    enabled: bool,
}

impl SerialMatcher {
    fn new(pattern: &[u8]) -> Self {
        let mut prefixes = vec![0; pattern.len()];
        let mut matched = 0;
        for offset in 1..pattern.len() {
            while matched > 0 && pattern[offset] != pattern[matched] {
                matched = prefixes[matched - 1];
            }
            if pattern[offset] == pattern[matched] {
                matched += 1;
            }
            prefixes[offset] = matched;
        }
        Self {
            pattern: pattern.to_vec(),
            prefixes,
            matched: 0,
            enabled: !pattern.is_empty(),
        }
    }

    fn disabled() -> Self {
        Self {
            pattern: Vec::new(),
            prefixes: Vec::new(),
            matched: 0,
            enabled: false,
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> bool {
        if !self.enabled {
            return false;
        }
        for &byte in bytes {
            while self.matched > 0 && byte != self.pattern[self.matched] {
                self.matched = self.prefixes[self.matched - 1];
            }
            if byte == self.pattern[self.matched] {
                self.matched += 1;
            }
            if self.matched == self.pattern.len() {
                self.matched = 0;
                return true;
            }
        }
        false
    }
}

pub use crate::ssh::{ChannelStream, ExecEnd, ExecLimits, ExecOutcome, KeptBytes, SftpChannel};

/// How a [`BackgroundCommand`] is read: until it ends, or until the future
/// it is given completes, which stops it.
type FinishCommand = Box<
    dyn FnOnce(
            ExecLimits,
            BoxFuture<'static, ()>,
        ) -> BoxFuture<'static, Result<ExecOutcome, String>>
        + Send,
>;

/// A command started beside the shell, its output not read yet. Its
/// standard output and error come apart, with how it ended; why it failed
/// is in words.
pub struct BackgroundCommand(FinishCommand);

impl BackgroundCommand {
    /// A command whose output and end `finish` gives: an SSH channel's, or
    /// a test's.
    pub fn new(
        finish: impl FnOnce(
            ExecLimits,
            BoxFuture<'static, ()>,
        ) -> BoxFuture<'static, Result<ExecOutcome, String>>
        + Send
        + 'static,
    ) -> Self {
        Self(Box::new(finish))
    }

    /// Read the command's output until it ends, or until `stop` completes,
    /// which stops it. On any runtime.
    pub async fn finish(
        self,
        limits: ExecLimits,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> Result<ExecOutcome, String> {
        (self.0)(limits, Box::pin(stop)).await
    }
}

impl std::fmt::Debug for BackgroundCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BackgroundCommand")
    }
}

/// Answered once on `reply` with the started command, or with why it could
/// not start; dropped, which closes the answer, as an SFTP request is.
pub struct ExecChannelRequest {
    pub command: String,
    pub reply: oneshot::Sender<Result<BackgroundCommand, String>>,
}

/// Answered once on `reply` with the channel, or with why the server or the
/// terminal would not open it. A request sent while the terminal logs in
/// waits for its shell; one with no connection to go to is dropped, which
/// the asker sees as the reply channel closing.
pub struct SftpChannelRequest {
    pub reply: oneshot::Sender<Result<SftpChannel, String>>,
}

/// Where a terminal's channels beside the shell are opened: whichever
/// connection the terminal has now. Each launch and restart attaches its
/// own, so a handle given out once keeps reaching the current one.
#[derive(Clone, Default)]
pub struct TerminalChannels(Arc<Mutex<Option<mpsc::Sender<TerminalTransportCommand>>>>);

impl TerminalChannels {
    /// Keep this connection for work that may start after the terminal reconnects.
    pub(crate) fn current_connection(&self) -> Self {
        Self(Arc::new(Mutex::new(self.command_sender())))
    }

    pub(crate) fn command_sender(&self) -> Option<mpsc::Sender<TerminalTransportCommand>> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
    pub(crate) fn attach(&self, commands: mpsc::Sender<TerminalTransportCommand>) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = Some(commands);
    }

    /// The terminal stopped: nothing opens until the next start attaches.
    pub(crate) fn detach(&self) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// Ask for an SFTP channel. The answer closes without a value when there
    /// is no connection to open it on.
    pub fn open_sftp(&self) -> oneshot::Receiver<Result<SftpChannel, String>> {
        let (reply, answer) = oneshot::channel();
        if let Some(commands) = self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            let _ = commands.send(TerminalTransportCommand::OpenSftp(SftpChannelRequest {
                reply,
            }));
        }
        answer
    }

    /// Start `command` beside the shell. The answer closes without a value
    /// when there is no connection to start it on.
    pub fn open_exec(
        &self,
        command: String,
    ) -> oneshot::Receiver<Result<BackgroundCommand, String>> {
        let (reply, answer) = oneshot::channel();
        if let Some(commands) = self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            let _ = commands.send(TerminalTransportCommand::OpenExec(ExecChannelRequest {
                command,
                reply,
            }));
        }
        answer
    }
}

impl std::fmt::Debug for TerminalTransportCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CommandGroupWrite { .. } => formatter.write_str("CommandGroupWrite"),
            Self::SerialIsp(_) => formatter.write_str("SerialIsp"),
            Self::SerialWriteChecked { bytes, .. } => formatter
                .debug_tuple("SerialWriteChecked")
                .field(&bytes.len())
                .finish(),
            Self::SerialExchange(request) => formatter
                .debug_tuple("SerialExchange")
                .field(&request.bytes.as_ref().map_or(0, Vec::len))
                .finish(),
            Self::SetSerialBaud { baud, .. } => {
                formatter.debug_tuple("SetSerialBaud").field(baud).finish()
            }
            Self::Write(bytes) => formatter.debug_tuple("Write").field(&bytes.len()).finish(),
            Self::WriteData(bytes) => formatter
                .debug_tuple("WriteData")
                .field(&bytes.len())
                .finish(),
            Self::Resize(size) => formatter.debug_tuple("Resize").field(size).finish(),
            Self::PromptReply { request_id, reply } => formatter
                .debug_struct("PromptReply")
                .field("request_id", request_id)
                .field("reply", reply)
                .finish(),
            Self::Exec(request) => formatter
                .debug_tuple("Exec")
                .field(&request.command.len())
                .finish(),
            Self::SerialTransfer(_) => formatter.write_str("SerialTransfer"),
            Self::ShareSerialDebug(_) => formatter.write_str("ShareSerialDebug"),
            Self::Monitor(_) => formatter.write_str("Monitor"),
            Self::OpenSftp(_) => formatter.write_str("OpenSftp"),
            Self::OpenExec(request) => formatter
                .debug_tuple("OpenExec")
                .field(&request.command.len())
                .finish(),
            Self::SendBreak => formatter.write_str("SendBreak"),
            Self::ResumeCommandPrompt(_) => formatter.write_str("ResumeCommandPrompt"),
            Self::Shutdown => formatter.write_str("Shutdown"),
        }
    }
}

/// Events produced by a terminal byte-stream transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalTransportEvent {
    ConnectSsh(super::SshCommand),
    Started,
    SerialDiagnostics(crate::serial::SerialDiagnostics),
    CommandGroupWritten {
        id: u64,
        success: bool,
    },
    Output(Vec<u8>),
    Prompt(ConnectionPrompt),
    /// What the transport found running on the host. Sent once per successful
    /// connection, after the shell is up.
    HostOsDetected(HostOs),
    /// A round trip measured on the live connection. Sent periodically while
    /// the shell runs; transports without a network hop never send it.
    Latency(Latency),
    /// The folder a local terminal's shell is in now, sent when it changes;
    /// only a local transport of a system that tells sends it.
    WorkingDirectory(PathBuf),
    /// What the terminal showed when it last closed, drawn before anything
    /// else. Sent first, by a local transport given it; nothing watches it
    /// as it would output (highlight rules, notices, ZMODEM).
    Replay(Vec<u8>),
    Exited {
        code: u32,
        signal: Option<String>,
    },
    /// The connection went away while the shell ran, and why, in words;
    /// the last event.
    Lost(String),
    Failed(String),
    /// The server has nothing newer than the old algorithms the login did
    /// not offer, which allowed would get past it (issue #4). Sent just
    /// before the `Failed` that says so.
    NeedsLegacyAlgorithms,
}

/// One running transport. Implementations may block because ShellRS always
/// invokes this method on a dedicated worker thread.
pub trait TerminalTransport: Send + 'static {
    fn set_encoding(&mut self, _encoding: crate::host::TerminalEncoding) {}

    fn run(
        self: Box<Self>,
        initial_size: TerminalSize,
        commands: mpsc::Receiver<TerminalTransportCommand>,
        events: Sender<TerminalTransportEvent>,
    ) -> Result<()>;
}

/// Creates a fresh one-shot transport for initial launch and restart.
pub trait TerminalTransportFactory: Send + Sync + 'static {
    fn create(&self) -> Box<dyn TerminalTransport>;
}

/// Creates a fresh remote factory from the latest saved login of a host.
/// Keeping this boundary at the workspace makes reconnects pick up edits
/// immediately and lets UI tests inject a deterministic fake.
pub trait RemoteTerminalTransportProvider: Send + Sync + 'static {
    fn factory_for(&self, login: &HostLogin) -> SharedTerminalTransportFactory;

    fn factory_for_command_terminal(&self, login: &HostLogin) -> SharedTerminalTransportFactory {
        self.factory_for(login)
    }
}

pub type SharedRemoteTerminalTransportProvider = Arc<dyn RemoteTerminalTransportProvider>;

/// Creates the factory of a serial host's terminal from the line the store
/// has for it, asked when it opens and when it reconnects. The workspace owns
/// this boundary too, and UI tests inject a fake.
pub trait SerialTerminalTransportProvider: Send + Sync + 'static {
    fn factory_for(&self, line: &SerialLine) -> SharedTerminalTransportFactory;
}

pub type SharedSerialTerminalTransportProvider = Arc<dyn SerialTerminalTransportProvider>;

/// Creates the factory of a Telnet host's terminal for the address, route
/// and 自动登录 it has, asked when it opens and when it reconnects. The
/// workspace owns this boundary too, and UI tests inject a fake.
pub trait TelnetTerminalTransportProvider: Send + Sync + 'static {
    fn factory_for(&self, login: &TelnetLogin) -> SharedTerminalTransportFactory;
}

pub type SharedTelnetTerminalTransportProvider = Arc<dyn TelnetTerminalTransportProvider>;

/// Where a host's terminal gets its bytes: an SSH connection, a Telnet
/// one, or a serial port of this computer.
#[derive(Clone)]
pub struct HostTerminalTransports {
    pub ssh: SharedRemoteTerminalTransportProvider,
    pub telnet: SharedTelnetTerminalTransportProvider,
    pub serial: SharedSerialTerminalTransportProvider,
}

impl HostTerminalTransports {
    pub(crate) fn for_command_terminal(&self) -> Self {
        Self {
            ssh: Arc::new(CommandTerminalSshProvider(self.ssh.clone())),
            telnet: self.telnet.clone(),
            serial: self.serial.clone(),
        }
    }

    pub fn factory_for(&self, connection: &HostConnection) -> SharedTerminalTransportFactory {
        match connection {
            HostConnection::Ssh(login) => self.ssh.factory_for(login),
            HostConnection::Telnet(login) => self.telnet.factory_for(login),
            HostConnection::Serial(line) => self.serial.factory_for(line),
        }
    }
}

struct CommandTerminalSshProvider(SharedRemoteTerminalTransportProvider);

impl RemoteTerminalTransportProvider for CommandTerminalSshProvider {
    fn factory_for(&self, login: &HostLogin) -> SharedTerminalTransportFactory {
        self.0.factory_for_command_terminal(login)
    }
}

/// Creates the factory of a local terminal for the shell the settings name
/// and, for a project's terminal, its folder; asked when it
/// opens and when it restarts, so a changed setting reaches the next one.
/// Like the remote provider, the workspace owns this boundary and UI tests
/// inject a fake.
pub trait LocalTerminalTransportProvider: Send + Sync + 'static {
    fn factory_for(&self, launch: &LocalLaunch) -> SharedTerminalTransportFactory;
}

pub type SharedLocalTerminalTransportProvider = Arc<dyn LocalTerminalTransportProvider>;

/// For tests: every local terminal gets the same factory, and the launches
/// asked for are kept.
pub struct FixedLocalTerminalTransportProvider {
    factory: SharedTerminalTransportFactory,
    launches: Mutex<Vec<LocalLaunch>>,
}

impl FixedLocalTerminalTransportProvider {
    pub fn new(factory: SharedTerminalTransportFactory) -> Self {
        Self {
            factory,
            launches: Default::default(),
        }
    }

    /// How each local terminal started, in order.
    pub fn launches(&self) -> Vec<LocalLaunch> {
        self.launches
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// The shell of each local terminal started, in order.
    pub fn shells(&self) -> Vec<LocalShell> {
        self.launches()
            .into_iter()
            .map(|launch| launch.shell)
            .collect()
    }
}

impl LocalTerminalTransportProvider for FixedLocalTerminalTransportProvider {
    fn factory_for(&self, launch: &LocalLaunch) -> SharedTerminalTransportFactory {
        self.launches
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(launch.clone());
        self.factory.clone()
    }
}

/// For tests: every serial terminal gets the same factory, and the lines
/// asked for are kept.
pub struct FixedSerialTerminalTransportProvider {
    factory: SharedTerminalTransportFactory,
    lines: Mutex<Vec<SerialLine>>,
}

impl FixedSerialTerminalTransportProvider {
    pub fn new(factory: SharedTerminalTransportFactory) -> Self {
        Self {
            factory,
            lines: Default::default(),
        }
    }

    /// The line of each serial terminal started, in order.
    pub fn lines(&self) -> Vec<SerialLine> {
        self.lines
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl SerialTerminalTransportProvider for FixedSerialTerminalTransportProvider {
    fn factory_for(&self, line: &SerialLine) -> SharedTerminalTransportFactory {
        self.lines
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(line.clone());
        self.factory.clone()
    }
}

/// Gives every Telnet terminal the same factory, and remembers what each
/// was for.
pub struct FixedTelnetTerminalTransportProvider {
    factory: SharedTerminalTransportFactory,
    logins: Mutex<Vec<TelnetLogin>>,
}

impl FixedTelnetTerminalTransportProvider {
    pub fn new(factory: SharedTerminalTransportFactory) -> Self {
        Self {
            factory,
            logins: Default::default(),
        }
    }

    /// The connection of each Telnet terminal started, in order.
    pub fn logins(&self) -> Vec<TelnetLogin> {
        self.logins
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl TelnetTerminalTransportProvider for FixedTelnetTerminalTransportProvider {
    fn factory_for(&self, login: &TelnetLogin) -> SharedTerminalTransportFactory {
        self.logins
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(login.clone());
        self.factory.clone()
    }
}

/// Provider useful for tests and embedders that want every host to use the
/// same factory.
pub struct FixedRemoteTerminalTransportProvider {
    factory: SharedTerminalTransportFactory,
}

impl FixedRemoteTerminalTransportProvider {
    pub fn new(factory: SharedTerminalTransportFactory) -> Self {
        Self { factory }
    }
}

impl RemoteTerminalTransportProvider for FixedRemoteTerminalTransportProvider {
    fn factory_for(&self, _: &HostLogin) -> SharedTerminalTransportFactory {
        self.factory.clone()
    }
}

pub type SharedTerminalTransportFactory = Arc<dyn TerminalTransportFactory>;

pub(crate) fn send_event(
    events: &Sender<TerminalTransportEvent>,
    event: TerminalTransportEvent,
) -> bool {
    events.send_blocking(event).is_ok()
}

#[cfg(test)]
#[test]
fn a_pinned_file_read_never_opens_on_a_replacement_connection() {
    let channels = TerminalChannels::default();
    let (first, old_requests) = mpsc::channel();
    channels.attach(first);
    let pinned = channels.current_connection();
    let (second, new_requests) = mpsc::channel();
    channels.attach(second);
    let _answer = pinned.open_sftp();
    assert!(matches!(
        old_requests.try_recv(),
        Ok(TerminalTransportCommand::OpenSftp(_))
    ));
    assert!(matches!(
        new_requests.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[cfg(test)]
mod serial_exchange_tests {
    use super::*;

    fn start_exchange(
        expect: SerialExpect,
        idle_gap: Duration,
        timeout: Duration,
    ) -> (
        ActiveSerialExchange,
        mpsc::Receiver<Result<SerialExchangeOutcome, String>>,
    ) {
        let (reply, answer) = mpsc::channel();
        let request = SerialExchangeRequest {
            bytes: Some(b"probe".to_vec()),
            expect,
            idle_gap,
            deadline: Instant::now() + timeout,
            cancelled: Arc::new(AtomicBool::new(false)),
            reservation: None,
            reply,
        };
        (ActiveSerialExchange::new(request), answer)
    }

    #[test]
    fn patterns_match_across_transport_reads_and_keep_binary_output() {
        let (mut exchange, answer) = start_exchange(
            SerialExpect::Pattern(vec![0, 0xff]),
            Duration::from_secs(1),
            Duration::from_secs(3),
        );
        exchange.receive(&[0x41, 0], Instant::now());
        exchange.receive(&[0xff, 0x42], Instant::now());
        drop(exchange);
        let outcome = answer.recv().unwrap().unwrap();
        assert_eq!(outcome.end, SerialExchangeEnd::PatternFound);
        assert_eq!(outcome.sent.as_deref(), Some(b"probe".as_slice()));
        assert_eq!(outcome.received.head(), &[0x41, 0, 0xff, 0x42]);
    }

    #[test]
    fn explicit_completion_waits_through_interpacket_pauses() {
        for (expect, expected_end) in [
            (
                SerialExpect::Pattern(b"OK".to_vec()),
                SerialExchangeEnd::PatternFound,
            ),
            (
                SerialExpect::AtLeast(2),
                SerialExchangeEnd::ByteCountReached,
            ),
        ] {
            let (mut exchange, answer) =
                start_exchange(expect, Duration::from_millis(50), Duration::from_secs(2));
            let now = Instant::now();
            exchange.receive(b"O", now);
            exchange.poll(now + Duration::from_millis(100));
            assert!(!exchange.is_finished());
            exchange.receive(b"K", now + Duration::from_millis(200));
            let outcome = answer.try_recv().unwrap().unwrap();
            assert_eq!(outcome.end, expected_end);
            assert_eq!(outcome.received.head(), b"OK");
        }
    }

    #[test]
    fn queued_exchange_does_not_write_after_cancellation_or_deadline() {
        for (cancelled, timeout, end) in [
            (true, Duration::from_secs(5), SerialExchangeEnd::Cancelled),
            (false, Duration::ZERO, SerialExchangeEnd::TimedOut),
        ] {
            let (mut exchange, answer) =
                start_exchange(SerialExpect::Any, Duration::from_millis(50), timeout);
            exchange
                .request
                .cancelled
                .store(cancelled, Ordering::Release);
            assert!(exchange.bytes_to_write().is_none());
            let outcome = answer.try_recv().unwrap().unwrap();
            assert!(outcome.sent.is_none());
            assert_eq!(outcome.end, end);
        }
    }

    #[test]
    fn idle_and_timeout_still_return_bytes_received_before_the_end() {
        let now = Instant::now();
        let (mut exchange, answer) = start_exchange(
            SerialExpect::Any,
            Duration::from_millis(50),
            Duration::from_secs(1),
        );
        exchange.receive(b"partial", now);
        exchange.poll(now + Duration::from_millis(51));
        drop(exchange);
        let outcome = answer.recv().unwrap().unwrap();
        assert_eq!(outcome.end, SerialExchangeEnd::Idle);
        assert_eq!(outcome.received.head(), b"partial");

        let started = Instant::now();
        let (mut exchange, answer) = start_exchange(
            SerialExpect::AtLeast(10),
            Duration::from_secs(3),
            Duration::from_millis(20),
        );
        exchange.poll(started + Duration::from_millis(21));
        drop(exchange);
        let outcome = answer.recv().unwrap().unwrap();
        assert_eq!(outcome.end, SerialExchangeEnd::TimedOut);
        assert_eq!(outcome.received.total(), 0);
    }
}
