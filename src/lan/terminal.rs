use std::io;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use shellrs_lan::{
    Core, DeviceEvent, DeviceInput, DeviceKind, DeviceSize, SharedDevice, SharedHost,
};

use crate::terminal::{
    ActiveSerialExchange, SerialTerminalTransportProvider, SharedTerminalTransportFactory,
    TerminalSize, TerminalTransport, TerminalTransportCommand, TerminalTransportEvent,
    TerminalTransportFactory, send_event,
};

#[derive(Clone)]
pub(crate) struct DeviceTerminalFactory {
    core: Arc<Core>,
    peer: String,
    target: TerminalTarget,
}

#[derive(Clone)]
enum TerminalTarget {
    Device(SharedDevice),
    Ssh(SharedHost),
}

impl DeviceTerminalFactory {
    pub fn new(core: Arc<Core>, peer: String, device: SharedDevice) -> Self {
        Self {
            core,
            peer,
            target: TerminalTarget::Device(device),
        }
    }

    pub fn ssh(core: Arc<Core>, peer: String, host: SharedHost) -> Self {
        Self {
            core,
            peer,
            target: TerminalTarget::Ssh(host),
        }
    }
}

impl SerialTerminalTransportProvider for DeviceTerminalFactory {
    fn factory_for(&self, _: &crate::host::SerialLine) -> SharedTerminalTransportFactory {
        Arc::new(self.clone())
    }
}

impl TerminalTransportFactory for DeviceTerminalFactory {
    fn create(&self) -> Box<dyn TerminalTransport> {
        Box::new(self.clone())
    }
}

impl TerminalTransport for DeviceTerminalFactory {
    fn run(
        self: Box<Self>,
        initial_size: TerminalSize,
        commands: mpsc::Receiver<TerminalTransportCommand>,
        events: async_channel::Sender<TerminalTransportEvent>,
    ) -> Result<()> {
        let size = DeviceSize::new(
            initial_size.columns().clamp(1, 1000) as u16,
            initial_size.rows().clamp(1, 1000) as u16,
        )?;
        let (input, received) = mpsc::sync_channel(32);
        let cancelled = Arc::new(AtomicBool::new(false));
        let exchange: Arc<std::sync::Mutex<Option<ActiveSerialExchange>>> =
            Arc::new(std::sync::Mutex::new(None));
        let worker_cancelled = cancelled.clone();
        let worker_events = events.clone();
        let worker_exchange = exchange.clone();
        let core = self.core.clone();
        let peer = self.peer.clone();
        let target = self.target.clone();
        let worker = std::thread::Builder::new()
            .name("shelllf-lan-terminal".into())
            .spawn(move || {
                let mut forward = |event| {
                    if let DeviceEvent::Output(bytes) = &event
                        && let Some(exchange) = worker_exchange
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .as_mut()
                    {
                        exchange.receive(bytes, Instant::now());
                    }
                    let event = match event {
                        DeviceEvent::Started => TerminalTransportEvent::Started,
                        DeviceEvent::Output(bytes) => TerminalTransportEvent::Output(bytes),
                        DeviceEvent::Closed => {
                            if let Some(exchange) = worker_exchange
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .as_mut()
                            {
                                exchange.disconnected();
                            }
                            TerminalTransportEvent::Exited {
                                code: 0,
                                signal: None,
                            }
                        }
                        DeviceEvent::Exited { code, signal } => {
                            if let Some(exchange) = worker_exchange
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .as_mut()
                            {
                                exchange.disconnected();
                            }
                            TerminalTransportEvent::Exited { code, signal }
                        }
                    };
                    if send_event(&worker_events, event) {
                        Ok(())
                    } else {
                        Err(io::ErrorKind::BrokenPipe.into())
                    }
                };
                match target {
                    TerminalTarget::Device(device) => core.stream_device(
                        &peer,
                        &device.id,
                        size,
                        received,
                        &worker_cancelled,
                        &mut forward,
                    ),
                    TerminalTarget::Ssh(host) => core.stream_host(
                        &peer,
                        &host.id,
                        size,
                        received,
                        &worker_cancelled,
                        &mut forward,
                    ),
                }
            })?;
        let mut shutdown = false;
        let result = (|| -> Result<()> {
            while !worker.is_finished() {
                if exchange
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_ref()
                    .is_some_and(ActiveSerialExchange::is_finished)
                {
                    exchange
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .take();
                }
                if let Some(active) = exchange
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_mut()
                {
                    active.poll(Instant::now());
                }
                match commands.recv_timeout(Duration::from_millis(20)) {
                    Ok(TerminalTransportCommand::SerialExchange(request)) => {
                        if !matches!(&self.target, TerminalTarget::Device(device) if device.kind == DeviceKind::Serial)
                        {
                            let _ = request
                                .reply
                                .send(Err("This connection is not a serial line".into()));
                            continue;
                        }
                        let mut slot = exchange.lock().unwrap_or_else(|error| error.into_inner());
                        if slot.as_ref().is_some_and(|active| !active.is_finished()) {
                            let _ = request
                                .reply
                                .send(Err("A serial operation is already running".into()));
                            continue;
                        }
                        let mut active = ActiveSerialExchange::new(request);
                        let write = active.bytes_to_write().map(|bytes| {
                            for chunk in bytes.chunks(shellrs_lan::DEVICE_CHUNK) {
                                if input.try_send(DeviceInput::Write(chunk.to_vec())).is_err() {
                                    return Err("device_input_backpressure");
                                }
                            }
                            Ok(())
                        });
                        if let Some(Err(reason)) = write {
                            active.fail(reason);
                        }
                        *slot = Some(active);
                    }
                    Ok(
                        TerminalTransportCommand::Write(bytes)
                        | TerminalTransportCommand::WriteData(bytes),
                    ) => {
                        if let Some(active) = exchange
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .as_mut()
                        {
                            active.take_over();
                        }
                        for chunk in bytes.chunks(shellrs_lan::DEVICE_CHUNK) {
                            ensure!(
                                input.try_send(DeviceInput::Write(chunk.to_vec())).is_ok(),
                                "device_input_backpressure"
                            );
                        }
                    }
                    Ok(TerminalTransportCommand::CommandGroupWrite {
                        id,
                        bytes,
                        cancelled,
                    }) => {
                        let success = !cancelled.load(Ordering::Acquire) && {
                            let mut slot =
                                exchange.lock().unwrap_or_else(|error| error.into_inner());
                            if let Some(active) = slot.as_mut() {
                                active.take_over();
                            }
                            input.try_send(DeviceInput::Write(bytes.to_vec())).is_ok()
                        };
                        send_event(
                            &events,
                            TerminalTransportEvent::CommandGroupWritten { id, success },
                        );
                    }
                    Ok(TerminalTransportCommand::Resize(size)) => {
                        let size = DeviceSize::new(
                            size.columns().clamp(1, 1000) as u16,
                            size.rows().clamp(1, 1000) as u16,
                        )?;
                        ensure!(
                            input.try_send(DeviceInput::Resize(size)).is_ok(),
                            "device_input_backpressure"
                        );
                    }
                    Ok(TerminalTransportCommand::SendBreak) if matches!(&self.target, TerminalTarget::Device(device) if device.kind == DeviceKind::Serial) =>
                    {
                        if let Some(active) = exchange
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .as_mut()
                        {
                            active.take_over();
                        }
                        ensure!(
                            input.try_send(DeviceInput::Break).is_ok(),
                            "device_input_backpressure"
                        );
                    }
                    Ok(TerminalTransportCommand::Shutdown)
                    | Err(mpsc::RecvTimeoutError::Disconnected) => {
                        if let Some(active) = exchange
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .as_mut()
                        {
                            active.disconnected();
                        }
                        shutdown = true;
                        break;
                    }
                    Ok(
                        TerminalTransportCommand::Exec(request)
                        | TerminalTransportCommand::Monitor(request)
                        | TerminalTransportCommand::SerialTransfer(request),
                    ) => {
                        let _ = request
                            .reply
                            .send(Err(
                                crate::i18n::t!("lan.devices.no_side_channels").to_string()
                            ));
                    }
                    Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
            Ok(())
        })();
        cancelled.store(true, Ordering::Release);
        drop(input);
        if let Some(active) = exchange
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_mut()
        {
            active.disconnected();
        }
        let finished = worker
            .join()
            .map_err(|_| anyhow::anyhow!("device_connection_lost"))?;
        if shutdown {
            return Ok(());
        }
        result.and(finished).map_err(|error| {
            let error = if matches!(&self.target, TerminalTarget::Ssh(_))
                && error.to_string().contains("device_request_refused")
            {
                anyhow::anyhow!("shared_host_terminal_unavailable")
            } else {
                error
            };
            anyhow::anyhow!(super::describe_error(&error))
        })
    }
}
