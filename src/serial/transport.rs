use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use async_channel::Sender;
use gpui_kit::SharedString;
use serial2::SerialPort;

use crate::host::{DataBits, FlowControl, Parity, SerialLine, SerialSettings, StopBits};
use crate::i18n::t;
use crate::terminal::{
    ActiveSerialExchange, SerialTerminalTransportProvider, SharedTerminalTransportFactory,
    TerminalSize, TerminalTransport, TerminalTransportCommand, TerminalTransportEvent,
    TerminalTransportFactory, send_event,
};

/// How long a read waits before the reader looks whether to stop.
const READ_TIMEOUT: Duration = Duration::from_millis(200);

/// How long a write may wait for the line: long enough for a paste at a low
/// rate, or for the other end to let go of RTS/CTS for a moment.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long 发送 Break holds the line, within what consoles look for.
const BREAK_LENGTH: Duration = Duration::from_millis(300);

enum SerialRead {
    Output(Vec<u8>),
    Lost(String),
}

/// Serial hosts' terminals on the ports of this computer.
#[derive(Default)]
pub struct SerialTransportProvider;

impl SerialTerminalTransportProvider for SerialTransportProvider {
    fn factory_for(&self, line: &SerialLine) -> SharedTerminalTransportFactory {
        Arc::new(SerialTransportFactory { line: line.clone() })
    }
}

struct SerialTransportFactory {
    line: SerialLine,
}

impl TerminalTransportFactory for SerialTransportFactory {
    fn create(&self) -> Box<dyn TerminalTransport> {
        Box::new(SerialTransport {
            line: self.line.clone(),
            encoding: crate::host::TerminalEncoding::Utf8,
        })
    }
}

struct SerialTransport {
    line: SerialLine,
    encoding: crate::host::TerminalEncoding,
}

impl TerminalTransport for SerialTransport {
    fn set_encoding(&mut self, encoding: crate::host::TerminalEncoding) {
        self.encoding = encoding;
    }
    fn run(
        self: Box<Self>,
        _: TerminalSize,
        commands: mpsc::Receiver<TerminalTransportCommand>,
        events: Sender<TerminalTransportEvent>,
    ) -> Result<()> {
        let device = self.line.device.as_str();
        let mut completed: Option<(super::isp::IspRequest, Result<(), String>)> = None;
        loop {
            if completed.is_some() && reject_isp_pending(&commands, &events) {
                if let Some((request, result)) = completed.take() {
                    request.finish(result);
                }
                return Ok(());
            }
            let port = match open(&self.line) {
                Ok(port) => port,
                Err(error) => {
                    let error = open_error(device, &error).to_string();
                    if let Some((request, _)) = completed.take() {
                        request.finish(Err(
                            t!("serial.isp.restore_failed", error = error).to_string()
                        ));
                    }
                    return Err(anyhow!(error));
                }
            };
            if let Some((request, result)) = completed.take() {
                request.finish(result);
            }
            let mut external = None;
            let result = serve_shell(
                Arc::new(port),
                device,
                &commands,
                &events,
                crate::terminal::ShellQuery::new(self.line.settings.linux_shell, self.encoding),
                self.line.settings.baud,
                &mut external,
            );
            if let Some(request) = external {
                // serve_shell has joined its reader and dropped every port
                // handle. Only then may stcgal take exclusive ownership.
                let result = super::isp::stc::execute(device, &request);
                completed = Some((request, result));
            } else {
                return result;
            }
        }
    }
}

/// Whether `line` opens, as the host form's 测试连接 asks: open it as its
/// terminal would and close it again, or why it would not.
pub fn check(line: &SerialLine) -> Result<(), String> {
    open(line)
        .map(drop)
        .map_err(|error| open_error(&line.device, &error).to_string())
}

/// Open `line`'s device and set the line up. On Unix the port is then held
/// exclusively, as screen and minicom hold it: a second terminal, or another
/// program, is told the port is taken rather than share its bytes.
///
/// macOS sets the rate with an ioctl that only a real port takes, so a
/// pseudo-terminal posing as one (socat's) does not open there.
pub(crate) fn open(line: &SerialLine) -> io::Result<SerialPort> {
    let settings = line.settings;
    #[cfg(windows)]
    let mut port = {
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::os::windows::io::OwnedHandle;
        let mut path = std::ffi::OsString::from("\\\\.\\");
        path.push(&line.device);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(false)
            .custom_flags(0x4000_0000)
            .open(path)?;
        let handle: OwnedHandle = file.into();
        SerialPort::from(handle)
    };
    #[cfg(windows)]
    {
        let actual = port.get_configuration()?;
        let mut desired = actual.clone();
        apply_settings(&mut desired, settings)?;
        if !super::windows::same(&actual, &desired) {
            port.set_configuration(&desired)?;
        }
    }
    #[cfg(not(windows))]
    let port = SerialPort::open(&line.device, move |mut port: serial2::Settings| {
        apply_settings(&mut port, settings)
    })?;
    #[cfg(not(windows))]
    {
        port.set_dtr(settings.dtr)?;
        if settings.flow != FlowControl::RtsCts {
            port.set_rts(settings.rts)?;
        }
    }
    let actual = port.get_configuration()?;
    let frame_matches = actual.get_baud_rate()? == settings.baud
        && actual.get_char_size()? == char_size(settings.data_bits)
        && actual.get_parity()? == parity(settings.parity)
        && actual.get_stop_bits()? == stop_bits(settings.stop_bits);
    #[cfg(windows)]
    let signals_match = super::windows::verify(&actual, settings);
    #[cfg(not(windows))]
    let signals_match = actual.get_flow_control()? == flow_control(settings.flow);
    if !frame_matches || !signals_match {
        return Err(io::Error::other(
            t!("serial.open.configuration_mismatch").to_string(),
        ));
    }
    hold(port)
}

fn apply_settings(port: &mut serial2::Settings, settings: SerialSettings) -> io::Result<()> {
    port.set_raw();
    port.set_baud_rate(settings.baud)?;
    port.set_char_size(char_size(settings.data_bits));
    port.set_parity(parity(settings.parity));
    port.set_stop_bits(stop_bits(settings.stop_bits));
    port.set_flow_control(flow_control(settings.flow));
    #[cfg(windows)]
    super::windows::configure(port, settings);
    Ok(())
}

struct ObservedPort {
    port: Arc<SerialPort>,
    diagnostics: Mutex<super::diagnostics::Diagnostics>,
}

impl std::ops::Deref for ObservedPort {
    type Target = SerialPort;
    fn deref(&self) -> &SerialPort {
        &self.port
    }
}

impl ObservedPort {
    fn new(port: Arc<SerialPort>) -> io::Result<Self> {
        let actual = port.get_configuration()?;
        let mark = match actual.get_parity()? {
            serial2::Parity::None => "N",
            serial2::Parity::Odd => "O",
            serial2::Parity::Even => "E",
        };
        let mut description = format!(
            "{} {}{}{}",
            actual.get_baud_rate()?,
            actual.get_char_size()?,
            mark,
            actual.get_stop_bits()?
        );
        #[cfg(windows)]
        {
            let raw = actual.as_raw_dbc();
            let signal = |mode| match mode {
                0 => t!("serial.diagnostics.off"),
                1 => t!("serial.diagnostics.on"),
                _ => t!("serial.diagnostics.handshake"),
            };
            let flow = if raw._bitfield & (1 << 2) != 0 {
                "RTS/CTS"
            } else if raw._bitfield & (3 << 8) != 0 {
                "XON/XOFF"
            } else {
                "None"
            };
            description.push_str(&format!(
                " · {flow} · DTR={} · RTS={}",
                signal((raw._bitfield >> 4) & 3),
                signal((raw._bitfield >> 12) & 3)
            ));
        }
        #[cfg(not(windows))]
        description.push_str(&format!(" · {}", actual.get_flow_control()?));
        Ok(Self {
            port,
            diagnostics: Mutex::new(super::diagnostics::Diagnostics::new(description)),
        })
    }

    fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        let mut remaining = bytes;
        while !remaining.is_empty() {
            match self.port.write(remaining) {
                Ok(0) => {
                    let error = io::Error::from(ErrorKind::WriteZero);
                    self.diagnostics.lock().unwrap().error(&error);
                    return Err(error);
                }
                Ok(count) => {
                    self.diagnostics.lock().unwrap().transmitted(count);
                    remaining = &remaining[count..];
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => {
                    self.diagnostics.lock().unwrap().error(&error);
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn snapshot(&self) -> super::SerialDiagnostics {
        self.diagnostics.lock().unwrap().snapshot.clone()
    }

    #[cfg(windows)]
    fn refresh_status(&self) -> io::Result<u32> {
        let (errors, cts, dsr) = super::windows::status(&self.port)?;
        let mut state = self.diagnostics.lock().unwrap();
        state.snapshot.cts = cts;
        state.snapshot.dsr = dsr;
        if errors != 0 {
            tracing::warn!(flags = errors, "Serial line error flags cleared");
            state.snapshot.errors = state.snapshot.errors.saturating_add(1);
            state.snapshot.last_error = Some(format!("Windows CE=0x{errors:04X}"));
        }
        Ok(errors)
    }
}

/// Hold an open port for this terminal alone, and set how long its reads
/// and writes wait.
fn hold(mut port: SerialPort) -> io::Result<SerialPort> {
    #[cfg(unix)]
    hold_exclusively(&port)?;
    port.set_read_timeout(READ_TIMEOUT)?;
    port.set_write_timeout(WRITE_TIMEOUT)?;
    Ok(port)
}

#[cfg(unix)]
fn hold_exclusively(port: &SerialPort) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: TIOCEXCL takes no argument, and the descriptor is the port's
    // own for as long as the call.
    if unsafe { libc::ioctl(port.as_raw_fd(), libc::TIOCEXCL as _) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Why `device` would not open, as the terminal says it.
fn open_error(device: &str, error: &io::Error) -> SharedString {
    match error.kind() {
        ErrorKind::NotFound => t!("serial.open.not_found", device = device),
        ErrorKind::ResourceBusy => t!("serial.open.busy", device = device),
        // Windows tells a program that another one has the port open that
        // it may not open it.
        ErrorKind::PermissionDenied if cfg!(windows) => t!("serial.open.busy", device = device),
        ErrorKind::PermissionDenied if cfg!(target_os = "linux") => {
            t!("serial.open.denied_linux", device = device)
        }
        ErrorKind::PermissionDenied => t!("serial.open.denied", device = device),
        _ => t!("serial.open.failed", device = device, error = error),
    }
}

/// Carry the bytes between the terminal and `port` until the terminal shuts
/// down or the port goes away, say with its USB cable.
#[cfg(all(test, unix))]
fn serve(
    port: Arc<SerialPort>,
    device: &str,
    commands: mpsc::Receiver<TerminalTransportCommand>,
    events: &Sender<TerminalTransportEvent>,
) -> Result<()> {
    serve_shell(
        port,
        device,
        &commands,
        events,
        crate::terminal::ShellQuery::new(false, crate::host::TerminalEncoding::Utf8),
        115200,
        &mut None,
    )
}

fn serve_shell(
    port: Arc<SerialPort>,
    device: &str,
    commands: &mpsc::Receiver<TerminalTransportCommand>,
    events: &Sender<TerminalTransportEvent>,
    mut shell: crate::terminal::ShellQuery,
    mut baud: u32,
    external: &mut Option<super::isp::IspRequest>,
) -> Result<()> {
    let port = Arc::new(ObservedPort::new(port)?);
    // Set by the reader when the port is gone, and by the command loop when
    // the terminal shuts down.
    let stop = Arc::new(AtomicBool::new(false));
    let (raw, received) = mpsc::sync_channel(32);
    let reader = {
        let port = port.clone();
        let stop = stop.clone();
        let device = device.to_owned();
        thread::Builder::new()
            .name("shellrs-serial-reader".into())
            .spawn(move || read(&port, &device, &stop, raw))
            .context(t!("serial.reader_thread"))?
    };

    send_event(events, TerminalTransportEvent::Started);
    tracing::info!(device, configuration=%port.snapshot().configuration, "Serial port opened and settings verified");
    send_event(
        events,
        TerminalTransportEvent::SerialDiagnostics(port.snapshot()),
    );
    let mut last_diagnostics = port.snapshot();
    let mut next_diagnostics = Instant::now();
    let mut lines = VecDeque::new();
    let mut next_line = Instant::now();
    let mut pending_input = Vec::new();
    let mut group_write = None;
    let mut exchange: Option<ActiveSerialExchange> = None;
    let mut debug = SerialDebugCapture::default();
    let mut poll_debug = false;
    let mut isp_synced_baud = None;
    let result = (|| -> Result<()> {
        while !stop.load(Ordering::Acquire) {
            if exchange
                .as_ref()
                .is_some_and(ActiveSerialExchange::is_finished)
            {
                exchange = None;
            }
            if let Some(exchange) = exchange.as_mut() {
                exchange.poll(Instant::now());
            }
            if Instant::now() >= next_diagnostics {
                #[cfg(windows)]
                {
                    let _ = port.refresh_status();
                }
                let snapshot = port.snapshot();
                if snapshot != last_diagnostics {
                    send_event(
                        events,
                        TerminalTransportEvent::SerialDiagnostics(snapshot.clone()),
                    );
                    last_diagnostics = snapshot;
                }
                next_diagnostics = Instant::now() + Duration::from_millis(250);
            }
            while let Ok(event) = received.try_recv() {
                match event {
                    SerialRead::Output(bytes) => {
                        isp_synced_baud = None;
                        if let Some(exchange) = exchange.as_mut() {
                            exchange.receive(&bytes, Instant::now());
                        }
                        let visible = shell.output(&bytes);
                        debug.append(&visible);
                        if !visible.is_empty()
                            && !send_event(events, TerminalTransportEvent::Output(visible))
                        {
                            stop.store(true, Ordering::Release);
                            break;
                        }
                    }
                    SerialRead::Lost(error) => {
                        if let Some(exchange) = exchange.as_mut() {
                            exchange.disconnected();
                        }
                        send_event(events, TerminalTransportEvent::Failed(error));
                        stop.store(true, Ordering::Release);
                        break;
                    }
                }
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            if let Some(exchange) = exchange.as_mut() {
                exchange.poll(Instant::now());
            }
            if let Some(TerminalTransportCommand::CommandGroupWrite {
                id,
                bytes,
                cancelled,
            }) = group_write.take()
            {
                let success = !cancelled.load(Ordering::Acquire)
                    && !shell.busy()
                    && pending_input.is_empty()
                    && shell.input(&bytes)
                    && !cancelled.load(Ordering::Acquire)
                    && {
                        if let Some(active) = exchange.as_mut() {
                            active.take_over();
                        }
                        port.write_all(&bytes).is_ok()
                    };
                send_event(
                    events,
                    TerminalTransportEvent::CommandGroupWritten { id, success },
                );
            }
            shell.tick();
            if !shell.busy() {
                lines.clear();
                if !pending_input.is_empty() {
                    shell.input(&pending_input);
                    port.write_all(&pending_input)?;
                    pending_input.clear();
                }
            }
            if let Some(command) = shell.poll_transfer() {
                if let Some(active) = exchange.as_mut() {
                    active.take_over();
                }
                port.write_all(&command)?;
            }
            if let Some(script) = shell.poll() {
                lines.extend(script);
                next_line = Instant::now();
            }
            if Instant::now() >= next_line
                && let Some(line) = lines.pop_front()
            {
                let line: Vec<u8> = line;
                if let Some(active) = exchange.as_mut() {
                    active.take_over();
                }
                port.write_all(&line)?;
                next_line = Instant::now()
                    + Duration::from_millis(
                        (line.len() as u64 * 12000 / u64::from(baud.max(1))).max(100),
                    );
            }
            if poll_debug
                && let Some((share, _)) = &debug.0
                && let Some(request) = share.take_command()
                && let Some(script) = shell.debug_execute(request)
                && shell.may_write_debug_command()
            {
                if let Some(active) = exchange.as_mut() {
                    active.take_over();
                }
                port.write_all(&script)?;
            }
            poll_debug = false;
            match commands.recv_timeout(Duration::from_millis(20)) {
                Ok(TerminalTransportCommand::SerialExchange(request)) => {
                    if exchange
                        .as_ref()
                        .is_some_and(|active| !active.is_finished())
                        || shell.busy()
                        || !pending_input.is_empty()
                    {
                        let _ = request
                            .reply
                            .send(Err(t!("serial.tool.unavailable").to_string()));
                        continue;
                    }
                    // The reader may have added bytes after the normal drain
                    // above. Forward them before installing the new exchange,
                    // so a new read starts at the actual write boundary.
                    loop {
                        match received.try_recv() {
                            Ok(SerialRead::Output(bytes)) => {
                                isp_synced_baud = None;
                                let visible = shell.output(&bytes);
                                debug.append(&visible);
                                if !visible.is_empty()
                                    && !send_event(events, TerminalTransportEvent::Output(visible))
                                {
                                    stop.store(true, Ordering::Release);
                                    break;
                                }
                            }
                            Ok(SerialRead::Lost(error)) => {
                                let _ = request.reply.send(Err(error.clone()));
                                send_event(events, TerminalTransportEvent::Failed(error));
                                stop.store(true, Ordering::Release);
                                break;
                            }
                            Err(mpsc::TryRecvError::Empty)
                            | Err(mpsc::TryRecvError::Disconnected) => break,
                        }
                    }
                    if stop.load(Ordering::Acquire) {
                        continue;
                    }
                    let mut active = ActiveSerialExchange::new(request);
                    let write = active.bytes_to_write().map(|bytes| {
                        isp_synced_baud = None;
                        shell.input(bytes);
                        port.write_all(bytes)
                    });
                    if let Some(Err(error)) = write {
                        active.fail(
                            t!("serial.write_error", device = device, error = error).to_string(),
                        );
                    }
                    exchange = Some(active);
                }
                Ok(TerminalTransportCommand::SerialIsp(request)) => {
                    if let Some(exchange) = exchange.as_mut() {
                        exchange.cancelled();
                    }
                    if shell.busy() {
                        request.finish(Err(t!("serial.tool.unavailable").to_string()));
                        continue;
                    }
                    if request.stc.is_some() {
                        *external = Some(request);
                        break;
                    }
                    let previous = port.get_configuration()?;
                    let mut handle = port.try_clone()?;
                    let mut settings = previous.clone();
                    settings.set_baud_rate(request.baud)?;
                    settings.set_char_size(serial2::CharSize::Bits8);
                    settings.set_stop_bits(serial2::StopBits::One);
                    settings.set_parity(serial2::Parity::Even);
                    settings.set_flow_control(serial2::FlowControl::None);
                    let mut boot_output = Vec::new();
                    let result = handle
                        .set_configuration(&settings)
                        .map_err(|error| error.to_string())
                        .and_then(|_| {
                            let actual = handle
                                .get_configuration()
                                .map_err(|error| error.to_string())?;
                            if !same_isp_frame(&actual, &settings)
                                .map_err(|error| error.to_string())?
                            {
                                return Err(t!("serial.open.configuration_mismatch").to_string());
                            }
                            discard_isp_input(&received, events, &stop)?;
                            let mut link = IspLink {
                                port: &port,
                                received: &received,
                                pending: VecDeque::new(),
                                request: &request,
                                lost: None,
                            };
                            let result = super::isp::stm32::execute_with_sync(
                                &mut link,
                                &request,
                                isp_synced_baud != Some(request.baud),
                            );
                            if result.is_ok() && request.run && request.image.is_some() {
                                boot_output.extend(link.pending.drain(..));
                            }
                            if let Some(error) = link.lost {
                                send_event(events, TerminalTransportEvent::Failed(error));
                                stop.store(true, Ordering::Release);
                            }
                            result
                        });
                    isp_synced_baud = if result.is_ok() && (request.image.is_none() || !request.run)
                    {
                        Some(request.baud)
                    } else {
                        None
                    };
                    let application_started =
                        result.is_ok() && request.run && request.image.is_some();
                    let restored = handle
                        .set_configuration(&previous)
                        .and_then(|_| {
                            let actual = handle.get_configuration()?;
                            if same_isp_frame(&actual, &previous)? {
                                Ok(())
                            } else {
                                Err(io::Error::other(
                                    t!("serial.open.configuration_mismatch").to_string(),
                                ))
                            }
                        })
                        .map_err(|error| error.to_string())
                        .and_then(|_| {
                            if application_started {
                                Ok(())
                            } else {
                                discard_isp_input(&received, events, &stop)
                            }
                        })
                        .map_err(|error| {
                            t!("serial.isp.restore_failed", error = error).to_string()
                        });
                    if let Err(error) = &restored {
                        stop.store(true, Ordering::Release);
                        send_event(events, TerminalTransportEvent::Failed(error.clone()));
                    }
                    if reject_isp_pending(commands, events) {
                        stop.store(true, Ordering::Release);
                    }
                    let result = restored.and(result);
                    let show_boot_output =
                        application_started && result.is_ok() && !stop.load(Ordering::Acquire);
                    request.finish(result);
                    if show_boot_output && !boot_output.is_empty() {
                        send_event(events, TerminalTransportEvent::Output(boot_output));
                    }
                    shell.invalidate_debug_prompt();
                }
                Ok(TerminalTransportCommand::ShareSerialDebug(share)) => {
                    debug = SerialDebugCapture(Some((share, shell.debug_decoder())));
                }
                Ok(TerminalTransportCommand::SetSerialBaud {
                    baud: requested,
                    reply,
                }) => {
                    let result = (|| -> io::Result<()> {
                        if requested == 0 || shell.busy() {
                            return Err(io::Error::other(
                                t!("serial.tool.unavailable").to_string(),
                            ));
                        }
                        if let Some(active) = exchange.as_mut() {
                            active.take_over();
                        }
                        let previous = port.get_configuration()?;
                        let mut settings = previous.clone();
                        settings.set_baud_rate(requested)?;
                        let mut handle = port.try_clone()?;
                        handle.set_configuration(&settings)?;
                        if handle.get_configuration()?.get_baud_rate()? != requested {
                            handle.set_configuration(&previous)?;
                            return Err(io::Error::other(
                                t!("serial.tool.invalid_baud").to_string(),
                            ));
                        }
                        baud = requested;
                        port.diagnostics.lock().unwrap().snapshot.configuration =
                            ObservedPort::new(port.port.clone())?
                                .snapshot()
                                .configuration;
                        Ok(())
                    })();
                    let _ = reply.send(result.map_err(|error| error.to_string()));
                }
                Ok(TerminalTransportCommand::WriteData(bytes)) => {
                    if let Some(exchange) = exchange.as_mut() {
                        exchange.take_over();
                    }
                    isp_synced_baud = None;
                    shell.invalidate_debug_prompt();
                    port.write_all(&bytes)?;
                }
                Ok(TerminalTransportCommand::SerialWriteChecked { bytes, reply }) => {
                    if let Some(exchange) = exchange.as_mut() {
                        exchange.take_over();
                    }
                    isp_synced_baud = None;
                    let result = if shell.busy() {
                        Err(io::Error::other(t!("serial.tool.unavailable").to_string()))
                    } else {
                        shell.input(&bytes);
                        port.write_all(&bytes)
                    };
                    let _ = reply.send(result.map_err(|error| error.to_string()));
                }
                Ok(command @ TerminalTransportCommand::CommandGroupWrite { .. }) => {
                    group_write = Some(command)
                }
                Ok(TerminalTransportCommand::Write(bytes)) => {
                    if let Some(exchange) = exchange.as_mut() {
                        exchange.take_over();
                    }
                    isp_synced_baud = None;
                    let debug_running = shell.debug_busy();
                    if bytes.contains(&3) {
                        pending_input.clear();
                    }
                    if !shell.input(&bytes) {
                        if !debug_running {
                            pending_input.extend_from_slice(&bytes);
                        }
                        continue;
                    }
                    if let Err(error) = port.write_all(&bytes)
                        && !stop.swap(true, Ordering::AcqRel)
                    {
                        send_event(
                            events,
                            TerminalTransportEvent::Failed(
                                t!("serial.write_error", device = device, error = error).into(),
                            ),
                        );
                    }
                }
                Ok(TerminalTransportCommand::Exec(request)) => {
                    if let Some(script) = shell.execute(request) {
                        lines.extend(script);
                        next_line = Instant::now();
                    }
                }
                Ok(TerminalTransportCommand::Monitor(request)) => {
                    if let Some(script) = shell.monitor(request) {
                        lines.extend(script);
                        next_line = Instant::now();
                    }
                }
                Ok(TerminalTransportCommand::SerialTransfer(request)) => {
                    if let Some(command) = shell.transfer(request) {
                        if let Some(active) = exchange.as_mut() {
                            active.take_over();
                        }
                        port.write_all(&command)?;
                    }
                }
                Ok(TerminalTransportCommand::SendBreak) => {
                    if let Some(active) = exchange.as_mut() {
                        active.take_over();
                    }
                    shell.invalidate_debug_prompt();
                    send_break(&port);
                }
                Ok(TerminalTransportCommand::Shutdown)
                | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(exchange) = exchange.as_mut() {
                        exchange.disconnected();
                    }
                    stop.store(true, Ordering::Release);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    poll_debug = true;
                }
                Ok(_) => {}
            }
        }
        Ok(())
    })();
    stop.store(true, Ordering::Release);
    if let Some(exchange) = exchange.as_mut() {
        exchange.disconnected();
    }
    drop(received);
    let _ = reader.join();
    let snapshot = port.snapshot();
    tracing::info!(device, received=snapshot.received, transmitted=snapshot.transmitted, errors=snapshot.errors,
        first_received_ms=?snapshot.first_received_ms, "Serial connection statistics");
    send_event(events, TerminalTransportEvent::SerialDiagnostics(snapshot));
    result
}

struct IspLink<'a> {
    port: &'a ObservedPort,
    received: &'a mpsc::Receiver<SerialRead>,
    pending: VecDeque<u8>,
    request: &'a super::isp::IspRequest,
    lost: Option<String>,
}

fn same_isp_frame(left: &serial2::Settings, right: &serial2::Settings) -> io::Result<bool> {
    #[cfg(windows)]
    if !super::windows::same(left, right) {
        return Ok(false);
    }
    Ok(left.get_baud_rate()? == right.get_baud_rate()?
        && left.get_char_size()? == right.get_char_size()?
        && left.get_parity()? == right.get_parity()?
        && left.get_stop_bits()? == right.get_stop_bits()?
        && left.get_flow_control()? == right.get_flow_control()?)
}

/// Drop writes queued while ISP owned the wire, including parser replies
/// racing the UI gate. Never replay them into a bootloader after cancellation.
fn reject_isp_pending(
    commands: &mpsc::Receiver<TerminalTransportCommand>,
    events: &Sender<TerminalTransportEvent>,
) -> bool {
    let mut shutdown = false;
    loop {
        let command = match commands.try_recv() {
            Ok(command) => command,
            Err(mpsc::TryRecvError::Empty) => return shutdown,
            Err(mpsc::TryRecvError::Disconnected) => return true,
        };
        let error = t!("serial.tool.unavailable").to_string();
        match command {
            TerminalTransportCommand::Shutdown => shutdown = true,
            TerminalTransportCommand::SerialExchange(request) => {
                let _ = request
                    .reply
                    .send(Err(t!("serial.tool.unavailable").to_string()));
            }
            TerminalTransportCommand::SerialWriteChecked { reply, .. }
            | TerminalTransportCommand::SetSerialBaud { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            TerminalTransportCommand::CommandGroupWrite { id, .. } => {
                send_event(
                    events,
                    TerminalTransportEvent::CommandGroupWritten { id, success: false },
                );
            }
            TerminalTransportCommand::SerialIsp(request) => request.finish(Err(error)),
            TerminalTransportCommand::Exec(request)
            | TerminalTransportCommand::Monitor(request)
            | TerminalTransportCommand::SerialTransfer(request) => {
                let _ = request.reply.send(Err(error));
            }
            TerminalTransportCommand::OpenSftp(request) => {
                let _ = request.reply.send(Err(error));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod isp_queue_tests {
    use super::*;

    #[test]
    fn writes_during_isp_are_rejected_and_shutdown_is_preserved() {
        let (send, receive) = mpsc::channel();
        let (events, _) = async_channel::unbounded();
        let (reply, answer) = mpsc::channel();
        send.send(TerminalTransportCommand::Write(b"stale".to_vec()))
            .unwrap();
        send.send(TerminalTransportCommand::SerialWriteChecked {
            bytes: vec![1],
            reply,
        })
        .unwrap();
        send.send(TerminalTransportCommand::Shutdown).unwrap();
        assert!(reject_isp_pending(&receive, &events));
        assert!(answer.recv().unwrap().is_err());
        assert!(receive.try_recv().is_err());
        send.send(TerminalTransportCommand::Write(b"new input".to_vec()))
            .unwrap();
        assert!(
            matches!(receive.recv().unwrap(), TerminalTransportCommand::Write(bytes) if bytes == b"new input")
        );
    }
}

fn discard_isp_input(
    received: &mpsc::Receiver<SerialRead>,
    events: &Sender<TerminalTransportEvent>,
    stop: &AtomicBool,
) -> Result<(), String> {
    for _ in 0..32 {
        match received.try_recv() {
            Ok(SerialRead::Output(_)) => {}
            Err(mpsc::TryRecvError::Empty) => break,
            failure => {
                let error = match failure {
                    Ok(SerialRead::Lost(error)) => error,
                    _ => t!("serial.tool.unavailable").to_string(),
                };
                stop.store(true, Ordering::Release);
                send_event(events, TerminalTransportEvent::Failed(error.clone()));
                return Err(error);
            }
        }
    }
    Ok(())
}

impl super::isp::stm32::Link for IspLink<'_> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.request.check_cancelled()?;
        self.port
            .write_all(bytes)
            .map_err(|error| error.to_string())
    }

    fn read(&mut self, count: usize, timeout: Duration) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + timeout;
        let mut result = Vec::with_capacity(count);
        while result.len() < count {
            self.request.check_cancelled()?;
            if let Some(byte) = self.pending.pop_front() {
                result.push(byte);
                continue;
            }
            if Instant::now() >= deadline {
                return Err(t!("serial.isp.timeout").to_string());
            }
            match self.received.recv_timeout(Duration::from_millis(50)) {
                Ok(SerialRead::Output(bytes)) => self.pending.extend(bytes),
                Ok(SerialRead::Lost(error)) => {
                    self.lost = Some(error.clone());
                    return Err(error);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.lost = Some(t!("serial.tool.unavailable").to_string());
                    return Err(t!("serial.tool.unavailable").to_string());
                }
            }
        }
        Ok(result)
    }
}

#[derive(Default)]
struct SerialDebugCapture(
    Option<(
        Arc<shellrs_lan::SerialDebugShare>,
        crate::terminal::TerminalDecoder,
    )>,
);

impl SerialDebugCapture {
    fn append(&mut self, bytes: &[u8]) {
        if let Some((share, decoder)) = &mut self.0
            && share.is_active()
            && !bytes.is_empty()
        {
            let decoded = decoder.decode(bytes, false);
            share.append(&String::from_utf8_lossy(&decoded));
        }
    }
}

impl Drop for SerialDebugCapture {
    fn drop(&mut self) {
        if let Some((share, _)) = &self.0 {
            share.revoke();
        }
    }
}

/// Hand what comes in to the terminal until `stop`, or until the port goes
/// away, which ends the terminal with why.
fn read(port: &ObservedPort, device: &str, stop: &AtomicBool, raw: mpsc::SyncSender<SerialRead>) {
    let mut buffer = [0_u8; 8192];
    #[cfg(windows)]
    let mut recoveries = 0;
    while !stop.load(Ordering::Acquire) {
        let lost = match port.read(&mut buffer) {
            Ok(0) => t!("serial.lost", device = device),
            Ok(count) => {
                #[cfg(windows)]
                {
                    recoveries = 0;
                }
                port.diagnostics.lock().unwrap().received(count);
                if raw
                    .send(SerialRead::Output(buffer[..count].to_vec()))
                    .is_err()
                {
                    break;
                }
                continue;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                ) =>
            {
                #[cfg(windows)]
                {
                    recoveries = 0;
                }
                continue;
            }
            Err(error) => {
                port.diagnostics.lock().unwrap().error(&error);
                #[cfg(windows)]
                if recoveries < 3 && port.refresh_status().is_ok_and(|flags| flags & 0x1f != 0) {
                    recoveries += 1;
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                t!("serial.lost_error", device = device, error = error)
            }
        };
        // Said once, unless the terminal was shutting down anyway.
        if !stop.load(Ordering::Acquire) {
            let _ = raw.send(SerialRead::Lost(lost.into()));
        }
        break;
    }
}

/// Hold the line in the break condition for [`BREAK_LENGTH`]. A port that
/// cannot (a pseudo-terminal) carries on as it was.
fn send_break(port: &SerialPort) {
    if port.set_break(true).is_ok() {
        thread::sleep(BREAK_LENGTH);
        let _ = port.set_break(false);
    }
}

fn char_size(bits: DataBits) -> serial2::CharSize {
    match bits {
        DataBits::Five => serial2::CharSize::Bits5,
        DataBits::Six => serial2::CharSize::Bits6,
        DataBits::Seven => serial2::CharSize::Bits7,
        DataBits::Eight => serial2::CharSize::Bits8,
    }
}

fn parity(parity: Parity) -> serial2::Parity {
    match parity {
        Parity::None => serial2::Parity::None,
        Parity::Odd => serial2::Parity::Odd,
        Parity::Even => serial2::Parity::Even,
    }
}

fn stop_bits(bits: StopBits) -> serial2::StopBits {
    match bits {
        StopBits::One => serial2::StopBits::One,
        StopBits::Two => serial2::StopBits::Two,
    }
}

fn flow_control(flow: FlowControl) -> serial2::FlowControl {
    match flow {
        FlowControl::None => serial2::FlowControl::None,
        FlowControl::RtsCts => serial2::FlowControl::RtsCts,
        FlowControl::XonXoff => serial2::FlowControl::XonXoff,
    }
}

/// The other end of the line is a pseudo-terminal: its slave is opened by
/// name like a real device, and the test reads and writes its master. A
/// pseudo-terminal has no rate to set (macOS refuses), so the tests open it
/// as it is and hold it as [`open`] does.
#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::time::Instant;

    use portable_pty::{MasterPty, PtySize, native_pty_system};

    use super::*;
    use crate::host::SerialSettings;

    struct Line {
        master: Box<dyn MasterPty + Send>,
        device: String,
    }

    fn line() -> Line {
        let pair = native_pty_system()
            .openpty(PtySize::default())
            .expect("pty opens");
        let device = pair
            .master
            .tty_name()
            .expect("pty has a name")
            .to_string_lossy()
            .into_owned();
        // Only the transport keeps the device open, as with a real port.
        drop(pair.slave);
        Line {
            master: pair.master,
            device,
        }
    }

    struct Running {
        commands: mpsc::Sender<TerminalTransportCommand>,
        events: async_channel::Receiver<TerminalTransportEvent>,
        worker: thread::JoinHandle<Result<()>>,
    }

    /// `device` held as [`open`] holds a port, raw as [`open`] makes it
    /// but at whatever rate it has.
    fn open_as_is(device: &str) -> io::Result<SerialPort> {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(device)?;
        // SAFETY: the termios is filled in by `tcgetattr` before it is
        // read, and the descriptor is the file's own.
        unsafe {
            let mut termios = std::mem::zeroed();
            if libc::tcgetattr(file.as_raw_fd(), &mut termios) == 0 {
                libc::cfmakeraw(&mut termios);
                libc::tcsetattr(file.as_raw_fd(), libc::TCSANOW, &termios);
            }
        }
        hold(SerialPort::from(std::os::fd::OwnedFd::from(file)))
    }

    /// The transport's loop on `device`.
    fn serve_line(device: &str) -> Running {
        let port = open_as_is(device).expect("the line opens");
        let (commands, command_receiver) = mpsc::channel();
        let (events, event_receiver) = async_channel::unbounded();
        let device = device.to_owned();
        let worker =
            thread::spawn(move || serve(Arc::new(port), &device, command_receiver, &events));
        Running {
            commands,
            events: event_receiver,
            worker,
        }
    }

    /// The next event other than output.
    fn next_event(running: &Running) -> Option<TerminalTransportEvent> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match running.events.try_recv() {
                Ok(TerminalTransportEvent::Output(_)) => {}
                Ok(event) => return Some(event),
                Err(async_channel::TryRecvError::Empty) => thread::sleep(Duration::from_millis(5)),
                Err(async_channel::TryRecvError::Closed) => return None,
            }
        }
        None
    }

    fn output_until(running: &Running, expected: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        while Instant::now() < deadline && !String::from_utf8_lossy(&output).contains(expected) {
            match running.events.try_recv() {
                Ok(TerminalTransportEvent::Output(bytes)) => output.extend(bytes),
                Ok(_) | Err(async_channel::TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(async_channel::TryRecvError::Closed) => break,
            }
        }
        String::from_utf8_lossy(&output).into_owned()
    }

    #[test]
    fn bytes_go_both_ways_until_shutdown() {
        let line = line();
        let running = serve_line(&line.device);
        assert_eq!(next_event(&running), Some(TerminalTransportEvent::Started));

        let mut writer = line.master.take_writer().unwrap();
        writer.write_all(b"login: ").unwrap();
        writer.flush().unwrap();
        assert!(output_until(&running, "login: ").contains("login: "));

        let mut reader = line.master.try_clone_reader().unwrap();
        running
            .commands
            .send(TerminalTransportCommand::SendBreak)
            .unwrap();
        running
            .commands
            .send(TerminalTransportCommand::Write(b"root\r".to_vec()))
            .unwrap();
        let mut typed = [0_u8; 5];
        reader.read_exact(&mut typed).unwrap();
        assert_eq!(&typed, b"root\r");

        let started = Instant::now();
        running
            .commands
            .send(TerminalTransportCommand::Shutdown)
            .unwrap();
        running.worker.join().unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// macOS keeps a real port to its holder, but not a pseudo-terminal.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_terminal_finds_the_port_taken() {
        let line = line();
        let _first = open_as_is(&line.device).unwrap();
        let error = open_as_is(&line.device).unwrap_err();
        assert_eq!(
            open_error(&line.device, &error),
            format!("串口 {} 已被占用：另一个标签或程序正在用它", line.device)
        );
    }

    #[test]
    fn the_port_going_away_ends_the_terminal_with_why() {
        let line = line();
        let running = serve_line(&line.device);
        assert_eq!(next_event(&running), Some(TerminalTransportEvent::Started));

        drop(line.master);
        match next_event(&running) {
            Some(TerminalTransportEvent::Failed(message)) => {
                assert!(message.contains("已断开"), "{message}");
            }
            other => panic!("the terminal was told {other:?}"),
        }
        running.worker.join().unwrap().unwrap();
    }

    #[test]
    fn a_test_says_why_a_line_would_not_open() {
        let line = SerialLine {
            device: "/dev/no-such-serial-port".into(),
            settings: SerialSettings::default(),
        };
        assert_eq!(
            check(&line),
            Err("找不到串口设备 /dev/no-such-serial-port".to_string())
        );
    }

    #[test]
    fn a_device_that_is_not_there_says_so() {
        let (_commands, command_receiver) = mpsc::channel();
        let (events, _event_receiver) = async_channel::unbounded();
        let error = SerialTransportProvider
            .factory_for(&SerialLine {
                device: "/dev/no-such-serial-port".into(),
                settings: SerialSettings::default(),
            })
            .create()
            .run(TerminalSize::DEFAULT, command_receiver, events)
            .unwrap_err()
            .to_string();
        assert_eq!(error, "找不到串口设备 /dev/no-such-serial-port");
    }
}
