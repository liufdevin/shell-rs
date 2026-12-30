use std::cell::{Cell, RefCell};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::COUNT;
use alacritty_terminal::term::search::RegexSearch;
use alacritty_terminal::term::{ClipboardType, Config, Osc52, TermMode};
use alacritty_terminal::vte::ansi::{
    Color, CursorShape, CursorStyle, Processor, Rgb, Timeout as _,
};
use futures::future::{Either, select};
use gpui_kit::{App, SharedString};
use smol_str::SmolStr;

use crate::connection::{ConnectionPrompt, ConnectionPromptReply, Latency};
use crate::host::{HostOs, TerminalEncoding};
use crate::i18n::t;

use super::directory::ReportedDirectory;
use super::encoding::{TerminalDecoder, encode_input};
use super::highlight::{
    HighlightColor, KeywordHit, LineWatcher, SharedHighlights, TerminalHighlights,
    advance_watching, current,
};
use super::links::{LinkMarker, url_search, visible_links};
use super::log_filter::LogSource;
use super::notices::{NoticeScanner, ProgramNotice, TerminalNotice};
use super::run::{BusyReason, RunFailure, RunHandle};
use super::search::{
    MatchMarker, SearchDirection, SearchMark, SearchOptions, SearchPosition, TerminalSearch,
    safe_line_search_left, visible_matches,
};
use super::session_io::{
    BackspaceKey, Recording, SerialDataModes, SessionIo, TerminalConnectionSettings,
    TerminalOptions, format_hex,
};
use super::zmodem::{Fed, Shown, Zmodem, ZmodemControl, ZmodemDirection, ZmodemReply};
use super::{
    ExecRequest, ExecResult, SerialExchangeOutcome, SerialExpect, SharedTerminalTransportFactory,
    TerminalChannels, TerminalColors, TerminalInteraction, TerminalLifecycle, TerminalSize,
    TerminalStatus, TerminalTheme, TerminalTransportCommand, TerminalTransportEvent,
};

pub type AlacrittyTerm = Term<TerminalEventProxy>;
type ReconnectFactory = Arc<dyn Fn(&App) -> Option<SharedTerminalTransportFactory>>;

const AI_CITATION_PATTERN: &str = r"\x{e200}cite\x{e202}turn[0-9]+(?:view|search)[0-9]+(?:\x{e202}turn[0-9]+(?:view|search)[0-9]+)*\x{e201}";

const OUTPUT_QUEUE_CAPACITY: usize = 64;
const RESIZE_REDRAW_TIMEOUT: Duration = Duration::from_millis(300);

fn observe_serial_output(
    io: &SessionIo,
    state: &Mutex<Option<super::serial_tools::SerialToolState>>,
    commands: &mpsc::Sender<TerminalTransportCommand>,
    bytes: &[u8],
    suspended: bool,
) {
    if io.serial.load(Ordering::Acquire)
        && !io.serial_isp_active.load(Ordering::Acquire)
        && let Some(state) = state.lock().unwrap().as_mut()
        && let Some(reply) = state.receive(bytes, Instant::now(), suspended)
    {
        let _ = commands.send(TerminalTransportCommand::Write(reply));
    }
}

#[derive(Clone, Default)]
struct DisplaySearches {
    links: Rc<RefCell<Option<RegexSearch>>>,
    citations: Rc<RefCell<Option<RegexSearch>>>,
}

impl gpui_kit::Global for DisplaySearches {}

impl DisplaySearches {
    fn links(
        &self,
        term: &AlacrittyTerm,
    ) -> Vec<(alacritty_terminal::term::search::Match, SharedString)> {
        visible_links(term, self.links.borrow_mut().get_or_insert_with(url_search))
    }

    fn citations(&self, term: &AlacrittyTerm) -> Vec<alacritty_terminal::term::search::Match> {
        visible_matches(
            term,
            self.citations.borrow_mut().get_or_insert_with(|| {
                RegexSearch::new(AI_CITATION_PATTERN).expect("the citation pattern is valid")
            }),
        )
    }
}

#[derive(Default)]
struct EventPolling {
    idle_ticks: u32,
}

impl EventPolling {
    fn interval(&self, focused: bool) -> Duration {
        if focused || self.idle_ticks < 8 {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(100)
        }
    }

    fn observe(&mut self, active: bool) {
        self.idle_ticks = if active {
            0
        } else {
            self.idle_ticks.saturating_add(1)
        };
    }
}

fn cell_text(cell: &alacritty_terminal::term::cell::Cell) -> SmolStr {
    std::iter::once(cell.c)
        .chain(cell.zerowidth().unwrap_or_default().iter().copied())
        .collect()
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct TerminalCell {
    pub character: SmolStr,
    pub foreground: Color,
    pub background: Color,
    pub flags: Flags,
    pub selected: bool,
    pub search: SearchMark,
    /// The link the cell belongs to, an index into the snapshot's `links`.
    pub link: Option<usize>,
    /// The color a 关键字高亮 rule shows the cell in, when one matches it.
    pub highlight: Option<HighlightColor>,
}

#[derive(Clone, Debug)]
pub struct TerminalSnapshot {
    pub timestamps: Vec<Option<super::LineTimestamp>>,
    pub columns: usize,
    pub rows: usize,
    pub cells: Vec<TerminalCell>,
    pub cursor_row: Option<usize>,
    pub cursor_column: usize,
    pub cursor_shape: CursorShape,
    pub cursor_blinking: bool,
    pub display_offset: usize,
    /// The lines above the screen, which the view can scroll back through.
    pub history_size: usize,
    pub colors: [Option<Rgb>; COUNT],
    /// The addresses of the links on screen, by the cells' `link`.
    pub links: Vec<gpui_kit::SharedString>,
}

impl TerminalSnapshot {
    pub fn visible_text(&self) -> String {
        self.cells
            .chunks(self.columns)
            .map(|row| {
                row.iter()
                    .filter(|cell| !cell.flags.contains(Flags::WIDE_CHAR_SPACER))
                    .map(|cell| {
                        if cell.flags.contains(Flags::HIDDEN) {
                            " "
                        } else {
                            cell.character.as_str()
                        }
                    })
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub struct TerminalEngine {
    encoding: TerminalEncoding,
    factory: SharedTerminalTransportFactory,
    runtime: TerminalRuntime,
    output_activity: RefCell<OutputActivity>,
    input_revision: Cell<u64>,
    lifecycle: TerminalLifecycle,
    title: Option<String>,
    /// The connection's latest round trip, while one is running.
    latency: Option<Latency>,
    /// The open find, if any. Rendering reads it through `&self` and still
    /// has to advance the search engine's cache, hence the `RefCell`.
    search: RefCell<Option<TerminalSearch>>,
    display_searches: DisplaySearches,
    focused: Rc<Cell<bool>>,
    poll_wakeup: async_channel::Sender<()>,
    /// The 关键字高亮 rules, shared with the parser thread, which checks new
    /// lines against them; swapped when the settings change them.
    highlights: SharedHighlights,
    _highlights_observer: gpui_kit::Subscription,
    /// The theme, shared with the parser thread, which answers the colors
    /// programs ask for from it.
    theme: SharedTheme,
    _theme_observer: gpui_kit::Subscription,
    _interaction_observer: gpui_kit::Subscription,
    /// Where channels beside the shell open: the current runtime's
    /// connection, attached on every start.
    channels: TerminalChannels,
    /// The folder the shell last reported on this connection.
    directory: Option<ReportedDirectory>,
    reconnect_on_enter: bool,
    generation: u64,
    output_revision: u64,
    size: TerminalSize,
    resize_frame: RefCell<Option<ResizeFrame>>,
    resize_frame_task: Option<gpui_kit::Task<()>>,
    next_resize_frame: u64,
    event_sender: mpsc::Sender<TerminalUiEvent>,
    event_task: Option<gpui_kit::Task<()>>,
    io: Arc<SessionIo>,
    remote: bool,
    shared_shell: bool,
    serial_name: Option<String>,
    reconnect_allowed: bool,
    reconnect_task: Option<gpui_kit::Task<()>>,
    reconnect_settings: TerminalConnectionSettings,
    reconnect_factory: Option<ReconnectFactory>,
}

struct ResizeFrame {
    id: u64,
    snapshot: TerminalSnapshot,
    synchronized_frames: u64,
    hide_ai_citations: bool,
}

impl TerminalEngine {
    pub(crate) fn serial_tool_encoding(&self) -> TerminalEncoding {
        self.encoding
    }

    pub(super) fn command_group_status(&self) -> super::CommandGroupStatus {
        self.runtime.command_group.lock().unwrap().status()
    }

    pub(super) fn start_command_group(
        &self,
        name: String,
        steps: Vec<crate::host::SnippetStep>,
    ) -> Result<(), SharedString> {
        let mut group = self.runtime.command_group.lock().unwrap();
        if !self.lifecycle.accepts_input()
            || self.serial_isp_active()
            || self.runtime.transferring()
            || lock_run(&self.runtime.run)
                .as_ref()
                .is_some_and(RunHandle::is_active)
            || group.status().is_active()
            || self.sends_hex()
            || self.io.displays_hex()
            || self.mode().contains(TermMode::ALT_SCREEN)
        {
            return Err(t!("snippets.group.unavailable"));
        }
        group.start(name, steps, self.runtime.encoding, Instant::now())
    }

    pub(super) fn poll_command_group(&self) -> super::CommandGroupStatus {
        let available = self.lifecycle.accepts_input()
            && !self.runtime.transferring()
            && !lock_run(&self.runtime.run)
                .as_ref()
                .is_some_and(RunHandle::is_active)
            && !self.sends_hex()
            && !self.io.displays_hex()
            && !self.mode().contains(TermMode::ALT_SCREEN);
        let mut group = self.runtime.command_group.lock().unwrap();
        if available {
            group.poll(
                self.runtime.encoding,
                &self.runtime.commands,
                Instant::now(),
            );
        } else {
            group.stop(super::CommandGroupStatus::Unavailable);
        }
        group.status()
    }

    pub(super) fn stop_command_group(&self) {
        self.runtime
            .stop_command_group(super::CommandGroupStatus::Stopped);
    }
    pub(crate) fn serial_tool_snapshot(&self) -> super::serial_tools::SerialToolSnapshot {
        self.runtime
            .serial_tool
            .lock()
            .unwrap()
            .as_ref()
            .map(|state| state.snapshot())
            .unwrap_or_default()
    }

    pub(super) fn serial_diagnostics(&self) -> Option<crate::serial::SerialDiagnostics> {
        self.runtime
            .serial_tool
            .lock()
            .unwrap()
            .as_ref()?
            .diagnostics
            .clone()
    }

    pub(crate) fn serial_tool_capture(&self, enabled: bool) {
        if self.serial_name.is_some() {
            self.runtime
                .serial_tool
                .lock()
                .unwrap()
                .get_or_insert_with(Default::default)
                .capturing = enabled;
        }
    }

    pub(crate) fn serial_tool_clear(&self) {
        if let Some(state) = self.runtime.serial_tool.lock().unwrap().as_mut() {
            state.clear();
        }
    }

    pub(crate) fn serial_tool_rule(
        &self,
        rule: Option<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), SharedString> {
        if rule.is_some() {
            self.serial_tool_ready()?;
        }
        let mut tools = self.runtime.serial_tool.lock().unwrap();
        let state = tools.get_or_insert_with(Default::default);
        if rule.is_some() && state.exchange_active() {
            return Err(t!("serial.tool.unavailable"));
        }
        state.configure(rule);
        Ok(())
    }

    pub(crate) fn serial_tool_encode(
        &self,
        text: &str,
        hex: bool,
    ) -> Result<Vec<u8>, SharedString> {
        super::encode_serial_tool(self.encoding, text, hex)
    }

    fn serial_tool_ready(&self) -> Result<(), SharedString> {
        if self.serial_name.is_none()
            || self.serial_isp_active()
            || !matches!(self.lifecycle, TerminalLifecycle::Running)
            || self.runtime.transferring()
            || lock_run(&self.runtime.run)
                .as_ref()
                .is_some_and(RunHandle::is_active)
        {
            return Err(t!("serial.tool.unavailable"));
        }
        Ok(())
    }

    pub(crate) fn serial_isp_active(&self) -> bool {
        self.io.serial_isp_active.load(Ordering::Acquire)
    }

    pub(crate) fn start_serial_isp(
        &self,
        mut request: crate::serial::isp::IspRequest,
    ) -> Result<(), SharedString> {
        self.serial_tool_ready()?;
        if self.command_group_status().is_active() {
            return Err(t!("serial.tool.unavailable"));
        }
        self.io.serial_isp_active.store(true, Ordering::Release);
        request.active = self.io.serial_isp_active.clone();
        self.runtime
            .commands
            .send(TerminalTransportCommand::SerialIsp(request))
            .map_err(|_| t!("serial.tool.unavailable"))
    }

    pub(crate) fn serial_tool_send(&self, bytes: Vec<u8>) -> Result<(), SharedString> {
        self.serial_tool_ready()?;
        self.runtime
            .commands
            .send(TerminalTransportCommand::Write(bytes))
            .map_err(|_| t!("serial.tool.unavailable"))
    }

    pub(crate) fn serial_exchange(
        &self,
        bytes: Option<Vec<u8>>,
        expect: SerialExpect,
        idle_gap: Duration,
        timeout: Duration,
        cancelled: Arc<AtomicBool>,
    ) -> Result<mpsc::Receiver<Result<SerialExchangeOutcome, String>>, SharedString> {
        self.serial_tool_ready()?;
        if self.command_group_status().is_active() {
            return Err(t!("serial.tool.unavailable"));
        }
        let reservation = self
            .runtime
            .serial_tool
            .lock()
            .unwrap()
            .get_or_insert_with(Default::default)
            .reserve_exchange()
            .ok_or_else(|| t!("serial.tool.unavailable"))?;
        let (reply, answer) = mpsc::channel();
        self.runtime
            .commands
            .send(TerminalTransportCommand::SerialExchange(
                super::SerialExchangeRequest {
                    bytes,
                    expect,
                    idle_gap,
                    deadline: Instant::now() + timeout,
                    cancelled,
                    reply,
                    reservation: Some(reservation),
                },
            ))
            .map_err(|_| t!("serial.tool.unavailable"))?;
        Ok(answer)
    }

    pub(crate) fn serial_tool_baud(
        &self,
        baud: u32,
    ) -> Result<mpsc::Receiver<Result<(), String>>, SharedString> {
        self.serial_tool_ready()?;
        let (reply, answer) = mpsc::channel();
        self.runtime
            .commands
            .send(TerminalTransportCommand::SetSerialBaud { baud, reply })
            .map_err(|_| t!("serial.tool.unavailable"))?;
        Ok(answer)
    }

    pub(crate) fn serial_tool_send_checked(
        &self,
        bytes: Vec<u8>,
    ) -> Result<mpsc::Receiver<Result<(), String>>, SharedString> {
        self.serial_tool_ready()?;
        let (reply, answer) = mpsc::channel();
        self.runtime
            .commands
            .send(TerminalTransportCommand::SerialWriteChecked { bytes, reply })
            .map_err(|_| t!("serial.tool.unavailable"))?;
        Ok(answer)
    }

    pub fn set_timestamps_enabled(&mut self, enabled: bool, cx: &mut gpui_kit::Context<Self>) {
        self.io.timestamps_enabled.store(enabled, Ordering::Release);
        self.runtime.timestamps.lock().unwrap().enabled = enabled;
        cx.notify();
    }

    pub fn timestamps_enabled(&self) -> bool {
        self.io.timestamps_enabled.load(Ordering::Acquire)
    }

    pub(super) fn set_output_follow(&self, enabled: bool) {
        use super::session_io::{FOLLOW_OUTPUT, HOLD_OUTPUT};
        self.io.output_follow.store(
            if enabled { FOLLOW_OUTPUT } else { HOLD_OUTPUT },
            Ordering::Release,
        );
        if enabled {
            self.runtime.term.lock().scroll_display(Scroll::Bottom);
        }
    }

    pub(super) fn output_follows(&self) -> bool {
        self.io.output_follow.load(Ordering::Acquire) == super::session_io::FOLLOW_OUTPUT
    }

    pub fn selected_timestamp(&self, end: bool) -> Option<super::LineTimestamp> {
        let term = self.runtime.term.lock();
        let selection = term.selection.as_ref()?.to_range(&*term)?;
        self.runtime.timestamps.lock().unwrap().at(
            &*term,
            if end {
                selection.end.line
            } else {
                selection.start.line
            },
        )
    }

    pub fn timestamp_is_retained(&self, stamp: super::LineTimestamp) -> bool {
        self.runtime.timestamps.lock().unwrap().contains(stamp)
    }

    pub fn visible_timestamps(&self) -> Vec<super::LineTimestamp> {
        let term = self.runtime.term.lock();
        self.runtime
            .timestamps
            .lock()
            .unwrap()
            .visible(&*term)
            .into_iter()
            .flatten()
            .collect()
    }

    pub fn timestamped_selection(&self) -> Option<String> {
        let term = self.runtime.term.lock();
        let times = self.runtime.timestamps.lock().unwrap();
        let range = term.selection.as_ref()?.to_range(&*term)?;
        let mut output = String::new();
        for line in range.start.line.0..=range.end.line.0 {
            let row = &term.grid()[Line(line)];
            let first = if range.is_block || line == range.start.line.0 {
                range.start.column.0
            } else {
                0
            };
            let last = if range.is_block || line == range.end.line.0 {
                range.end.column.0 + 1
            } else {
                row.len()
            };
            if range.is_block
                || line == range.start.line.0
                || line > -(term.history_size() as i32)
                    && !term.grid()[Line(line - 1)][Column(term.columns() - 1)]
                        .flags
                        .contains(Flags::WRAPLINE)
            {
                if !output.is_empty() {
                    output.push('\n');
                }
                let prefix = times
                    .at(&*term, Line(line))
                    .map(|stamp| stamp.full())
                    .unwrap_or_else(|| "--".into());
                output.push_str(&format!("[{prefix}] "));
            }
            let mut text = String::new();
            for column in first..last.min(row.len()) {
                let cell = &row[Column(column)];
                if !cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    if cell.flags.contains(Flags::HIDDEN) {
                        text.push(' ');
                    } else {
                        text.push_str(&cell_text(cell));
                    }
                }
            }
            output.push_str(text.trim_end());
        }
        Some(output)
    }
    pub fn new(factory: SharedTerminalTransportFactory, cx: &mut gpui_kit::Context<Self>) -> Self {
        Self::new_connection(
            factory,
            TerminalOptions::default(),
            TerminalSize::DEFAULT,
            cx,
        )
    }

    pub(super) fn new_connection(
        factory: SharedTerminalTransportFactory,
        options: TerminalOptions,
        size: TerminalSize,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Self {
        let generation = 1;
        // A timer drains this standard channel on the UI thread. Parser
        // threads therefore never wake GPUI's local executor directly, and a
        // burst of terminal bytes results in a single render notification.
        let (event_sender, event_receiver) = mpsc::channel();
        let (poll_wakeup, poll_wakeups) = async_channel::bounded(1);
        let highlights = Arc::new(Mutex::new(TerminalHighlights::current(cx)));
        let theme = Arc::new(Mutex::new(TerminalColors::current(cx).clone()));
        let io = Arc::new(SessionIo::default());
        let TerminalOptions {
            timestamps,
            encoding,
            remote_protocol,
            serial,
            log,
            reconnect,
        } = options;
        io.timestamps_enabled.store(timestamps, Ordering::Release);
        let (serial_name, modes) = serial
            .map(|(name, modes)| (Some(name), modes))
            .unwrap_or_default();
        let remote = remote_protocol.is_some();
        let shared_shell =
            remote_protocol.is_some_and(|protocol| !protocol.is_ssh()) || serial_name.is_some();
        io.serial.store(serial_name.is_some(), Ordering::Release);
        io.receive_hex.store(modes.receive_hex, Ordering::Release);
        io.send_hex.store(modes.send_hex, Ordering::Release);
        io.backspace
            .store(modes.backspace.as_u8(), Ordering::Release);
        if let Some(log) = log {
            match Recording::daily(log, modes.receive_hex) {
                Ok(recording) => io.set_recording(recording),
                Err(error) => io.report_error(error.to_string()),
            }
        }
        let runtime = TerminalRuntime::start(
            generation,
            size,
            factory.create(),
            event_sender.clone(),
            RuntimeOptions {
                encoding,
                highlights: highlights.clone(),
                theme: theme.clone(),
                interaction: TerminalInteraction::current(cx),
                io: io.clone(),
                replay: None,
                kept_timestamps: None,
            },
        );
        let channels = TerminalChannels::default();
        channels.attach(runtime.commands.clone());
        let highlights_observer = cx.observe_global::<TerminalHighlights>(|this, cx| {
            *this
                .highlights
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = TerminalHighlights::current(cx);
            cx.notify();
        });
        let theme_observer = cx.observe_global::<TerminalColors>(|this, cx| {
            *this.theme.lock().unwrap_or_else(|error| error.into_inner()) =
                TerminalColors::current(cx).clone();
        });
        let interaction_observer = cx.observe_global::<TerminalInteraction>(|this, cx| {
            this.runtime
                .term
                .lock()
                .set_options(terminal_config(TerminalInteraction::current(cx)));
            cx.notify();
        });
        let mut this = Self {
            encoding,
            shared_shell,
            factory,
            runtime,
            lifecycle: TerminalLifecycle::Starting,
            title: None,
            latency: None,
            search: RefCell::new(None),
            display_searches: cx.default_global::<DisplaySearches>().clone(),
            focused: Rc::default(),
            poll_wakeup,
            highlights,
            _highlights_observer: highlights_observer,
            theme,
            _theme_observer: theme_observer,
            _interaction_observer: interaction_observer,
            channels,
            directory: None,
            reconnect_on_enter: false,
            generation,
            output_revision: 0,
            output_activity: RefCell::default(),
            input_revision: Cell::new(0),
            size,
            resize_frame: RefCell::default(),
            resize_frame_task: None,
            next_resize_frame: 0,
            event_sender,
            event_task: None,
            io,
            remote,
            serial_name: serial_name.map(|name| {
                name.chars()
                    .filter(|character| !character.is_control())
                    .collect()
            }),
            reconnect_allowed: true,
            reconnect_task: None,
            reconnect_settings: reconnect,
            reconnect_factory: None,
        };
        this.event_task = Some(Self::listen(
            event_receiver,
            this.io.clone(),
            this.focused.clone(),
            poll_wakeups,
            cx,
        ));
        this
    }

    fn listen(
        events: mpsc::Receiver<TerminalUiEvent>,
        io: Arc<SessionIo>,
        focused: Rc<Cell<bool>>,
        poll_wakeups: async_channel::Receiver<()>,
        cx: &mut gpui_kit::Context<Self>,
    ) -> gpui_kit::Task<()> {
        cx.spawn(async move |this, cx| {
            // When the last frame was drawn, and whether output came in
            // since: with the processor drawing, frames are spaced out
            // (`crate::app::frame_due`).
            let mut drawn: Option<Instant> = None;
            let mut undrawn = false;
            let mut polling = EventPolling::default();
            loop {
                let timer = std::pin::pin!(
                    cx.background_executor()
                        .timer(polling.interval(focused.get()))
                );
                let wakeup = std::pin::pin!(poll_wakeups.recv());
                let _ = select(timer, wakeup).await;
                let batch: Vec<_> = events.try_iter().collect();
                let recording_error = io.take_error();
                polling.observe(!batch.is_empty() || undrawn || recording_error.is_some());
                if batch.is_empty() && !undrawn && recording_error.is_none() {
                    continue;
                }
                let now = Instant::now();
                let draw = crate::app::frame_due(drawn, now);
                if this
                    .update(cx, |this, cx| {
                        if let Some(error) = recording_error {
                            cx.emit(TerminalEvent::RecordingFailed(error));
                        }
                        for event in batch {
                            if let Some(event) = this.handle_event(event, cx) {
                                cx.emit(event);
                            }
                        }
                        if draw {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
                undrawn = !draw;
                if draw {
                    drawn = Some(now);
                }
            }
        })
    }

    /// Fold one transport event into the engine's state. Anything the view
    /// must hear about comes back as an event to emit.
    fn handle_event(
        &mut self,
        event: TerminalUiEvent,
        cx: &mut gpui_kit::Context<Self>,
    ) -> Option<TerminalEvent> {
        if event.generation != self.generation {
            return None;
        }

        match event.kind {
            TerminalUiEventKind::ConnectSsh(command) => {
                return Some(TerminalEvent::ConnectSsh(command));
            }
            TerminalUiEventKind::Started => {
                self.lifecycle = TerminalLifecycle::Running;
                self.reconnect_task = None;
                if let Some(name) = &self.serial_name {
                    append_message(&self.runtime.term, &t!("serial.connected", name = name));
                    self.output_revision = self.output_revision.wrapping_add(1);
                }
                return Some(TerminalEvent::Started);
            }
            TerminalUiEventKind::Wakeup => {
                self.output_revision = self.output_revision.wrapping_add(1);
                self.runtime.wakeup_pending.store(false, Ordering::Release);
            }
            TerminalUiEventKind::Title(title) => self.title = sanitize_title(&title),
            TerminalUiEventKind::ResetTitle => self.title = None,
            TerminalUiEventKind::Exited { code, signal } => {
                self.append_reconnect_hint();
                self.lifecycle = TerminalLifecycle::Exited { code, signal };
                self.latency = None;
                self.directory = None;
                self.schedule_reconnect(cx);
            }
            TerminalUiEventKind::Failed(error) => {
                self.append_reconnect_hint();
                self.lifecycle = TerminalLifecycle::Failed(error);
                self.latency = None;
                self.directory = None;
                self.schedule_reconnect(cx);
            }
            // Each prompt reports the folder again: only a change is news.
            TerminalUiEventKind::Directory(directory) => {
                if self.directory.as_ref() != Some(&directory) {
                    self.directory = Some(directory.clone());
                    return Some(TerminalEvent::DirectoryChanged(directory));
                }
            }
            TerminalUiEventKind::Latency(latency) => self.latency = Some(latency),
            TerminalUiEventKind::WorkingDirectory(folder) => {
                return Some(TerminalEvent::WorkingDirectory(folder));
            }
            TerminalUiEventKind::Prompt(prompt) => {
                return Some(TerminalEvent::PromptRequested(prompt));
            }
            TerminalUiEventKind::NeedsLegacyAlgorithms => {
                return Some(TerminalEvent::NeedsLegacyAlgorithms);
            }
            TerminalUiEventKind::HostOs(os) => {
                return Some(TerminalEvent::HostOsDetected(os));
            }
            TerminalUiEventKind::ClipboardStore(text) => {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
            }
            TerminalUiEventKind::Notice(notice) => {
                return Some(TerminalEvent::Notice(notice.cleaned()));
            }
            TerminalUiEventKind::Bell => {
                let line = cursor_line_text(&self.runtime.term.lock());
                return Some(TerminalEvent::Notice(TerminalNotice::bell(&line)));
            }
            TerminalUiEventKind::Keyword(hit) => {
                return Some(TerminalEvent::Notice(TerminalNotice::keyword(
                    &hit.rule, &hit.line,
                )));
            }
            TerminalUiEventKind::ZmodemAsk(direction) => {
                return Some(TerminalEvent::ZmodemAsk(direction));
            }
            TerminalUiEventKind::InputRejected(error) => {
                return Some(TerminalEvent::InputRejected(error));
            }
        }
        None
    }

    pub(super) fn enable_reconnect_on_enter(&mut self) {
        self.reconnect_on_enter = true;
    }

    pub(super) fn disable_reconnect_on_enter(&mut self) {
        self.reconnect_on_enter = false;
    }

    pub(super) fn set_serial_modes(&self, modes: SerialDataModes) {
        self.io.receive_hex.store(
            self.serial_name.is_some() && modes.receive_hex,
            Ordering::Release,
        );
        self.io.send_hex.store(
            self.serial_name.is_some() && modes.send_hex,
            Ordering::Release,
        );
        self.io
            .backspace
            .store(modes.backspace.as_u8(), Ordering::Release);
    }

    pub(super) fn serial_modes(&self) -> SerialDataModes {
        SerialDataModes {
            receive_hex: self.io.displays_hex(),
            send_hex: self.sends_hex(),
            backspace: self.backspace_key(),
        }
    }

    pub(super) fn is_serial(&self) -> bool {
        self.serial_name.is_some()
    }

    pub(super) fn backspace_key(&self) -> BackspaceKey {
        if self.serial_name.is_some() {
            BackspaceKey::from_u8(self.io.backspace.load(Ordering::Acquire))
        } else {
            BackspaceKey::Delete
        }
    }

    pub(super) fn sends_hex(&self) -> bool {
        self.io.send_hex.load(Ordering::Acquire)
    }

    fn schedule_reconnect(&mut self, cx: &mut gpui_kit::Context<Self>) {
        let settings = self.reconnect_settings;
        if !self.remote
            || !self.reconnect_allowed
            || !settings.auto_reconnect
            || self.reconnect_task.is_some()
            || !matches!(
                self.lifecycle,
                TerminalLifecycle::Exited { .. } | TerminalLifecycle::Failed(_)
            )
        {
            return;
        }
        let generation = self.generation;
        append_message(
            &self.runtime.term,
            &t!(
                "terminal.reconnect.waiting",
                seconds = settings.reconnect_delay_secs
            ),
        );
        self.reconnect_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(u64::from(
                    settings.reconnect_delay_secs,
                )))
                .await;
            this.update(cx, |this, cx| {
                this.reconnect_task = None;
                if this.generation == generation
                    && this.reconnect_allowed
                    && this.reconnect_settings.auto_reconnect
                    && matches!(
                        this.lifecycle,
                        TerminalLifecycle::Exited { .. } | TerminalLifecycle::Failed(_)
                    )
                {
                    if let Some(factory) = this
                        .reconnect_factory
                        .as_ref()
                        .and_then(|resolve| resolve(cx))
                    {
                        this.factory = factory;
                    }
                    this.start_again(true, cx);
                }
            })
            .ok();
        }));
    }

    pub(super) fn set_reconnect_settings(
        &mut self,
        settings: TerminalConnectionSettings,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        if self.reconnect_settings != settings {
            self.reconnect_settings = settings;
            self.reconnect_task = None;
            self.schedule_reconnect(cx);
            cx.notify();
        }
    }

    pub(super) fn set_reconnect_factory(
        &mut self,
        resolve: impl Fn(&App) -> Option<SharedTerminalTransportFactory> + 'static,
    ) {
        self.reconnect_factory = Some(Arc::new(resolve));
    }

    pub(super) fn set_recording(&self, recording: Recording) {
        self.io.set_recording(recording);
    }

    pub(super) fn stop_recording(&self) {
        self.io.stop_recording();
    }

    pub(super) fn take_recording(&self) -> Option<Recording> {
        self.io.take_recording()
    }

    pub(super) fn recording_path(&self) -> Option<PathBuf> {
        self.io.recording_path()
    }

    pub fn is_recording(&self) -> bool {
        self.io.is_recording()
    }

    pub(super) fn send_hex(&self, text: &str) -> Result<(), SharedString> {
        if !self.lifecycle.accepts_input() {
            return Err(t!("terminal.command.not_connected"));
        }
        let bytes = super::session_io::decode_hex(text)?;
        self.runtime.write(bytes);
        Ok(())
    }

    fn append_reconnect_hint(&self) {
        if self.reconnect_on_enter {
            append_message(
                &self.runtime.term,
                &t!("terminal.notice.reconnect_or_close"),
            );
        }
    }

    pub fn restart(&mut self, cx: &mut gpui_kit::Context<Self>) {
        self.start_again(false, cx);
    }

    /// Start a new connection, in a new emulator. With `keep_output`, what
    /// the old one shows is drawn in it first: a remote terminal connected
    /// again in its tab (issue #162).
    fn start_again(&mut self, keep_output: bool, cx: &mut gpui_kit::Context<Self>) {
        self.resize_frame.get_mut().take();
        self.resize_frame_task = None;
        self.reconnect_task = None;
        self.reconnect_allowed = true;
        self.output_revision = self.output_revision.wrapping_add(1);
        self.generation = self.generation.saturating_add(1);
        self.runtime.shutdown();
        let (replay, kept_timestamps) = if keep_output {
            let mut old_term = self.runtime.term.lock();
            let replay = super::kept_output::output_for_reconnect(&mut old_term);
            let kept = replay
                .as_ref()
                .map(|_| self.runtime.timestamps.lock().unwrap().snapshot(&old_term));
            (replay, kept)
        } else {
            (None, None)
        };
        self.lifecycle = TerminalLifecycle::Starting;
        self.title = None;
        self.latency = None;
        self.directory = None;
        // Matches in the old emulator mean nothing in the new one.
        self.search.replace(None);
        self.runtime = TerminalRuntime::start(
            self.generation,
            self.size,
            self.factory.create(),
            self.event_sender.clone(),
            RuntimeOptions {
                highlights: self.highlights.clone(),
                encoding: self.encoding,
                theme: self.theme.clone(),
                interaction: TerminalInteraction::current(cx),
                io: self.io.clone(),
                replay,
                kept_timestamps,
            },
        );
        self.channels.attach(self.runtime.commands.clone());
        cx.notify();
    }

    pub fn restart_with_factory(
        &mut self,
        factory: SharedTerminalTransportFactory,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        self.factory = factory;
        self.restart(cx);
    }

    /// Connect again with `factory`, what the terminal shows kept; see
    /// [`Self::start_again`].
    pub fn reconnect_with_factory(
        &mut self,
        factory: SharedTerminalTransportFactory,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        self.factory = factory;
        self.start_again(true, cx);
    }

    pub fn reply_to_prompt(&self, request_id: u64, reply: ConnectionPromptReply) {
        self.runtime.reply_to_prompt(request_id, reply);
    }

    /// Break the line, while it is connected: see
    /// [`TerminalTransportCommand::SendBreak`].
    pub fn send_break(&self) {
        if matches!(self.lifecycle, TerminalLifecycle::Running) && !self.serial_isp_active() {
            self.runtime.send_break();
        }
    }

    pub fn shutdown(&mut self, cx: &mut gpui_kit::Context<Self>) {
        self.resize_frame.get_mut().take();
        self.resize_frame_task = None;
        self.reconnect_task = None;
        self.reconnect_allowed = false;
        self.io.stop_recording();
        self.generation = self.generation.saturating_add(1);
        self.lifecycle = TerminalLifecycle::Closing;
        self.runtime.shutdown();
        self.channels.detach();
        self.directory = None;
        cx.notify();
    }

    pub fn stop(&mut self, message: &str, cx: &mut gpui_kit::Context<Self>) {
        if !self.reconnect_allowed
            && matches!(
                self.lifecycle,
                TerminalLifecycle::Exited { .. } | TerminalLifecycle::Closing
            )
        {
            return;
        }
        self.resize_frame.get_mut().take();
        self.resize_frame_task = None;
        self.reconnect_task = None;
        self.reconnect_allowed = false;
        self.generation = self.generation.saturating_add(1);
        self.runtime.shutdown();
        self.channels.detach();
        self.directory = None;
        append_message(&self.runtime.term, message);
        self.append_reconnect_hint();
        self.lifecycle = TerminalLifecycle::Exited {
            code: 0,
            signal: None,
        };
        cx.notify();
    }

    pub(super) fn resume_command_prompt(&self, output: Vec<u8>) {
        let _ = self
            .runtime
            .commands
            .send(TerminalTransportCommand::ResumeCommandPrompt(output));
    }

    pub(super) fn output_for_command_resume(&self) -> (Option<Vec<u8>>, bool) {
        let mut term = self.runtime.term.lock();
        super::kept_output::output_for_command_resume(&mut term)
    }

    pub fn write(&self, bytes: impl Into<Vec<u8>>) {
        if self.lifecycle.accepts_input() && !self.serial_isp_active() {
            self.runtime.write(bytes.into());
        }
    }

    /// Send bytes originating from the user. Unlike protocol writes such as
    /// terminal query responses and focus reports, interactive input returns
    /// to the live screen and retires the previous selection first.
    pub fn send_user_input(&self, bytes: impl Into<Vec<u8>>) -> bool {
        if !self.lifecycle.accepts_input() || self.sends_hex() || self.serial_isp_active() {
            return false;
        }
        let bytes = match encode_input(self.runtime.encoding, bytes.into()) {
            Ok(bytes) => bytes,
            Err(error) => {
                let _ = self.event_sender.send(TerminalUiEvent {
                    generation: self.generation,
                    kind: TerminalUiEventKind::InputRejected(error),
                });
                return false;
            }
        };
        self.send_encoded_input(bytes);
        true
    }

    fn send_encoded_input(&self, bytes: Vec<u8>) {
        self.input_revision
            .set(self.input_revision.get().wrapping_add(1));
        self.resize_frame.borrow_mut().take();
        let mut term = self.runtime.term.lock();
        prepare_term_for_user_input(&mut term);
        drop(term);
        self.runtime.write(bytes);
    }

    pub fn prepare_for_user_input(&self) {
        if !self.lifecycle.accepts_input() {
            return;
        }

        self.resize_frame.borrow_mut().take();
        let mut term = self.runtime.term.lock();
        prepare_term_for_user_input(&mut term);
    }

    pub fn paste(&self, text: &str) -> bool {
        self.send_user_input(encode_paste(text, self.mode()))
    }

    /// Put `command` on the shell's input line, as a paste, and with `run`
    /// press Enter: what a click in 历史命令 and 命令片段 does. With
    /// `replace`, in place of what is typed there. Says why not while the
    /// shell is not running or a full-screen program has the keys.
    pub fn enter_command(
        &self,
        command: &str,
        run: bool,
        replace: bool,
    ) -> Result<(), SharedString> {
        if !self.lifecycle.accepts_input() || self.serial_isp_active() {
            return Err(t!("terminal.command.not_connected"));
        }
        if self.sends_hex() {
            return Err(t!("serial.hex.use_input"));
        }
        let bytes = encode_input(
            self.runtime.encoding,
            encode_command(command, run, replace, self.mode())?,
        )?;
        self.send_encoded_input(bytes);
        Ok(())
    }

    pub fn resize(&mut self, size: TerminalSize, cx: &mut gpui_kit::Context<Self>) {
        if size == self.size {
            return;
        }
        let grid_changed = self.size.columns() != size.columns() || self.size.rows() != size.rows();
        let metrics_changed = self.size.cell_width() != size.cell_width()
            || self.size.cell_height() != size.cell_height();
        self.output_revision = self.output_revision.wrapping_add(1);
        self.size = size;
        *self
            .runtime
            .size
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = size;
        {
            let mut term = self.runtime.term.lock();
            if grid_changed {
                let frames = self.runtime.synchronized_frames.load(Ordering::Acquire);
                let protect = frames != 0
                    && !metrics_changed
                    && self.serial_name.is_none()
                    && self.lifecycle.accepts_input()
                    && term.grid().display_offset() == 0;
                let mut pending = self.resize_frame.borrow_mut();
                if protect {
                    let hide_ai_citations = TerminalInteraction::current(cx).hide_ai_citations;
                    if let Some(frame) = pending.as_mut() {
                        frame.synchronized_frames = frames;
                    } else {
                        self.next_resize_frame = self.next_resize_frame.wrapping_add(1);
                        *pending = Some(ResizeFrame {
                            id: self.next_resize_frame,
                            snapshot: self.snapshot_from_term(&term, hide_ai_citations),
                            synchronized_frames: frames,
                            hide_ai_citations,
                        });
                        let id = self.next_resize_frame;
                        self.resize_frame_task = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(RESIZE_REDRAW_TIMEOUT).await;
                            let _ = this.update(cx, |this, cx| {
                                let mut frame = this.resize_frame.borrow_mut();
                                if frame.as_ref().is_some_and(|frame| frame.id == id) {
                                    *frame = None;
                                    cx.notify();
                                }
                            });
                        }));
                    }
                } else {
                    *pending = None;
                    self.resize_frame_task = None;
                }
            }
            if metrics_changed {
                self.resize_frame.borrow_mut().take();
                self.resize_frame_task = None;
            }
            self.runtime
                .timestamps
                .lock()
                .unwrap()
                .resize(&mut *term, size);
        }
        self.runtime.resize(size);
        cx.notify();
    }

    pub fn scroll(&mut self, lines: i32, cx: &mut gpui_kit::Context<Self>) {
        self.resize_frame.get_mut().take();
        self.runtime
            .term
            .lock()
            .scroll_display(Scroll::Delta(lines));
        cx.notify();
    }

    /// A page of the scrollback up or down.
    pub fn scroll_page(&mut self, up: bool, cx: &mut gpui_kit::Context<Self>) {
        let page = if up { Scroll::PageUp } else { Scroll::PageDown };
        self.runtime.term.lock().scroll_display(page);
        cx.notify();
    }

    /// Scrolls the view without a context, for the scrollbar's drag.
    pub fn scrollback(&self) -> Scrollback {
        Scrollback(self.runtime.term.clone())
    }

    pub fn start_selection(
        &mut self,
        point: Point,
        side: Side,
        selection_type: SelectionType,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        self.resize_frame.get_mut().take();
        self.runtime.term.lock().selection = Some(Selection::new(selection_type, point, side));
        cx.notify();
    }

    pub fn update_selection(&mut self, point: Point, side: Side, cx: &mut gpui_kit::Context<Self>) {
        if let Some(selection) = self.runtime.term.lock().selection.as_mut() {
            selection.update(point, side);
        }
        cx.notify();
    }

    /// Scroll the view `lines` (into the history when positive), then
    /// move the selection's end to `column` of the view's row `row`: a drag
    /// held past the top or the bottom, or the wheel turned while dragging,
    /// takes in what comes into view.
    pub fn scroll_selection(
        &mut self,
        lines: i32,
        row: usize,
        column: Column,
        side: Side,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        let mut term = self.runtime.term.lock();
        if lines != 0 {
            term.scroll_display(Scroll::Delta(lines));
        }
        let row = row.min(term.screen_lines().saturating_sub(1)) as i32;
        let point = Point::new(Line(row - term.grid().display_offset() as i32), column);
        if let Some(selection) = term.selection.as_mut() {
            selection.update(point, side);
        }
        drop(term);
        cx.notify();
    }

    pub fn clear_selection(&mut self, cx: &mut gpui_kit::Context<Self>) {
        self.runtime.term.lock().selection = None;
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut gpui_kit::Context<Self>) {
        self.resize_frame.get_mut().take();
        select_all(&mut self.runtime.term.lock());
        cx.notify();
    }

    /// Open the find, or search the open one for `query`, focusing the newest
    /// match at or above the bottom of the viewport.
    pub fn set_search_query(&mut self, query: &str, cx: &mut gpui_kit::Context<Self>) {
        self.search_with_options(query, SearchOptions::default(), cx);
    }

    pub(super) fn search_with_options(
        &mut self,
        query: &str,
        options: SearchOptions,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        self.resize_frame.get_mut().take();
        let mut term = self.runtime.term.lock();
        let mut search = self.search.borrow_mut();
        let search = search.get_or_insert_with(TerminalSearch::new);
        search.set_options(options);
        search.set_query(query, &mut term);
        drop(term);
        cx.notify();
    }

    pub(super) fn search_error(&self) -> Option<String> {
        self.search
            .borrow()
            .as_ref()
            .and_then(|search| search.error().map(str::to_owned))
    }

    pub(super) fn log_source(&self) -> LogSource {
        LogSource::new(self.runtime.term.clone(), self.runtime.timestamps.clone())
    }

    pub(super) fn output_revision(&self) -> u64 {
        self.output_revision
    }

    pub(super) fn received_output_revision(&self) -> (u64, u64) {
        let received = (
            self.generation,
            self.runtime.received_output.load(Ordering::Acquire),
        );
        let mut activity = self.output_activity.borrow_mut();
        if activity.received != received {
            activity.observe(
                received,
                self.runtime.rewritten_output.load(Ordering::Acquire),
                self.runtime.synchronized_output.load(Ordering::Acquire),
                &self.runtime.term.lock(),
            );
        }
        (self.generation, activity.revision)
    }

    /// Focus the next match up (older output) or down (newer output).
    pub fn step_search(&mut self, direction: SearchDirection, cx: &mut gpui_kit::Context<Self>) {
        let mut term = self.runtime.term.lock();
        if let Some(search) = self.search.borrow_mut().as_mut() {
            search.step(direction, &mut term);
        }
        drop(term);
        cx.notify();
    }

    pub fn clear_search(&mut self, cx: &mut gpui_kit::Context<Self>) {
        if self.search.replace(None).is_some() {
            cx.notify();
        }
    }

    /// Where the focused match is, while the find has a query.
    pub fn search_position(&self) -> Option<SearchPosition> {
        self.search
            .borrow()
            .as_ref()
            .and_then(|search| search.position())
    }

    /// Whether `clear_keeping_prompt` has anything to do: a full-screen program
    /// owns its screen and has no scrollback to clear.
    pub fn accepts_clear(&self) -> bool {
        !self.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Clear the screen and the scrollback, keeping only the line the cursor
    /// is on (with everything wrapped into it), at the top. This happens in
    /// the emulator alone; the shell is not told, and carries on writing from
    /// the cursor, which stays beside its prompt.
    pub fn clear_keeping_prompt(&mut self, cx: &mut gpui_kit::Context<Self>) {
        self.resize_frame.get_mut().take();
        let mut term = self.runtime.term.lock();
        if !clear_keeping_cursor_line(&mut term) {
            return;
        }
        self.runtime.timestamps.lock().unwrap().clear();
        self.output_revision = self.output_revision.wrapping_add(1);
        if let Some(search) = self.search.borrow_mut().as_mut() {
            search.refresh(&mut term);
        }
        drop(term);
        cx.notify();
    }

    pub fn selection_text(&self) -> Option<String> {
        self.runtime.term.lock().selection_to_string()
    }

    /// The last lines of output, to draw again when the terminal next
    /// opens; `None` while a full-screen program has the screen.
    pub fn kept_output(&self) -> Option<Vec<u8>> {
        super::kept_output::kept_output(&self.runtime.term.lock(), super::KEPT_LINES)
    }

    /// The last `lines` rows of output with anything in them, as plain
    /// text; on a full-screen program's screen, its picture.
    pub fn recent_text(&self, lines: usize) -> super::TerminalText {
        super::plain_text::recent_text(&self.runtime.term.lock(), lines)
    }

    pub fn has_selection(&self) -> bool {
        self.selection_text().is_some_and(|text| !text.is_empty())
    }

    pub fn mode(&self) -> TermMode {
        *self.runtime.term.lock().mode()
    }

    pub fn set_focused(&self, focused: bool) {
        self.focused.set(focused);
        if focused {
            let _ = self.poll_wakeup.try_send(());
        }
        let mut term = self.runtime.term.lock();
        if term.is_focused == focused {
            return;
        }
        term.is_focused = focused;
        if term.mode().contains(TermMode::FOCUS_IN_OUT) {
            drop(term);
            self.runtime
                .write(if focused { b"\x1b[I" } else { b"\x1b[O" }.to_vec());
        }
    }

    pub fn lifecycle(&self) -> &TerminalLifecycle {
        &self.lifecycle
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn latency(&self) -> Option<Latency> {
        self.latency
    }

    /// Counts the transports started: every reconnect is a new connection,
    /// possibly to another machine.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Where channels beside the shell open, now and after every reconnect.
    pub fn channels(&self) -> TerminalChannels {
        self.channels.clone()
    }

    /// The folder the shell last reported on this connection, if it has.
    pub fn directory(&self) -> Option<&ReportedDirectory> {
        self.directory.as_ref()
    }

    /// Run `command` beside the shell, on the terminal's own connection; see
    /// [`ExecRequest`]. `None` while the shell is not running, and so there
    /// is no connection to run it on.
    pub fn exec(&self, command: String) -> Option<mpsc::Receiver<ExecResult>> {
        if !matches!(self.lifecycle, TerminalLifecycle::Running) {
            return None;
        }
        if self.shared_shell
            && (self.mode().contains(TermMode::ALT_SCREEN)
                || self.runtime.transferring()
                || self.io.displays_hex()
                || self.sends_hex())
        {
            let (reply, answer) = mpsc::channel();
            let _ = reply.send(Err(t!("serial.shell.busy").to_string()));
            return Some(answer);
        }
        self.runtime.exec(command)
    }

    pub fn monitor(&self, command: String) -> Option<mpsc::Receiver<ExecResult>> {
        if !matches!(self.lifecycle, TerminalLifecycle::Running) {
            return None;
        }
        let (reply, answer) = mpsc::channel();
        if self.mode().contains(TermMode::ALT_SCREEN)
            || self.runtime.transferring()
            || self.io.displays_hex()
            || self.sends_hex()
        {
            let _ = reply.send(Err(super::transport::MONITOR_PAUSED.into()));
        } else {
            self.runtime
                .commands
                .send(TerminalTransportCommand::Monitor(ExecRequest {
                    command,
                    reply,
                }))
                .ok()?;
        }
        Some(answer)
    }

    pub(super) fn input_revision(&self) -> u64 {
        self.input_revision.get()
    }

    pub(crate) fn serial_query_allowed(&self) -> bool {
        !self.mode().contains(TermMode::ALT_SCREEN)
            && !self.runtime.transferring()
            && !self.io.displays_hex()
            && !self.sends_hex()
    }

    pub fn serial_transfer(&self, command: String) -> Option<mpsc::Receiver<ExecResult>> {
        if !matches!(self.lifecycle, TerminalLifecycle::Running) || self.serial_name.is_none() {
            return None;
        }
        if self.io.displays_hex()
            || self.sends_hex()
            || self.runtime.transferring()
            || self.mode().contains(TermMode::ALT_SCREEN)
        {
            return None;
        }
        let (reply, answer) = mpsc::channel();
        self.runtime
            .commands
            .send(TerminalTransportCommand::SerialTransfer(ExecRequest {
                command,
                reply,
            }))
            .ok()?;
        Some(answer)
    }

    /// Take up an `exec --terminal` run (see [`super::TerminalRun`]): ^C to
    /// whatever has the terminal, the rest as the output comes. Refused
    /// while a full-screen program has the screen, which ^C does not end
    /// and the command line would be keys to, and while another run has
    /// the terminal, which the ^C would end.
    pub fn run_command(&self, run: RunHandle) -> Result<(), RunFailure> {
        if !self.lifecycle.accepts_input() {
            return Err(RunFailure::NotConnected);
        }
        if self.mode().contains(TermMode::ALT_SCREEN) {
            return Err(RunFailure::Busy(BusyReason::FullScreen));
        }
        if self.runtime.transferring() {
            return Err(RunFailure::Busy(BusyReason::Transfer));
        }
        {
            let mut slot = lock_run(&self.runtime.run);
            if slot.as_ref().is_some_and(RunHandle::is_active) {
                return Err(RunFailure::Busy(BusyReason::AnotherRun));
            }
            if !run.accept_with_encoding(self.runtime.commands.clone(), self.runtime.encoding)? {
                return Ok(());
            }
            *slot = Some(run);
        }
        self.send_user_input(b"\x03".to_vec());
        Ok(())
    }

    /// What the user chose for the transfer [`TerminalEvent::ZmodemAsk`]
    /// asked about.
    pub fn zmodem_reply(&self, reply: ZmodemReply) {
        let _ = self.runtime.zmodem.try_send(ZmodemControl::Reply(reply));
    }

    /// Upload `files`, dropped on the terminal: `rz` typed and run for
    /// them, which takes them without asking. Says why not while the
    /// shell is not running, a full-screen program has the keys or a
    /// transfer the terminal.
    pub fn upload_dropped(&self, files: Vec<PathBuf>) -> Result<(), SharedString> {
        if self.runtime.transferring() || self.serial_isp_active() {
            return Err(t!("terminal.zmodem.busy"));
        }
        // Sent first: `rz` answers once the other end has run it.
        let _ = self.runtime.zmodem.try_send(ZmodemControl::Dropped(files));
        self.enter_command("rz", true, false).inspect_err(|_| {
            let _ = self
                .runtime
                .zmodem
                .try_send(ZmodemControl::Dropped(Vec::new()));
        })
    }

    /// Whether a ZMODEM transfer has the terminal.
    pub fn transferring(&self) -> bool {
        self.runtime.transferring()
    }

    pub(super) fn serial_progress(&self) -> Option<String> {
        self.transferring().then(|| {
            self.runtime
                .serial_progress
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_default()
        })
    }

    pub(super) fn cancel_serial_transfer(&self) {
        if self.transferring() {
            let _ = self.runtime.zmodem.try_send(ZmodemControl::Cancel);
        }
    }

    pub fn status(&self) -> TerminalStatus {
        TerminalStatus::new(
            self.lifecycle.clone(),
            self.size.columns(),
            self.size.rows(),
        )
        .with_encoding(self.runtime.encoding)
    }

    pub(super) fn set_connection_encoding(&mut self, encoding: TerminalEncoding) {
        self.encoding = encoding;
    }

    /// Whether the cursor blinks: the program may say. Cheaper than a
    /// snapshot, which the blink timer would otherwise take twice a second.
    pub fn cursor_blinking(&self) -> bool {
        self.runtime.term.lock().cursor_style().blinking
    }

    pub fn snapshot(&self) -> TerminalSnapshot {
        self.snapshot_from_term(&self.runtime.term.lock(), false)
    }

    pub(super) fn display_snapshot(&self, hide_ai_citations: bool) -> TerminalSnapshot {
        let term = self.runtime.term.lock();
        let mut pending = self.resize_frame.borrow_mut();
        if let Some(frame) = pending.as_ref() {
            let completed = self.runtime.synchronized_frames.load(Ordering::Acquire)
                != frame.synchronized_frames
                && !self.runtime.synchronized_output.load(Ordering::Acquire);
            if !completed
                && self.lifecycle.accepts_input()
                && frame.hide_ai_citations == hide_ai_citations
                && term.grid().display_offset() == 0
            {
                return frame.snapshot.clone();
            }
            *pending = None;
        }
        self.snapshot_from_term(&term, hide_ai_citations)
    }

    fn snapshot_from_term(
        &self,
        term: &AlacrittyTerm,
        hide_ai_citations: bool,
    ) -> TerminalSnapshot {
        let content = term.renderable_content();
        let selection = content.selection;
        let display_offset = content.display_offset as i32;
        let cursor_row = content.cursor.point.line.0 + display_offset;
        let cursor_point = content.cursor.point;
        let cursor_shape = content.cursor.shape;
        let columns = term.grid().columns();
        let (matches, focused) = self
            .search
            .borrow_mut()
            .as_mut()
            .map(|search| search.visible(term))
            .unwrap_or_default();
        let mut marker = MatchMarker::new(&matches, focused.as_ref());
        let citations = if hide_ai_citations {
            self.display_searches.citations(term)
        } else {
            Vec::new()
        };
        let mut citation_marker = MatchMarker::new(&citations, None);
        let mut links = LinkMarker::new(self.display_searches.links(term));
        let highlights = current(&self.highlights).screen(term);
        let mut cells: Vec<_> = content
            .display_iter
            .map(|indexed| {
                let character = cell_text(indexed.cell);
                let citation_hidden = citation_marker.mark(indexed.point) != SearchMark::None;
                let link = links.mark(indexed.point, indexed.cell.hyperlink());
                TerminalCell {
                    character,
                    foreground: indexed.cell.fg,
                    background: indexed.cell.bg,
                    flags: if !citation_hidden {
                        indexed.cell.flags
                    } else {
                        (indexed.cell.flags | Flags::HIDDEN)
                            & !(Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
                    },
                    selected: selection.is_some_and(|range| {
                        range.contains_cell(&indexed, cursor_point, cursor_shape)
                    }),
                    search: marker.mark(indexed.point),
                    link: if citation_hidden { None } else { link },
                    highlight: highlights.color(
                        (indexed.point.line.0 + display_offset) as usize,
                        indexed.point.column.0,
                    ),
                }
            })
            .collect();
        normalize_wide_character_selection(&mut cells, columns);
        TerminalSnapshot {
            timestamps: self.runtime.timestamps.lock().unwrap().visible(term),
            columns,
            rows: term.grid().screen_lines(),
            cells,
            cursor_row: (0..term.grid().screen_lines() as i32)
                .contains(&cursor_row)
                .then_some(cursor_row as usize),
            cursor_column: content.cursor.point.column.0,
            cursor_shape: content.cursor.shape,
            cursor_blinking: term.cursor_style().blinking,
            display_offset: content.display_offset,
            history_size: term.grid().history_size(),
            colors: std::array::from_fn(|index| content.colors[index]),
            links: links.into_links(),
        }
    }
}

/// A terminal's view of its history, for the scrollbar, whose drag hands
/// over a position and no context: whoever draws the terminal is told to
/// redraw it. Taken for each frame, as a restart replaces the terminal.
#[derive(Clone)]
pub struct Scrollback(Arc<FairMutex<AlacrittyTerm>>);

impl Scrollback {
    /// Show the history from `lines` below its oldest line.
    pub fn scroll_to(&self, lines: usize) {
        scroll_to(&mut self.0.lock(), lines);
    }
}

/// Lines are counted from the top, which stays put while output arrives
/// below: the view stays where the pointer let it go.
fn scroll_to(term: &mut AlacrittyTerm, lines: usize) {
    let grid = term.grid();
    let offset = grid.history_size().saturating_sub(lines);
    let delta = offset as i32 - grid.display_offset() as i32;
    term.scroll_display(Scroll::Delta(delta));
}

/// The text of the line the cursor is on, or of the nearest line above it
/// on screen that has any: where a program that rings for an answer has
/// its question.
fn cursor_line_text(term: &AlacrittyTerm) -> String {
    let mut line = term.grid().cursor.point.line;
    loop {
        let text: String = term.grid()[line]
            .into_iter()
            .filter(|cell| !cell.flags.contains(Flags::WIDE_CHAR_SPACER))
            .map(|cell| cell.c)
            .collect();
        let text = text.trim();
        if !text.is_empty() || line.0 <= 0 {
            return text.to_string();
        }
        line = Line(line.0 - 1);
    }
}

/// Keep the leading cell and spacer of a full-width glyph visually atomic,
/// for the selection and for find highlights alike.
/// Alacritty stores CJK glyphs in one `WIDE_CHAR` cell followed by a
/// `WIDE_CHAR_SPACER`; painting only one half produces a one-column highlight
/// that cannot line up with the two-column glyph.
fn normalize_wide_character_selection(cells: &mut [TerminalCell], columns: usize) {
    if columns == 0 {
        return;
    }

    for row in cells.chunks_mut(columns) {
        for column in 0..row.len().saturating_sub(1) {
            if row[column].flags.contains(Flags::WIDE_CHAR)
                && row[column + 1].flags.contains(Flags::WIDE_CHAR_SPACER)
            {
                let selected = row[column].selected || row[column + 1].selected;
                row[column].selected = selected;
                row[column + 1].selected = selected;
                let search = row[column].search.max(row[column + 1].search);
                row[column].search = search;
                row[column + 1].search = search;
            }
        }
    }
}

impl gpui_kit::EventEmitter<TerminalEvent> for TerminalEngine {}

impl Drop for TerminalEngine {
    fn drop(&mut self) {
        self.io.stop_recording();
        self.runtime.shutdown();
    }
}

#[derive(Clone, Debug)]
pub enum TerminalEvent {
    ConnectSsh(super::SshCommand),
    InputRejected(SharedString),
    RecordingFailed(String),
    /// Emitted only by TerminalView for direct user input, never by the engine.
    Input(super::TerminalInputEvent),
    /// The shell is there: connected, for a remote terminal, again after
    /// each reconnection.
    Started,
    PromptRequested(ConnectionPrompt),
    HostOsDetected(HostOs),
    /// The connection failed on a server of old algorithms only, which
    /// the login did not offer (issue #4); the failure follows.
    NeedsLegacyAlgorithms,
    /// Something to show the user while they look elsewhere.
    Notice(TerminalNotice),
    /// The shell reported another folder than the last one.
    DirectoryChanged(ReportedDirectory),
    /// A local shell is in another folder than the last one, as this
    /// computer tells.
    WorkingDirectory(PathBuf),
    /// `rz` or `sz` started on the other end: the user chooses the files
    /// to upload or the folder to download into, and the answer goes to
    /// [`TerminalEngine::zmodem_reply`].
    ZmodemAsk(ZmodemDirection),
    /// Files were dropped on a terminal that takes them (a remote one),
    /// for [`TerminalEngine::upload_dropped`]. The view sends it.
    FilesDropped(Vec<PathBuf>),
}

struct TerminalRuntime {
    serial_isp_active: Arc<AtomicBool>,
    serial_tool: Arc<Mutex<Option<super::serial_tools::SerialToolState>>>,
    command_group: Arc<Mutex<super::command_group::CommandGroupState>>,
    timestamps: Arc<Mutex<super::timestamps::Timestamps>>,
    encoding: TerminalEncoding,
    events: async_channel::Receiver<TerminalTransportEvent>,
    term: Arc<FairMutex<AlacrittyTerm>>,
    commands: mpsc::Sender<TerminalTransportCommand>,
    size: Arc<Mutex<TerminalSize>>,
    wakeup_pending: Arc<AtomicBool>,
    received_output: Arc<AtomicU64>,
    rewritten_output: Arc<AtomicU64>,
    synchronized_output: Arc<AtomicBool>,
    synchronized_frames: Arc<AtomicU64>,
    /// The `exec --terminal` run this connection carries, which the parser
    /// thread reads the output for. Given up with the connection.
    run: Arc<Mutex<Option<RunHandle>>>,
    /// What the user says to the parser thread's ZMODEM.
    zmodem: async_channel::Sender<ZmodemControl>,
    serial_progress: Arc<Mutex<Option<String>>>,
    /// A ZMODEM transfer has the terminal (see [`Zmodem::active`]): the
    /// parser thread sets it, the keys go nowhere but Ctrl+C meanwhile.
    transferring: Arc<AtomicBool>,
}

struct RuntimeOptions {
    encoding: TerminalEncoding,
    highlights: SharedHighlights,
    theme: SharedTheme,
    interaction: TerminalInteraction,
    io: Arc<SessionIo>,
    /// Drawn in the new emulator before anything the transport sends,
    /// and before it is first shown.
    replay: Option<Vec<u8>>,
    /// Row timestamps captured from the old emulator alongside `replay`.
    kept_timestamps: Option<super::timestamps::KeptTimestamps>,
}

impl TerminalRuntime {
    fn start(
        generation: u64,
        size: TerminalSize,
        mut transport: Box<dyn super::TerminalTransport>,
        ui_events: mpsc::Sender<TerminalUiEvent>,
        options: RuntimeOptions,
    ) -> Self {
        let RuntimeOptions {
            encoding,
            highlights,
            theme,
            interaction,
            io,
            replay,
            kept_timestamps,
        } = options;
        transport.set_encoding(encoding);
        let (commands, command_receiver) = mpsc::channel();
        let (transport_events, transport_receiver) = async_channel::bounded(OUTPUT_QUEUE_CAPACITY);
        let events = transport_receiver.clone();
        let shared_size = Arc::new(Mutex::new(size));
        let wakeup_pending = Arc::new(AtomicBool::new(false));
        let received_output = Arc::new(AtomicU64::new(0));
        let rewritten_output = Arc::new(AtomicU64::new(0));
        let synchronized_output = Arc::new(AtomicBool::new(false));
        let synchronized_frames = Arc::new(AtomicU64::new(0));
        let serial_isp_active = io.serial_isp_active.clone();
        let proxy = TerminalEventProxy {
            serial_isp_active: serial_isp_active.clone(),
            generation,
            commands: commands.clone(),
            ui_events: ui_events.clone(),
            size: shared_size.clone(),
            wakeup_pending: wakeup_pending.clone(),
            received_output: received_output.clone(),
            rewritten_output: rewritten_output.clone(),
            synchronized_output: synchronized_output.clone(),
            synchronized_frames: synchronized_frames.clone(),
            replies: Arc::default(),
            theme,
        };
        let parser_proxy = proxy.clone();
        let config = terminal_config(interaction);
        let term = Arc::new(FairMutex::new(AlacrittyTerm::new(config, &size, proxy)));

        let run: Arc<Mutex<Option<RunHandle>>> = Arc::default();
        let (zmodem, zmodem_controls) = async_channel::unbounded();
        let transferring = Arc::new(AtomicBool::new(false));
        let serial_progress = Arc::default();
        let mut parser = Parser {
            io: io.clone(),
            timestamps: Arc::new(Mutex::new(super::timestamps::Timestamps::default())),
            decoder: TerminalDecoder::new(encoding),
            hex_mode: false,
            term: term.clone(),
            processor: Processor::new(),
            notices: NoticeScanner::default(),
            rewrites: RewriteScanner::default(),
            watcher: LineWatcher::new(current(&highlights)),
            highlights,
            proxy: parser_proxy,
            run: run.clone(),
            zmodem: Zmodem::default().with_encoding(encoding),
            serial_progress: Arc::clone(&serial_progress),
            transferring: transferring.clone(),
        };
        let timestamps = parser.timestamps.clone();
        let serial_tool: Arc<Mutex<Option<super::serial_tools::SerialToolState>>> = Arc::default();
        let parser_serial_tool = serial_tool.clone();
        let command_group = Arc::new(Mutex::new(
            super::command_group::CommandGroupState::default(),
        ));
        let parser_command_group = command_group.clone();
        timestamps.lock().unwrap().enabled = io.timestamps_enabled.load(Ordering::Acquire);
        // Here, not on the parser thread: no frame shows the new emulator
        // empty.
        if let Some(replay) = replay {
            let mut guard = term.lock();
            parser.processor.advance(&mut *guard, &replay);
            if let Some(kept) = kept_timestamps {
                timestamps.lock().unwrap().restore(&guard, kept);
            }
        }
        thread::Builder::new()
            .name("shellrs-terminal-parser".into())
            .spawn(move || {
                loop {
                    // Output inside a synchronized update is held back until
                    // the program ends it. Alacritty's own event loop draws
                    // it anyway once the update's time is up, so a program
                    // that never ends it (killed mid-frame, or its connection
                    // lost) does not freeze the screen; this loop has to too.
                    // A transfer waits for the other end only so long, too.
                    let deadline = earliest(
                        parser.processor.sync_timeout().sync_timeout(),
                        parser.zmodem.deadline(),
                    );
                    let event = match receive(&transport_receiver, &zmodem_controls, deadline) {
                        Received::Event(event) => event,
                        Received::Control(control) => {
                            let fed = parser.zmodem.control(control, Instant::now());
                            parser.transfer(fed);
                            continue;
                        }
                        Received::Closed => break,
                        Received::Overdue => {
                            {
                                let mut term = parser.term.lock();
                                let scroll = OutputScroll::capture(&parser.io, &term);
                                if end_overdue_sync_timestamps(
                                    &mut parser.processor,
                                    &mut term,
                                    &parser.timestamps,
                                ) {
                                    scroll.restore(&mut term);
                                    parser.proxy.answer(&term);
                                    parser
                                        .proxy
                                        .synchronized_output
                                        .store(false, Ordering::Release);
                                    parser.proxy.received_output.fetch_add(1, Ordering::Release);
                                }
                            }
                            let fed = parser.zmodem.tick(Instant::now());
                            parser.transfer(fed);
                            parser.proxy.wakeup();
                            continue;
                        }
                    };
                    match event {
                        TerminalTransportEvent::ConnectSsh(command) => {
                            parser.proxy.send(TerminalUiEventKind::ConnectSsh(command));
                        }
                        TerminalTransportEvent::Started => {
                            parser.proxy.send(TerminalUiEventKind::Started);
                        }
                        TerminalTransportEvent::SerialDiagnostics(snapshot) => {
                            parser_serial_tool
                                .lock()
                                .unwrap()
                                .get_or_insert_with(Default::default)
                                .diagnostics = Some(snapshot);
                            parser.proxy.wakeup();
                        }
                        TerminalTransportEvent::CommandGroupWritten { id, success } => {
                            parser_command_group.lock().unwrap().written(
                                id,
                                success,
                                Instant::now(),
                            );
                        }
                        TerminalTransportEvent::Output(bytes) => {
                            io.record(&bytes);
                            let hex_mode = io.displays_hex();
                            if parser.hex_mode != hex_mode {
                                parser.finish_output();
                                parser.hex_mode = hex_mode;
                            }
                            if io.displays_hex() {
                                parser_command_group
                                    .lock()
                                    .unwrap()
                                    .stop(super::CommandGroupStatus::Unavailable);
                                observe_serial_output(
                                    &io,
                                    &parser_serial_tool,
                                    &parser.proxy.commands,
                                    &bytes,
                                    parser.transferring.load(Ordering::Acquire),
                                );
                                parser.present_hex(&bytes);
                                if !bytes.is_empty() {
                                    parser.proxy.received_output.fetch_add(1, Ordering::Release);
                                }
                                parser.proxy.wakeup();
                                continue;
                            }
                            // Files dropped on the terminal come as a control
                            // sent before the `rz` typed for them, but its
                            // answer may be here with the control still
                            // waiting: `receive` takes the output first
                            // whenever both have come, as a busy thread finds
                            // them. The controls are read first, so the files
                            // are there when the header is.
                            while let Ok(control) = zmodem_controls.try_recv() {
                                let fed = parser.zmodem.control(control, Instant::now());
                                parser.transfer(fed);
                            }
                            // `exec --terminal` reads the output for its
                            // markers: no transfer starts under it.
                            let detect = !io.serial_isp_active.load(Ordering::Acquire)
                                && !lock_run(&parser.run)
                                    .as_ref()
                                    .is_some_and(RunHandle::is_active);
                            let transferring = parser.transferring.load(Ordering::Acquire);
                            let fed = parser.zmodem.feed(&bytes, Instant::now(), detect);
                            parser.transfer(fed);
                            {
                                let suspended = transferring
                                    || parser.transferring.load(Ordering::Acquire)
                                    || !detect
                                    || parser.term.lock().mode().contains(TermMode::ALT_SCREEN);
                                let mut group = parser_command_group.lock().unwrap();
                                if suspended {
                                    group.stop(super::CommandGroupStatus::Unavailable);
                                } else {
                                    group.receive(&bytes, Instant::now());
                                }
                            }
                            observe_serial_output(
                                &io,
                                &parser_serial_tool,
                                &parser.proxy.commands,
                                &bytes,
                                transferring
                                    || parser.transferring.load(Ordering::Acquire)
                                    || !detect,
                            );
                            parser.proxy.wakeup();
                        }
                        TerminalTransportEvent::HostOsDetected(os) => {
                            parser.proxy.send(TerminalUiEventKind::HostOs(os));
                        }
                        TerminalTransportEvent::Latency(latency) => {
                            parser.proxy.send(TerminalUiEventKind::Latency(latency));
                        }
                        TerminalTransportEvent::WorkingDirectory(folder) => {
                            parser
                                .proxy
                                .send(TerminalUiEventKind::WorkingDirectory(folder));
                        }
                        TerminalTransportEvent::Replay(bytes) => {
                            parser.processor.advance(&mut *parser.term.lock(), &bytes);
                            parser.proxy.wakeup();
                        }
                        TerminalTransportEvent::Prompt(prompt) => {
                            parser.proxy.send(TerminalUiEventKind::Prompt(prompt));
                        }
                        TerminalTransportEvent::NeedsLegacyAlgorithms => {
                            parser
                                .proxy
                                .send(TerminalUiEventKind::NeedsLegacyAlgorithms);
                        }
                        TerminalTransportEvent::Exited { code, signal } => {
                            parser_command_group
                                .lock()
                                .unwrap()
                                .stop(super::CommandGroupStatus::Unavailable);
                            if let Some(state) = parser_serial_tool.lock().unwrap().as_mut() {
                                state.stop();
                            }
                            let fed = parser.zmodem.disconnected();
                            parser.transfer(fed);
                            parser.finish_output();
                            let description = signal
                                .as_deref()
                                .map(|signal| {
                                    t!(
                                        "terminal.notice.exited_signal",
                                        signal = signal,
                                        code = code
                                    )
                                })
                                .unwrap_or_else(|| t!("terminal.notice.exited", code = code));
                            append_message_with_processor(
                                &parser.term,
                                &mut parser.processor,
                                &description,
                            );
                            parser
                                .proxy
                                .send(TerminalUiEventKind::Exited { code, signal });
                            parser
                                .proxy
                                .synchronized_output
                                .store(false, Ordering::Release);
                            parser.proxy.received_output.fetch_add(1, Ordering::Release);
                            parser.proxy.wakeup();
                            break;
                        }
                        TerminalTransportEvent::Failed(error) => {
                            parser_command_group
                                .lock()
                                .unwrap()
                                .stop(super::CommandGroupStatus::Unavailable);
                            if let Some(state) = parser_serial_tool.lock().unwrap().as_mut() {
                                state.stop();
                            }
                            tracing::warn!(%error, "Terminal connection failed");
                            let fed = parser.zmodem.disconnected();
                            parser.transfer(fed);
                            parser.finish_output();
                            append_message_with_processor(
                                &parser.term,
                                &mut parser.processor,
                                &t!("terminal.notice.error", error = error),
                            );
                            parser.proxy.send(TerminalUiEventKind::Failed(error));
                            parser
                                .proxy
                                .synchronized_output
                                .store(false, Ordering::Release);
                            parser.proxy.received_output.fetch_add(1, Ordering::Release);
                            parser.proxy.wakeup();
                        }
                        TerminalTransportEvent::Lost(reason) => {
                            parser_command_group
                                .lock()
                                .unwrap()
                                .stop(super::CommandGroupStatus::Unavailable);
                            if let Some(state) = parser_serial_tool.lock().unwrap().as_mut() {
                                state.stop();
                            }
                            tracing::warn!(%reason, "Terminal connection lost");
                            let fed = parser.zmodem.disconnected();
                            parser.transfer(fed);
                            parser.finish_output();
                            append_message_with_processor(
                                &parser.term,
                                &mut parser.processor,
                                &t!("terminal.notice.lost", reason = reason),
                            );
                            parser.proxy.send(TerminalUiEventKind::Failed(reason));
                            parser
                                .proxy
                                .synchronized_output
                                .store(false, Ordering::Release);
                            parser.proxy.received_output.fetch_add(1, Ordering::Release);
                            parser.proxy.wakeup();
                        }
                    }
                }
                parser_command_group
                    .lock()
                    .unwrap()
                    .stop(super::CommandGroupStatus::Unavailable);
                parser.finish_output();
                if let Some(run) = lock_run(&parser.run).take() {
                    run.disconnected();
                }
            })
            .expect("terminal parser thread");

        thread::Builder::new()
            .name("shellrs-terminal-transport".into())
            .spawn(move || {
                if let Err(error) = transport.run(size, command_receiver, transport_events.clone())
                {
                    let _ = transport_events
                        .send_blocking(TerminalTransportEvent::Failed(error.to_string()));
                }
            })
            .expect("terminal transport thread");

        Self {
            serial_isp_active,
            serial_tool,
            command_group,
            timestamps,
            term,
            encoding,
            events,
            commands,
            size: shared_size,
            wakeup_pending,
            received_output,
            rewritten_output,
            synchronized_output,
            synchronized_frames,
            run,
            zmodem,
            serial_progress,
            transferring,
        }
    }

    fn write(&self, bytes: Vec<u8>) {
        if self.serial_isp_active.load(Ordering::Acquire) {
            return;
        }
        self.stop_command_group(super::CommandGroupStatus::Stopped);
        if self.transferring() {
            // Keys would land in the transfer: only Ctrl+C means anything.
            if bytes.contains(&0x03) {
                let _ = self.zmodem.try_send(ZmodemControl::Cancel);
            }
            return;
        }
        let _ = self.commands.send(TerminalTransportCommand::Write(bytes));
    }

    fn transferring(&self) -> bool {
        self.transferring.load(Ordering::Acquire)
    }

    fn stop_command_group(&self, status: super::CommandGroupStatus) {
        self.command_group.lock().unwrap().stop(status);
    }

    fn resize(&self, size: TerminalSize) {
        let _ = self.commands.send(TerminalTransportCommand::Resize(size));
    }

    fn shutdown(&self) {
        self.stop_command_group(super::CommandGroupStatus::Unavailable);
        *self.serial_tool.lock().unwrap() = None;
        self.events.close();
        let _ = self.commands.send(TerminalTransportCommand::Shutdown);
    }

    fn exec(&self, command: String) -> Option<mpsc::Receiver<ExecResult>> {
        let (reply, receiver) = mpsc::channel();
        self.commands
            .send(TerminalTransportCommand::Exec(ExecRequest {
                command,
                reply,
            }))
            .ok()?;
        Some(receiver)
    }

    fn reply_to_prompt(&self, request_id: u64, reply: ConnectionPromptReply) {
        let _ = self
            .commands
            .send(TerminalTransportCommand::PromptReply { request_id, reply });
    }

    fn send_break(&self) {
        let _ = self.commands.send(TerminalTransportCommand::SendBreak);
    }
}

fn terminal_config(interaction: TerminalInteraction) -> Config {
    Config {
        scrolling_history: 10_000,
        default_cursor_style: CursorStyle {
            shape: interaction.cursor_style.shape(),
            blinking: interaction.cursor_blinking,
        },
        // Programs may copy to the clipboard (vim, tmux), never read it.
        osc52: Osc52::OnlyCopy,
        // Programs that ask may have keys told apart (`encode_key`):
        // Shift+Enter is how Claude Code takes a new line.
        kitty_keyboard: true,
        ..Config::default()
    }
}

impl Drop for TerminalRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone)]
pub struct TerminalEventProxy {
    serial_isp_active: Arc<AtomicBool>,
    generation: u64,
    commands: mpsc::Sender<TerminalTransportCommand>,
    ui_events: mpsc::Sender<TerminalUiEvent>,
    size: Arc<Mutex<TerminalSize>>,
    wakeup_pending: Arc<AtomicBool>,
    received_output: Arc<AtomicU64>,
    rewritten_output: Arc<AtomicU64>,
    synchronized_output: Arc<AtomicBool>,
    synchronized_frames: Arc<AtomicU64>,
    /// What the output just parsed asks of the terminal, in the order it
    /// asks, until `answer`.
    replies: Arc<Mutex<Vec<Reply>>>,
    theme: SharedTheme,
}

/// The theme a terminal's parser thread answers color queries from,
/// swapped by the engine when `TerminalColors` changes.
type SharedTheme = Arc<Mutex<TerminalTheme>>;

/// An answer to a query in the output.
enum Reply {
    Bytes(Vec<u8>),
    /// OSC 4, 10, 11 or 12. The answer needs the colors the program set,
    /// which only the one holding the terminal can read.
    Color(usize, Arc<dyn Fn(Rgb) -> String + Send + Sync>),
}

impl EventListener for TerminalEventProxy {
    fn send_event(&self, event: Event) {
        match event {
            Event::Title(title) => self.send(TerminalUiEventKind::Title(title)),
            Event::ResetTitle => self.send(TerminalUiEventKind::ResetTitle),
            Event::ColorRequest(index, formatter) => self.reply(Reply::Color(index, formatter)),
            Event::PtyWrite(text) => self.reply(Reply::Bytes(text.into_bytes())),
            Event::TextAreaSizeRequest(formatter) => {
                let size = *self.size.lock().unwrap_or_else(|error| error.into_inner());
                let response = formatter(WindowSize {
                    num_lines: size.rows().min(u16::MAX as usize) as u16,
                    num_cols: size.columns().min(u16::MAX as usize) as u16,
                    cell_width: size.cell_width(),
                    cell_height: size.cell_height(),
                });
                self.reply(Reply::Bytes(response.into_bytes()));
            }
            Event::Bell => {
                self.send(TerminalUiEventKind::Bell);
                self.wakeup();
            }
            Event::Wakeup
            | Event::MouseCursorDirty
            | Event::CursorBlinkingChange
            | Event::Exit
            | Event::ChildExit(_) => self.wakeup(),
            // Only the clipboard: a program setting the primary selection
            // on every selection must not overwrite it.
            Event::ClipboardStore(ClipboardType::Clipboard, text) => {
                self.send(TerminalUiEventKind::ClipboardStore(text));
            }
            Event::ClipboardStore(_, _) | Event::ClipboardLoad(_, _) => {}
        }
    }
}

impl TerminalEventProxy {
    fn reply(&self, reply: Reply) {
        self.replies
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(reply);
    }

    /// Send the answers to what the output parsed into `term` asked, at
    /// once and in the order asked. Programs read them in that order:
    /// termenv (ollama, Charm's tools) asks for the background by OSC 11
    /// and then for the cursor, which every terminal answers, and takes a
    /// cursor report coming first to mean no OSC 11 answer is coming. The
    /// shell would then read that answer as typed text.
    fn answer(&self, term: &AlacrittyTerm) {
        let replies = std::mem::take(
            &mut *self
                .replies
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        if replies.is_empty() {
            return;
        }
        if self.serial_isp_active.load(Ordering::Acquire) {
            return;
        }
        let theme = self.theme.lock().unwrap_or_else(|error| error.into_inner());
        let mut bytes = Vec::new();
        for reply in replies {
            match reply {
                Reply::Bytes(reply) => bytes.extend(reply),
                Reply::Color(index, formatter) => {
                    // A color the program set itself, or else the theme's.
                    let color = term.colors()[index].unwrap_or_else(|| theme.query_color(index));
                    bytes.extend(formatter(color).into_bytes());
                }
            }
        }
        let _ = self.commands.send(TerminalTransportCommand::Write(bytes));
    }

    /// Queue an event for the UI thread, stamped with this run's generation.
    fn send(&self, kind: TerminalUiEventKind) {
        let _ = self.ui_events.send(TerminalUiEvent {
            generation: self.generation,
            kind,
        });
    }

    fn wakeup(&self) {
        if !self.wakeup_pending.swap(true, Ordering::AcqRel) {
            self.send(TerminalUiEventKind::Wakeup);
        }
    }
}

struct TerminalUiEvent {
    generation: u64,
    kind: TerminalUiEventKind,
}

enum TerminalUiEventKind {
    ConnectSsh(super::SshCommand),
    InputRejected(SharedString),
    Started,
    Wakeup,
    Title(String),
    ResetTitle,
    Exited {
        code: u32,
        signal: Option<String>,
    },
    Failed(String),
    /// See [`TerminalTransportEvent::NeedsLegacyAlgorithms`].
    NeedsLegacyAlgorithms,
    Prompt(ConnectionPrompt),
    HostOs(HostOs),
    Latency(Latency),
    /// A program's copy, by OSC 52.
    ClipboardStore(String),
    /// A notification a program asked for, by OSC 9 or 777.
    Notice(ProgramNotice),
    /// The folder the shell reported, by OSC 7 or 1337.
    Directory(ReportedDirectory),
    /// The folder a local shell is in, as this computer tells.
    WorkingDirectory(PathBuf),
    Bell,
    /// A finished line that a 关键字高亮 rule tells of.
    Keyword(KeywordHit),
    /// `rz` or `sz` started: the user chooses files or a folder.
    ZmodemAsk(ZmodemDirection),
}

fn append_message(term: &Arc<FairMutex<AlacrittyTerm>>, message: &str) {
    let mut processor = Processor::new();
    append_message_with_processor(term, &mut processor, message);
}

fn append_message_with_processor(
    term: &Arc<FairMutex<AlacrittyTerm>>,
    processor: &mut Processor,
    message: &str,
) {
    let line = format!("\r\n\x1b[2m[{message}]\x1b[0m\r\n");
    let mut term = term.lock();
    // A program that ended mid-frame left its synchronized update open:
    // neither that frame nor this message would show.
    if processor.sync_timeout().pending_timeout() {
        processor.stop_sync(&mut *term);
    }
    processor.advance(&mut *term, line.as_bytes());
}

/// What waiting for the transport came to.
enum Received<T, C> {
    Event(T),
    /// The UI thread had something to say to ZMODEM.
    Control(C),
    /// The deadline is up before anything came: an open synchronized
    /// update's, or a transfer's.
    Overdue,
    /// The transport is gone.
    Closed,
}

/// The transport's next event, or what the UI thread tells ZMODEM; with a
/// `deadline`, waiting only until then.
fn receive<T, C>(
    events: &async_channel::Receiver<T>,
    controls: &async_channel::Receiver<C>,
    deadline: Option<Instant>,
) -> Received<T, C> {
    async_io::block_on(async {
        let next = std::pin::pin!(events.recv());
        let control = std::pin::pin!(controls.recv());
        let either = select(next, control);
        let received = match deadline {
            None => either.await,
            // What has come already wins over a deadline that has passed.
            Some(deadline) => match select(either, async_io::Timer::at(deadline)).await {
                Either::Left((received, _)) => received,
                Either::Right(_) => return Received::Overdue,
            },
        };
        match received {
            Either::Left((Ok(event), _)) => Received::Event(event),
            Either::Right((Ok(control), _)) => Received::Control(control),
            Either::Left((Err(_), _)) | Either::Right((Err(_), _)) => Received::Closed,
        }
    })
}

fn earliest(one: Option<Instant>, other: Option<Instant>) -> Option<Instant> {
    match (one, other) {
        (Some(one), Some(other)) => Some(one.min(other)),
        (one, other) => one.or(other),
    }
}

/// What the parser thread keeps: the emulator it feeds, and what reads
/// the output beside it.
struct Parser {
    io: Arc<SessionIo>,
    timestamps: Arc<Mutex<super::timestamps::Timestamps>>,
    decoder: TerminalDecoder,
    hex_mode: bool,
    term: Arc<FairMutex<AlacrittyTerm>>,
    processor: Processor,
    /// Alacritty drops the notifications programs ask for.
    notices: NoticeScanner,
    rewrites: RewriteScanner,
    watcher: LineWatcher,
    highlights: SharedHighlights,
    proxy: TerminalEventProxy,
    run: Arc<Mutex<Option<RunHandle>>>,
    /// Takes the output first: `rz` and `sz`'s is not for the screen.
    zmodem: Zmodem,
    serial_progress: Arc<Mutex<Option<String>>>,
    transferring: Arc<AtomicBool>,
}

impl Parser {
    fn present_hex(&mut self, bytes: &[u8]) {
        let text = format!("{}\r\n", format_hex(bytes));
        let mut term = self.term.lock();
        let scroll = OutputScroll::capture(&self.io, &term);
        let mut timestamps = self.timestamps.lock().unwrap();
        if timestamps.is_tracking() {
            let mut handler = super::timestamps::TimestampHandler::new(&mut *term, &mut timestamps);
            self.processor.advance(&mut handler, text.as_bytes());
            timestamps.prune(&*term);
        } else {
            self.processor.advance(&mut *term, text.as_bytes());
        }
        scroll.restore(&mut term);
    }

    /// Show what ZMODEM let through and wrote, in order, send what it
    /// answers, and ask what it asks.
    fn transfer(&mut self, fed: Fed) {
        let Fed { shown, wire, ask } = fed;
        let isp = self.io.serial_isp_active.load(Ordering::Acquire);
        if isp {
            let _ = self.zmodem.control(ZmodemControl::Cancel, Instant::now());
        }
        for shown in shown {
            match shown {
                Shown::Output(bytes) => self.output(&bytes),
                Shown::Note(note) => {
                    *self.serial_progress.lock().unwrap() = note.status();
                    self.finish_output();
                    let mut term = self.term.lock();
                    end_overdue_sync(&mut self.processor, &mut term);
                    let text = note.render(term.columns());
                    self.processor.advance(&mut *term, text.as_bytes());
                }
            }
        }
        if !isp && !wire.is_empty() {
            let _ = self
                .proxy
                .commands
                .send(TerminalTransportCommand::WriteData(wire));
        }
        if !isp && let Some(direction) = ask {
            self.proxy.send(TerminalUiEventKind::ZmodemAsk(direction));
        }
        self.transferring
            .store(!isp && self.zmodem.active(), Ordering::Release);
    }

    /// Output for the emulator, and for what reads it beside: 关键字高亮,
    /// the programs' notifications and folders, an `exec --terminal` run.
    fn output(&mut self, bytes: &[u8]) {
        let bytes = self.decoder.decode(bytes, false);
        self.parsed_output(&bytes);
    }

    fn finish_output(&mut self) {
        let bytes = self.decoder.finish();
        if !bytes.is_empty() {
            self.parsed_output(&bytes);
        }
    }

    fn parsed_output(&mut self, bytes: &[u8]) {
        self.rewrites.scan(bytes);
        self.watcher.sync(current(&self.highlights));
        // The lines are only read under the lock; the rules match them
        // once it is let go.
        let lines = {
            let mut term = self.term.lock();
            let scroll = OutputScroll::capture(&self.io, &term);
            // Output that never pauses gives the wait no chance to see the
            // time is up.
            end_overdue_sync_timestamps(&mut self.processor, &mut term, &self.timestamps);
            let mut times = self.timestamps.lock().unwrap();
            let lines = if times.is_tracking() {
                let mut handler = super::timestamps::TimestampHandler::new(&mut *term, &mut times);
                let mut finished = Vec::new();
                if self.watcher.is_watching() {
                    let mut rest = bytes;
                    while let Some(newline) = rest.iter().position(|byte| *byte == b'\n') {
                        self.processor.advance(&mut handler, &rest[..newline]);
                        if !handler.term.mode().contains(TermMode::ALT_SCREEN)
                            && !self.processor.sync_timeout().pending_timeout()
                        {
                            finished.push(super::highlight::cursor_line(handler.term));
                        }
                        self.processor
                            .advance(&mut handler, &rest[newline..newline + 1]);
                        rest = &rest[newline + 1..];
                    }
                    self.processor.advance(&mut handler, rest);
                } else {
                    self.processor.advance(&mut handler, bytes);
                }
                times.prune(&*term);
                finished
            } else {
                advance_watching(
                    &mut self.processor,
                    &mut term,
                    bytes,
                    self.watcher.is_watching(),
                )
            };
            scroll.restore(&mut term);
            self.proxy.answer(&term);
            self.proxy.synchronized_output.store(
                self.processor.sync_timeout().pending_timeout(),
                Ordering::Release,
            );
            self.proxy
                .synchronized_frames
                .store(self.rewrites.synchronized_frames, Ordering::Release);
            lines
        };
        if let Some(hit) = self.watcher.check(lines, Instant::now()) {
            self.proxy.send(TerminalUiEventKind::Keyword(hit));
        }
        for notice in self.notices.scan(bytes) {
            self.proxy.send(TerminalUiEventKind::Notice(notice));
        }
        if let Some(directory) = self.notices.take_directory() {
            self.proxy.send(TerminalUiEventKind::Directory(directory));
        }
        feed_run(&self.run, bytes);
        if !bytes.is_empty() {
            self.proxy
                .rewritten_output
                .store(self.rewrites.count, Ordering::Release);
            self.proxy.received_output.fetch_add(1, Ordering::Release);
        }
    }
}

enum OutputScroll {
    Natural,
    Follow,
    Hold(usize),
}

impl OutputScroll {
    fn capture(io: &SessionIo, term: &AlacrittyTerm) -> Self {
        use super::session_io::{FOLLOW_OUTPUT, HOLD_OUTPUT};
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return Self::Natural;
        }
        match io.output_follow.load(Ordering::Acquire) {
            FOLLOW_OUTPUT => Self::Follow,
            HOLD_OUTPUT if term.grid().display_offset() == 0 => Self::Hold(Self::row_key(term, 0)),
            _ => Self::Natural,
        }
    }

    fn row_key(term: &AlacrittyTerm, line: i32) -> usize {
        &term.grid()[Line(line)][Column(0)] as *const _ as usize
    }

    fn restore(self, term: &mut AlacrittyTerm) {
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        match self {
            Self::Natural => {}
            Self::Follow => {
                if term.grid().display_offset() != 0 {
                    term.scroll_display(Scroll::Bottom);
                }
            }
            Self::Hold(anchor) if Self::row_key(term, 0) != anchor => {
                if let Some(offset) = (1..=term.history_size() as i32)
                    .find(|offset| Self::row_key(term, -*offset) == anchor)
                {
                    term.scroll_display(Scroll::Delta(offset));
                }
            }
            Self::Hold(_) => {}
        }
    }
}

#[derive(Default)]
struct OutputActivity {
    received: (u64, u64),
    fingerprint: Option<u64>,
    revision: u64,
    history: usize,
    rewrites: u64,
}

impl OutputActivity {
    fn observe(
        &mut self,
        received: (u64, u64),
        rewrites: u64,
        synchronized: bool,
        term: &AlacrittyTerm,
    ) {
        if synchronized {
            return;
        }
        let mut fingerprint = DefaultHasher::new();
        for line in 0..term.screen_lines() as i32 {
            for cell in &term.grid()[Line(line)] {
                cell.c.hash(&mut fingerprint);
            }
        }
        let fingerprint = fingerprint.finish();
        if self.received.0 != received.0 {
            self.revision = 0;
        } else if self
            .fingerprint
            .is_some_and(|previous| previous != fingerprint)
            || (self.history != term.history_size() && self.rewrites == rewrites)
        {
            self.revision = self.revision.wrapping_add(1);
        }
        self.received = received;
        self.fingerprint = Some(fingerprint);
        self.history = term.history_size();
        self.rewrites = rewrites;
    }
}

#[derive(Default)]
struct RewriteScanner {
    parser: alacritty_terminal::vte::Parser,
    count: u64,
    synchronized_frames: u64,
}

impl RewriteScanner {
    fn scan(&mut self, bytes: &[u8]) {
        struct Counter<'a> {
            rewrites: &'a mut u64,
            synchronized_frames: &'a mut u64,
        }
        impl alacritty_terminal::vte::Perform for Counter<'_> {
            fn csi_dispatch(
                &mut self,
                params: &alacritty_terminal::vte::Params,
                intermediates: &[u8],
                ignore: bool,
                action: char,
            ) {
                if !ignore
                    && matches!(
                        action,
                        'A' | 'B'
                            | 'C'
                            | 'D'
                            | 'E'
                            | 'F'
                            | 'G'
                            | 'H'
                            | 'f'
                            | 'd'
                            | 'a'
                            | 'e'
                            | '`'
                            | 'J'
                            | 'K'
                            | 'X'
                            | 'P'
                            | '@'
                            | 's'
                            | 'u'
                    )
                {
                    *self.rewrites = self.rewrites.wrapping_add(1);
                }
                if !ignore
                    && action == 'l'
                    && intermediates == b"?"
                    && params.iter().any(|param| param == [2026])
                {
                    *self.synchronized_frames = self.synchronized_frames.wrapping_add(1);
                }
            }
        }
        self.parser.advance(
            &mut Counter {
                rewrites: &mut self.count,
                synchronized_frames: &mut self.synchronized_frames,
            },
            bytes,
        );
    }
}

/// Hand output to the run the connection carries, and let it go once it
/// is over.
fn feed_run(run: &Mutex<Option<RunHandle>>, bytes: &[u8]) {
    let mut slot = lock_run(run);
    if let Some(handle) = slot.as_ref()
        && !handle.feed(bytes)
    {
        *slot = None;
    }
}

fn lock_run(run: &Mutex<Option<RunHandle>>) -> std::sync::MutexGuard<'_, Option<RunHandle>> {
    run.lock().unwrap_or_else(|error| error.into_inner())
}

/// Draw what an open synchronized update has held back, if its time is up.
/// Says whether it was.
fn end_overdue_sync(processor: &mut Processor, term: &mut AlacrittyTerm) -> bool {
    let overdue = processor
        .sync_timeout()
        .sync_timeout()
        .is_some_and(|deadline| deadline <= Instant::now());
    if overdue {
        processor.stop_sync(term);
    }
    overdue
}

fn end_overdue_sync_timestamps(
    processor: &mut Processor,
    term: &mut AlacrittyTerm,
    shared: &Mutex<super::timestamps::Timestamps>,
) -> bool {
    let mut times = shared.lock().unwrap();
    if !times.is_tracking() {
        return end_overdue_sync(processor, term);
    }
    let overdue = processor
        .sync_timeout()
        .sync_timeout()
        .is_some_and(|deadline| deadline <= Instant::now());
    if overdue {
        processor.stop_sync(&mut super::timestamps::TimestampHandler::new(
            term, &mut times,
        ));
        times.prune(term);
    }
    overdue
}

/// Select the scrollback and the screen, from the first line with text to
/// the last; the blank lines around them would only copy as empty lines.
/// With no text at all, nothing.
fn select_all(term: &mut AlacrittyTerm) {
    let lines = term.topmost_line().0..=term.bottommost_line().0;
    let has_text = |line: &i32| !term.grid()[Line(*line)].is_clear();
    let first = lines.clone().find(has_text);
    let last = lines.rev().find(has_text);
    term.selection = first.zip(last).map(|(first, last)| {
        let mut selection = Selection::new(
            SelectionType::Simple,
            Point::new(Line(first), Column(0)),
            Side::Left,
        );
        selection.update(Point::new(Line(last), term.last_column()), Side::Right);
        selection
    });
}

fn sanitize_title(title: &str) -> Option<String> {
    let title: String = title
        .chars()
        .filter(|character| !character.is_control())
        .take(80)
        .collect();
    (!title.trim().is_empty()).then_some(title)
}

fn encode_paste(text: &str, mode: TermMode) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        format!("\x1b[200~{}\x1b[201~", normalized.replace('\x1b', "")).into_bytes()
    } else {
        normalized.into_bytes()
    }
}

/// What `TerminalEngine::enter_command` types: with `replace` Ctrl-E and
/// Ctrl-U first, to the line's end and everything before it away (the
/// emacs keys of bash, zsh and fish alike), then the command as a paste,
/// then Enter to run it.
///
/// A full-screen program would take those keys for its own. A command of
/// several lines can only be put on the line in a bracketed paste: without
/// one, its first newline would run it.
fn encode_command(
    command: &str,
    run: bool,
    replace: bool,
    mode: TermMode,
) -> Result<Vec<u8>, SharedString> {
    if mode.contains(TermMode::ALT_SCREEN) {
        return Err(t!("terminal.command.full_screen"));
    }
    let normalized = command.replace("\r\n", "\n").replace('\r', "\n");
    let multiline = normalized.contains('\n');
    if !run && multiline && !mode.contains(TermMode::BRACKETED_PASTE) {
        return Err(t!("terminal.command.multiline"));
    }
    let mut bytes = if replace {
        b"\x05\x15".to_vec()
    } else {
        Vec::new()
    };
    if multiline {
        bytes.extend(encode_paste(&normalized, mode));
    } else {
        bytes.extend_from_slice(normalized.as_bytes());
    }
    if run {
        bytes.push(b'\r');
    }
    Ok(bytes)
}

/// See `TerminalEngine::clear_keeping_prompt`. Returns whether anything was
/// cleared.
fn clear_keeping_cursor_line(term: &mut AlacrittyTerm) -> bool {
    if term.mode().contains(TermMode::ALT_SCREEN) {
        return false;
    }
    term.scroll_display(Scroll::Bottom);
    term.selection = None;
    let cursor = term.grid().cursor.point;
    // The prompt may have wrapped onto the cursor's row; keep it whole. A part
    // already pushed into the scrollback goes with the scrollback.
    let start = safe_line_search_left(term, cursor).line.max(Line(0));
    let lines = start.0 as usize;
    if lines > 0 {
        let screen = Line(0)..Line(term.screen_lines() as i32);
        let grid = term.grid_mut();
        grid.scroll_up(&screen, lines);
        grid.cursor.point.line -= lines;
    }
    term.grid_mut().clear_history();
    true
}

fn prepare_term_for_user_input(term: &mut AlacrittyTerm) {
    term.scroll_display(Scroll::Bottom);
    term.selection = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::index::{Column, Line};
    use alacritty_terminal::vte::ansi::NamedColor;

    #[test]
    fn idle_background_polling_backs_off_without_throttling_active_terminals() {
        let mut polling = EventPolling::default();
        assert_eq!(polling.interval(false), Duration::from_millis(16));
        for _ in 0..8 {
            polling.observe(false);
        }
        assert_eq!(polling.interval(false), Duration::from_millis(100));
        assert_eq!(polling.interval(true), Duration::from_millis(16));
        polling.observe(true);
        assert_eq!(polling.interval(false), Duration::from_millis(16));
    }

    #[test]
    fn ordinary_cell_text_is_inline_and_combining_sequences_are_preserved() {
        for character in [' ', 'a', '中', '🦀'] {
            let mut cell = alacritty_terminal::term::cell::Cell {
                c: character,
                ..Default::default()
            };
            let text = cell_text(&cell);
            assert_eq!(text, character.to_string());
            assert!(!text.is_heap_allocated());
            cell.push_zerowidth('\u{301}');
            let text = cell_text(&cell);
            assert_eq!(text, format!("{character}\u{301}"));
            assert!(!text.is_heap_allocated());
            for _ in 0..32 {
                cell.push_zerowidth('\u{301}');
            }
            assert_eq!(
                cell_text(&cell),
                format!("{character}{}", "\u{301}".repeat(33))
            );
        }
    }

    #[gpui_kit::test]
    fn terminal_display_matchers_share_one_lazy_cache_per_app(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx| {
            let first = cx.default_global::<DisplaySearches>().clone();
            let second = cx.default_global::<DisplaySearches>().clone();
            assert!(Rc::ptr_eq(&first.links, &second.links));
            assert!(Rc::ptr_eq(&first.citations, &second.citations));
            assert!(first.links.borrow().is_none());
            assert!(first.citations.borrow().is_none());
            let mut linked = test_term(80, 4);
            feed(&mut linked, b"https://example.com");
            let plain = test_term(80, 4);
            assert_eq!(first.links(&linked).len(), 1);
            assert!(second.links(&plain).is_empty());
            assert_eq!(second.links(&linked)[0].1.as_ref(), "https://example.com");
            assert!(first.citations.borrow().is_none());
            feed(
                &mut linked,
                " \u{e200}cite\u{e202}turn0view0\u{e201}".as_bytes(),
            );
            assert_eq!(second.citations(&linked).len(), 1);
            assert!(first.citations(&plain).is_empty());
        });
    }

    #[test]
    fn synchronized_redraw_counter_handles_fragments_without_counting_title_text() {
        let mut scanner = RewriteScanner::default();
        for byte in b"\x1b[?2026h\x1b[2Jready\x1b[?2026l" {
            scanner.scan(&[*byte]);
        }
        assert_eq!(scanner.synchronized_frames, 1);
        assert_eq!(scanner.count, 1);
        scanner.scan(b"\x1b]0;Codex [?2026l\x07\x1b[?25l");
        assert_eq!(scanner.synchronized_frames, 1);
        scanner.scan(b"\x1b[?2026hnext\x1b[?2026l\x1b[?2026h");
        assert_eq!(scanner.synchronized_frames, 2);
    }

    #[test]
    fn output_queue_applies_backpressure_and_shutdown_releases_blocked_senders() {
        struct ObservedTransport(mpsc::Sender<async_channel::Sender<TerminalTransportEvent>>);

        impl super::super::TerminalTransport for ObservedTransport {
            fn run(
                self: Box<Self>,
                _: TerminalSize,
                commands: mpsc::Receiver<TerminalTransportCommand>,
                events: async_channel::Sender<TerminalTransportEvent>,
            ) -> anyhow::Result<()> {
                self.0.send(events)?;
                while let Ok(command) = commands.recv() {
                    if matches!(command, TerminalTransportCommand::Shutdown) {
                        break;
                    }
                }
                Ok(())
            }
        }

        let (transport, ready) = mpsc::channel();
        let runtime = run_test_transport(
            Box::new(ObservedTransport(transport)),
            TerminalEncoding::Utf8,
            Arc::default(),
        );
        let sender = ready.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(runtime.events.capacity(), Some(OUTPUT_QUEUE_CAPACITY));
        let grid = runtime.term.lock();
        sender
            .try_send(TerminalTransportEvent::Output(b"first".to_vec()))
            .unwrap();
        assert!(eventually(|| runtime.events.is_empty()));
        for _ in 0..OUTPUT_QUEUE_CAPACITY {
            sender
                .try_send(TerminalTransportEvent::Output(vec![b'x'; 8192]))
                .unwrap();
        }
        assert!(matches!(
            sender.try_send(TerminalTransportEvent::Output(vec![b'x'; 8192])),
            Err(async_channel::TrySendError::Full(_))
        ));
        let (done, completed) = mpsc::channel();
        let worker = thread::spawn(move || {
            let result = sender.send_blocking(TerminalTransportEvent::Output(vec![b'x'; 8192]));
            done.send(result.is_err()).unwrap();
        });
        assert!(completed.recv_timeout(Duration::from_millis(20)).is_err());
        runtime.shutdown();
        assert!(completed.recv_timeout(Duration::from_secs(2)).unwrap());
        worker.join().unwrap();
        let released = Arc::downgrade(&runtime.term);
        drop(grid);
        drop(runtime);
        assert!(eventually(|| released.strong_count() == 0));
    }

    #[test]
    fn output_larger_than_the_queue_is_parsed_in_order_without_loss() {
        let mut script: Vec<_> = (0..256)
            .map(|number| TerminalTransportEvent::Output(format!("{number}\r\n").into_bytes()))
            .collect();
        script.push(TerminalTransportEvent::Output(b"burst-finished".to_vec()));
        let runtime = run_script(script);
        assert!(screen_once_it_shows(&runtime, "burst-finished").contains("burst-finished"));
        let term = runtime.term.lock();
        let text = term.bounds_to_string(
            Point::new(term.topmost_line(), Column(0)),
            Point::new(term.bottommost_line(), term.last_column()),
        );
        let expected = (0..256)
            .map(|number| format!("{number}\n"))
            .collect::<String>();
        assert_eq!(text.trim_end(), format!("{expected}burst-finished"));
    }

    #[test]
    fn closing_many_terminals_releases_parser_grids() {
        let runtimes: Vec<_> = (0..24).map(|_| run_script(Vec::new())).collect();
        let grids: Vec<_> = runtimes
            .iter()
            .map(|runtime| Arc::downgrade(&runtime.term))
            .collect();
        drop(runtimes);
        assert!(eventually(|| grids
            .iter()
            .all(|grid| grid.strong_count() == 0)));
    }

    #[test]
    fn output_activity_ignores_cursor_title_style_and_identical_tui_redraws() {
        let mut term = test_term(40, 6);
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, b"Finished answer\r\n> ");
        let mut activity = OutputActivity::default();
        let mut rewrites = RewriteScanner::default();
        activity.observe((1, 1), rewrites.count, false, &term);
        let before = activity.revision;
        for (index, bytes) in [
            b"\x1b[?25l\x1b[H\x1b[?25h".as_slice(),
            b"\x1b]0;Codex idle\x07",
            b"\x1b[31m\x1b[0m\x1b[6n",
            b"\x1b[?2026h\x1b[2J\x1b[HFinished answer\r\n> \x1b[?2026l",
        ]
        .into_iter()
        .enumerate()
        {
            processor.advance(&mut term, bytes);
            rewrites.scan(bytes);
            activity.observe(
                (1, index as u64 + 2),
                rewrites.count,
                processor.sync_timeout().pending_timeout(),
                &term,
            );
            assert_eq!(activity.revision, before);
        }
        processor.advance(&mut term, b"\x1b[HNew answer");
        activity.observe((1, 9), rewrites.count + 1, false, &term);
        assert_ne!(activity.revision, before);
        activity.observe((2, 0), 0, false, &term);
        assert_eq!(activity.revision, 0);
    }

    #[test]
    fn output_activity_keeps_real_output_that_scrolls_into_history() {
        let mut term = test_term(20, 2);
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, b"same\r\nsame\r\n");
        let mut activity = OutputActivity::default();
        activity.observe((1, 1), 0, false, &term);
        processor.advance(&mut term, b"same\r\n");
        activity.observe((1, 2), 0, false, &term);
        assert_eq!(activity.revision, 1);
    }

    #[test]
    fn output_activity_handles_fragmented_synchronized_redraws_and_osc_titles() {
        let mut term = test_term(40, 6);
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, b"Finished answer\r\n> ");
        let mut activity = OutputActivity::default();
        let mut rewrites = RewriteScanner::default();
        activity.observe((1, 1), rewrites.count, false, &term);
        let redraw =
            b"\x1b]0;Codex [H idle\x07\x1b[?2026h\x1b[2J\x1b[HFinished answer\r\n> \x1b[?2026l";
        for (index, byte) in redraw.iter().enumerate() {
            processor.advance(&mut term, &[*byte]);
            rewrites.scan(&[*byte]);
            activity.observe(
                (1, index as u64 + 2),
                rewrites.count,
                processor.sync_timeout().pending_timeout(),
                &term,
            );
            assert_eq!(activity.revision, 0);
        }
    }

    fn test_term(columns: usize, rows: usize) -> AlacrittyTerm {
        test_term_with_channels(columns, rows).0
    }

    /// A terminal, with what it writes back to the program and what it
    /// tells the UI.
    fn test_term_with_channels(
        columns: usize,
        rows: usize,
    ) -> (
        AlacrittyTerm,
        mpsc::Receiver<TerminalTransportCommand>,
        mpsc::Receiver<TerminalUiEvent>,
    ) {
        let size = TerminalSize::new(columns, rows, 8, 16);
        let (proxy, command_receiver, ui_receiver) = test_proxy(size);
        let term = AlacrittyTerm::new(
            terminal_config(TerminalInteraction::default()),
            &size,
            proxy,
        );
        (term, command_receiver, ui_receiver)
    }

    /// What a terminal of `size` with the light theme reports through,
    /// with what it writes back to the program and what it tells the UI.
    fn test_proxy(
        size: TerminalSize,
    ) -> (
        TerminalEventProxy,
        mpsc::Receiver<TerminalTransportCommand>,
        mpsc::Receiver<TerminalUiEvent>,
    ) {
        let (commands, command_receiver) = mpsc::channel();
        let (ui_events, ui_receiver) = mpsc::channel();
        let proxy = TerminalEventProxy {
            serial_isp_active: Arc::new(AtomicBool::new(false)),
            generation: 1,
            commands,
            ui_events,
            size: Arc::new(Mutex::new(size)),
            wakeup_pending: Arc::new(AtomicBool::new(false)),
            received_output: Arc::new(AtomicU64::new(0)),
            rewritten_output: Arc::new(AtomicU64::new(0)),
            synchronized_output: Arc::new(AtomicBool::new(false)),
            synchronized_frames: Arc::new(AtomicU64::new(0)),
            replies: Arc::default(),
            theme: Arc::new(Mutex::new(
                TerminalTheme::default_for(gpui_kit::component::ThemeMode::Light).clone(),
            )),
        };
        (proxy, command_receiver, ui_receiver)
    }

    /// The answers go back together once the output is parsed, in the
    /// order asked, the colors too: termenv asks for the background and
    /// then for the cursor, and reads the answers in that order.
    #[test]
    fn queries_are_answered_in_the_order_asked() {
        let size = TerminalSize::new(20, 4, 8, 16);
        let (proxy, commands, _) = test_proxy(size);
        let mut term = AlacrittyTerm::new(
            terminal_config(TerminalInteraction::default()),
            &size,
            proxy.clone(),
        );
        feed(&mut term, b"ab\x1b]11;?\x1b\\\x1b[6n\x1b]4;1;?\x07");
        assert!(commands.try_iter().next().is_none());
        proxy.answer(&term);
        let written: Vec<_> = commands
            .try_iter()
            .map(|command| match command {
                TerminalTransportCommand::Write(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("only writes"),
            })
            .collect();
        assert_eq!(
            written,
            ["\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[1;3R\x1b]4;1;rgb:dcdc/2626/2626\x07"]
        );

        // A color the program set is the one it hears back.
        feed(&mut term, b"\x1b]11;rgb:12/34/56\x07\x1b]11;?\x07");
        proxy.answer(&term);
        assert!(matches!(
            commands.try_recv(),
            Ok(TerminalTransportCommand::Write(bytes)) if bytes == b"\x1b]11;rgb:1212/3434/5656\x07"
        ));
        // Nothing asked, nothing written.
        proxy.answer(&term);
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn serial_isp_suppresses_terminal_query_responses_without_replaying_them() {
        let size = TerminalSize::new(20, 4, 8, 16);
        let (proxy, commands, _) = test_proxy(size);
        let mut term = AlacrittyTerm::new(
            terminal_config(TerminalInteraction::default()),
            &size,
            proxy.clone(),
        );
        proxy.serial_isp_active.store(true, Ordering::Release);
        feed(&mut term, b"\x1b]11;?\x07");
        proxy.answer(&term);
        assert!(commands.try_recv().is_err());
        proxy.serial_isp_active.store(false, Ordering::Release);
        proxy.answer(&term);
        assert!(commands.try_recv().is_err());
        feed(&mut term, b"\x1b[6n");
        proxy.answer(&term);
        assert!(
            matches!(commands.try_recv(), Ok(TerminalTransportCommand::Write(bytes)) if bytes == b"\x1b[1;1R")
        );
    }

    /// A program asks whether keys can be told apart (Claude Code does, to
    /// take Shift+Enter), turns that on for as long as it runs and off
    /// again.
    #[test]
    fn programs_may_turn_on_the_kitty_keyboard_protocol() {
        let size = TerminalSize::new(20, 4, 8, 16);
        let (proxy, commands, _) = test_proxy(size);
        let mut term = AlacrittyTerm::new(
            terminal_config(TerminalInteraction::default()),
            &size,
            proxy.clone(),
        );
        let answer = |term: &AlacrittyTerm| {
            proxy.answer(term);
            commands
                .try_iter()
                .map(|command| match command {
                    TerminalTransportCommand::Write(bytes) => String::from_utf8(bytes).unwrap(),
                    _ => panic!("only writes"),
                })
                .collect::<Vec<_>>()
        };
        feed(&mut term, b"\x1b[?u");
        assert_eq!(answer(&term), ["\x1b[?0u"]);
        feed(&mut term, b"\x1b[>5u\x1b[?u");
        assert_eq!(answer(&term), ["\x1b[?5u"]);
        assert!(term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
        feed(&mut term, b"\x1b[<u");
        assert!(!term.mode().intersects(TermMode::KITTY_KEYBOARD_PROTOCOL));
    }

    /// Each link on screen: the text of its cells and where it leads.
    fn screen_links(term: &AlacrittyTerm) -> Vec<(String, String)> {
        let mut marker = LinkMarker::new(visible_links(term, &mut url_search()));
        let mut texts: Vec<String> = Vec::new();
        for indexed in term.renderable_content().display_iter {
            let Some(link) = marker.mark(indexed.point, indexed.cell.hyperlink()) else {
                continue;
            };
            if texts.len() <= link {
                texts.resize(link + 1, String::new());
            }
            if !indexed.cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                texts[link].push(indexed.cell.c);
            }
        }
        let links = marker.into_links();
        texts
            .into_iter()
            .zip(links.iter().map(ToString::to_string))
            .collect()
    }

    fn link(text: &str, uri: &str) -> (String, String) {
        (text.to_string(), uri.to_string())
    }

    #[test]
    fn web_addresses_in_the_text_are_links_without_the_sentence_around_them() {
        let mut term = test_term(80, 4);
        feed(
            &mut term,
            "Docs: https://help.ubuntu.com. (see https://a.b/c)\r\n详见https://a.b/d，谢谢\r\n"
                .as_bytes(),
        );
        feed(
            &mut term,
            b"https://en.wikipedia.org/wiki/Rust_(lang) ftp://a.b www.c.d\r\n",
        );
        assert_eq!(
            screen_links(&term),
            [
                link("https://help.ubuntu.com", "https://help.ubuntu.com"),
                link("https://a.b/c", "https://a.b/c"),
                link("https://a.b/d", "https://a.b/d"),
                link(
                    "https://en.wikipedia.org/wiki/Rust_(lang)",
                    "https://en.wikipedia.org/wiki/Rust_(lang)"
                ),
            ]
        );
    }

    #[test]
    fn a_wrapped_address_is_one_link() {
        let mut term = test_term(20, 4);
        feed(&mut term, b"go https://example.com/a/long/path now\r\n");
        let url = "https://example.com/a/long/path";
        assert_eq!(screen_links(&term), [link(url, url)]);
    }

    #[test]
    fn a_marked_link_leads_where_it_says_and_only_to_the_web() {
        let mut term = test_term(80, 4);
        feed(
            &mut term,
            "\x1b]8;;https://example.com/real\x1b\\示例\x1b]8;;\x1b\\ ".as_bytes(),
        );
        // The text of a marked link is not looked at: it is the mark that
        // says where it goes.
        feed(
            &mut term,
            b"\x1b]8;;https://x.y/\x1b\\https://elsewhere.z\x1b]8;;\x1b\\\r\n",
        );
        feed(
            &mut term,
            b"\x1b]8;;file://host/etc/hosts\x1b\\hosts\x1b]8;;\x1b\\\r\n",
        );
        assert_eq!(
            screen_links(&term),
            [
                link("示例", "https://example.com/real"),
                link("https://elsewhere.z", "https://x.y/"),
            ]
        );
    }

    #[test]
    fn notifications_and_the_bell_reach_the_ui() {
        let (mut term, _, ui_events) = test_term_with_channels(40, 4);
        // The parser thread scans what it feeds the terminal.
        let output = "构建中\r\n\x1b]777;notify;构建;完成\x07ok?\x07".as_bytes();
        let mut scanner = NoticeScanner::default();
        let found = scanner.scan(output);
        feed(&mut term, output);
        assert_eq!(
            found,
            [ProgramNotice {
                title: Some("构建".into()),
                body: "完成".into()
            }]
        );
        let bells = ui_events
            .try_iter()
            .filter(|event| matches!(event.kind, TerminalUiEventKind::Bell))
            .count();
        assert_eq!(bells, 1, "the BEL ending the OSC does not ring");
        assert_eq!(cursor_line_text(&term), "ok?");
        // An empty cursor line gives the nearest line above with text.
        feed(&mut term, b"\r\n\r\n");
        assert_eq!(cursor_line_text(&term), "ok?");
    }

    #[test]
    fn programs_may_copy_to_the_clipboard_but_not_read_it() {
        let (mut term, commands, ui_events) = test_term_with_channels(20, 2);
        feed(&mut term, b"\x1b]52;c;aGVsbG8=\x07");
        let copied: Vec<_> = ui_events
            .try_iter()
            .filter_map(|event| match event.kind {
                TerminalUiEventKind::ClipboardStore(text) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(copied, ["hello"]);
        // The primary selection is left alone, and asking for the clipboard
        // gets no answer.
        feed(&mut term, b"\x1b]52;p;aGVsbG8=\x07\x1b]52;c;?\x07");
        assert!(
            ui_events
                .try_iter()
                .all(|event| !matches!(event.kind, TerminalUiEventKind::ClipboardStore(_)))
        );
        assert!(commands.try_iter().next().is_none());
    }

    fn feed(term: &mut AlacrittyTerm, bytes: &[u8]) {
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new().advance(term, bytes);
    }

    #[test]
    fn streamed_ansi_output_preserves_ascii_spaces_and_erases_old_glyphs() {
        let mut term = test_term(40, 4);
        let mut processor: Processor = Processor::new();
        let output =
            "\x1b[?1049h\x1b[?2026h\x1b[2J\x1b[H中文 A\x1b[2m  \x1b[1mB C\x1b[0m\x1b[?2026l";
        for byte in output.as_bytes() {
            processor.advance(&mut term, std::slice::from_ref(byte));
        }
        for column in [4, 6, 7, 9] {
            let cell = &term.grid()[Line(0)][Column(column)];
            assert_eq!(cell.c, ' ');
            assert!(cell.zerowidth().is_none());
        }
        assert_eq!(term.grid()[Line(0)][Column(8)].c, 'B');
        assert_eq!(term.grid()[Line(0)][Column(10)].c, 'C');
        processor.advance(&mut term, b"\x1b[1;7H\x1b[K   X");
        for column in [6, 7, 8, 10] {
            assert_eq!(term.grid()[Line(0)][Column(column)].c, ' ');
        }
        assert_eq!(term.grid()[Line(0)][Column(9)].c, 'X');
    }

    #[test]
    fn ai_citations_require_complete_known_markup() {
        let single = "\u{e200}cite\u{e202}turn0view0\u{e201}";
        let multiple = "\u{e200}cite\u{e202}turn0search12\u{e202}turn1view2\u{e201}";
        let mut regex = RegexSearch::new(AI_CITATION_PATTERN).unwrap();
        for reference in [single, multiple] {
            let mut term = test_term(100, 4);
            feed(&mut term, format!("正文 {reference} END").as_bytes());
            let found = visible_matches(&term, &mut regex);
            assert_eq!(found.len(), 1);
            assert_eq!(
                term.bounds_to_string(*found[0].start(), *found[0].end()),
                reference
            );
            assert_eq!(term.grid()[Line(0)][Column(5)].c, '\u{e200}');
        }
        let mut styled = test_term(100, 4);
        feed(
            &mut styled,
            "\u{e200}cite\u{e202}turn\x1b[2m0view0\x1b[0m\u{e201}".as_bytes(),
        );
        let found = visible_matches(&styled, &mut regex);
        assert_eq!(found.len(), 1);
        assert_eq!(
            styled.bounds_to_string(*found[0].start(), *found[0].end()),
            single
        );
        for text in [
            "cite turn0view0",
            "\u{e200}",
            "\u{e201}",
            "\u{e202}",
            "\u{e200}cite\u{e202}turn0view0",
            "\u{e200}cite\u{e202}arbitrary text\u{e201}",
            "\u{e200}other\u{e202}turn0view0\u{e201}",
            "\u{e200}cite\u{e202}turn0view\r\n0\u{e201}",
        ] {
            let mut term = test_term(100, 4);
            feed(&mut term, text.as_bytes());
            assert!(visible_matches(&term, &mut regex).is_empty(), "{text}");
        }
    }

    #[test]
    fn ai_citations_match_after_fragmented_utf8_and_across_scrollback_wraps() {
        let reference = "\u{e200}cite\u{e202}turn0view0\u{e201}";
        let mut term = test_term(12, 2);
        let mut processor: Processor = Processor::new();
        let mut regex = RegexSearch::new(AI_CITATION_PATTERN).unwrap();
        for byte in "prefixxxxxx\u{e200}cite\u{e202}turn0view0".as_bytes() {
            processor.advance(&mut term, std::slice::from_ref(byte));
        }
        assert!(visible_matches(&term, &mut regex).is_empty());
        for byte in "\u{e201} END".as_bytes() {
            processor.advance(&mut term, std::slice::from_ref(byte));
        }
        let found = visible_matches(&term, &mut regex);
        assert_eq!(found.len(), 1);
        assert!(found[0].start().line.0 < 0);
        assert_eq!(
            term.bounds_to_string(*found[0].start(), *found[0].end()),
            reference
        );
        term.scroll_display(Scroll::Top);
        assert_eq!(visible_matches(&term, &mut regex), found);
        processor.advance(&mut term, b"\x1b[2J\x1b[Hplain text");
        term.scroll_display(Scroll::Bottom);
        assert!(visible_matches(&term, &mut regex).is_empty());
    }

    fn line_text(term: &AlacrittyTerm, line: i32) -> String {
        term.grid()[Line(line)]
            .into_iter()
            .map(|cell| cell.c)
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    fn position(search: &TerminalSearch) -> (Option<usize>, usize) {
        let position = search.position().unwrap();
        (position.current(), position.total())
    }

    #[test]
    fn find_reaches_into_the_scrollback_and_wraps() {
        let mut term = test_term(10, 3);
        feed(&mut term, b"err 1\r\nok\r\nerr 2\r\nok\r\nok\r\nerr 3");
        assert!(term.history_size() > 0);
        let mut search = TerminalSearch::new();

        search.set_query("err", &mut term);
        assert_eq!(position(&search), (Some(3), 3));

        search.step(SearchDirection::Up, &mut term);
        assert_eq!(position(&search), (Some(2), 3));
        search.step(SearchDirection::Up, &mut term);
        assert_eq!(position(&search), (Some(1), 3));
        // The oldest match is in the scrollback; the view scrolls up to it.
        assert!(term.grid().display_offset() > 0);
        let (_, focused) = search.visible(&term);
        assert_eq!(line_text(&term, focused.unwrap().start().line.0), "err 1");

        search.step(SearchDirection::Up, &mut term);
        assert_eq!(position(&search), (Some(3), 3));
        search.step(SearchDirection::Down, &mut term);
        assert_eq!(position(&search), (Some(1), 3));
    }

    #[test]
    fn visible_search_clamps_extreme_points_to_the_grid() {
        let mut term = test_term(10, 3);
        for _ in 0..8 {
            feed(&mut term, b"abcdefghijklmno\r\n");
        }

        let topmost = term.topmost_line();
        let bottommost = term.bottommost_line();
        for point in [Line(i32::MIN), Line(i32::MAX)] {
            let point = Point::new(point, Column(0));
            let left = safe_line_search_left(&term, point).line;
            let right = super::super::search::safe_line_search_right(&term, point).line;
            assert!((topmost..=bottommost).contains(&left));
            assert!((topmost..=bottommost).contains(&right));
        }

        let mut regex = RegexSearch::new("abc").unwrap();
        term.scroll_display(Scroll::Top);
        assert!(!visible_matches(&term, &mut regex).is_empty());
        term.scroll_display(Scroll::Bottom);
        let _ = visible_matches(&term, &mut regex);
    }

    #[test]
    fn find_starts_at_the_first_match_on_screen() {
        let mut term = test_term(10, 3);
        feed(&mut term, b"err 1\r\nok\r\nok\r\nerr 2\r\nerr 3");
        let mut search = TerminalSearch::new();
        search.set_query("err", &mut term);
        assert_eq!(position(&search), (Some(2), 3));
        assert_eq!(term.grid().display_offset(), 0);
    }

    #[test]
    fn find_is_literal_and_case_insensitive_by_default() {
        let mut term = test_term(20, 2);
        feed(&mut term, b"Error: err");
        let mut search = TerminalSearch::new();
        search.set_query("err", &mut term);
        assert_eq!(position(&search).1, 2);
        search.set_query("Err", &mut term);
        assert_eq!(position(&search).1, 2);
        search.set_query("e.r", &mut term);
        assert_eq!(position(&search).1, 0);
        assert_eq!(search.position().unwrap().label(), "无结果");
        search.set_query("", &mut term);
        assert!(search.position().is_none());
    }

    #[test]
    fn regex_search_respects_line_anchors_case_and_invalid_patterns() {
        let mut term = test_term(30, 5);
        feed(
            &mut term,
            "ERROR code=42\r\ninfo code=42\r\nerror code=7\r\n日志:失败".as_bytes(),
        );
        let mut search = TerminalSearch::new();
        search.set_options(super::SearchOptions {
            regex: true,
            case_sensitive: false,
        });
        search.set_query(r"^error code=\d+$", &mut term);
        assert_eq!(position(&search).1, 2);
        search.set_options(super::SearchOptions {
            regex: true,
            case_sensitive: true,
        });
        search.set_query(r"^ERROR code=\d+$", &mut term);
        assert_eq!(position(&search).1, 1);
        search.set_query("[", &mut term);
        assert!(search.error().is_some());
        assert!(search.position().is_none());
        assert!(search.visible(&term).0.is_empty());
        search.set_query("日志:失败", &mut term);
        assert!(search.error().is_none());
        assert_eq!(position(&search).1, 1);
        search.set_query(r"\bERROR\b|\b日志\b", &mut term);
        assert_eq!(position(&search).1, 2);
        search.set_query("^", &mut term);
        assert_eq!(position(&search).1, 0);
    }

    #[test]
    fn log_filter_keeps_whole_wrapped_lines_and_the_original_output() {
        let mut term = test_term(12, 4);
        let log = "INFO start\r\nERROR 日志 failed code=42\r\nINFO end";
        feed(&mut term, log.as_bytes());
        let term = Arc::new(FairMutex::new(term));
        let before = crate::terminal::kept_output::kept_output(&term.lock(), 100);
        let source = super::LogSource::new(term.clone(), Default::default());
        let result = source.filter(
            r"^ERROR.*code=\d+$",
            super::SearchOptions {
                regex: true,
                case_sensitive: true,
            },
        );
        assert_eq!(result.lines.len(), 1);
        assert_eq!(result.text(), "ERROR 日志 failed code=42");
        assert!(!result.lines[0].spans.is_empty());
        assert_eq!(
            crate::terminal::kept_output::kept_output(&term.lock(), 100),
            before
        );
        assert!(
            source
                .filter(
                    "[",
                    super::SearchOptions {
                        regex: true,
                        case_sensitive: false
                    }
                )
                .lines
                .is_empty()
        );
    }

    #[test]
    fn focused_match_follows_output_into_the_scrollback() {
        let mut term = test_term(10, 3);
        feed(&mut term, b"one\r\nmark\r\n");
        let mut search = TerminalSearch::new();
        search.set_query("mark", &mut term);
        feed(&mut term, b"two\r\nthree\r\nfour\r\n");

        let (_, focused) = search.visible(&term);
        let focused = focused.expect("the match is still in the buffer");
        assert!(focused.start().line.0 < 0);
        assert_eq!(line_text(&term, focused.start().line.0), "mark");
        assert_eq!(position(&search), (Some(1), 1));
    }

    #[test]
    fn find_highlights_both_cells_of_a_wide_match() {
        let mut term = test_term(12, 2);
        feed(&mut term, "a 日志".as_bytes());
        let mut search = TerminalSearch::new();
        search.set_query("日志", &mut term);
        let (matches, focused) = search.visible(&term);
        let mut marker = MatchMarker::new(&matches, focused.as_ref());
        let marks: Vec<_> = (0..6)
            .map(|column| marker.mark(Point::new(Line(0), Column(column))))
            .collect();
        assert_eq!(marks[1], SearchMark::None);
        assert_eq!(marks[2], SearchMark::Focused);
        assert_eq!(marks[4], SearchMark::Focused);
    }

    #[test]
    fn clearing_keeps_only_the_prompt_line() {
        let mut term = test_term(30, 4);
        feed(&mut term, b"a\r\nb\r\nc\r\nd\r\ne\r\nroot@localhost:~# ls");
        assert!(term.history_size() > 0);

        assert!(clear_keeping_cursor_line(&mut term));

        assert_eq!(term.history_size(), 0);
        assert_eq!(line_text(&term, 0), "root@localhost:~# ls");
        assert!((1..4).all(|line| line_text(&term, line).is_empty()));
        assert_eq!(term.grid().cursor.point, Point::new(Line(0), Column(20)));
        // The shell keeps writing beside its prompt.
        feed(&mut term, b"\r\nfile");
        assert_eq!(line_text(&term, 1), "file");
    }

    #[test]
    fn clearing_keeps_a_wrapped_prompt_whole() {
        let mut term = test_term(10, 4);
        feed(&mut term, b"x\r\ny\r\n0123456789abc");
        assert!(clear_keeping_cursor_line(&mut term));
        assert_eq!(line_text(&term, 0), "0123456789");
        assert_eq!(line_text(&term, 1), "abc");
        assert_eq!(term.grid().cursor.point, Point::new(Line(1), Column(3)));
    }

    #[test]
    fn clearing_leaves_a_full_screen_program_alone() {
        let mut term = test_term(10, 3);
        feed(&mut term, b"\x1b[?1049hvim");
        assert!(!clear_keeping_cursor_line(&mut term));
        assert_eq!(line_text(&term, 0), "vim");
    }

    #[test]
    fn sanitizes_terminal_titles() {
        assert_eq!(sanitize_title("hello\nworld"), Some("helloworld".into()));
        assert_eq!(sanitize_title("\n\t"), None);
    }

    #[test]
    fn terminal_size_implements_dimensions() {
        let size = TerminalSize::new(120, 40, 9, 18);
        assert_eq!(size.columns(), 120);
        assert_eq!(size.screen_lines(), 40);
    }

    #[test]
    fn default_cursor_is_a_blinking_block() {
        let term = test_term(8, 2);
        assert_eq!(term.cursor_style().shape, CursorShape::Block);
        assert!(term.cursor_style().blinking);
    }

    #[test]
    fn cursor_preferences_apply_and_programs_can_restore_the_default() {
        use super::super::TerminalCursorStyle;

        let mut term = test_term(8, 2);
        for (style, shape) in [
            (TerminalCursorStyle::Block, CursorShape::Block),
            (TerminalCursorStyle::Underline, CursorShape::Underline),
            (TerminalCursorStyle::Beam, CursorShape::Beam),
        ] {
            for blinking in [false, true] {
                let interaction = TerminalInteraction {
                    cursor_style: style,
                    cursor_blinking: blinking,
                    ..TerminalInteraction::default()
                };
                term.set_options(terminal_config(interaction));
                assert_eq!(term.cursor_style(), CursorStyle { shape, blinking });
                // A program can request a steady block, then return to the
                // user's preference with DECSCUSR 0.
                feed(&mut term, b"\x1b[2 q");
                assert_eq!(term.cursor_style().shape, CursorShape::Block);
                assert!(!term.cursor_style().blinking);
                feed(&mut term, b"\x1b[0 q");
                assert_eq!(term.cursor_style(), CursorStyle { shape, blinking });
            }
        }
    }

    #[test]
    fn parses_ansi_color_wide_characters_and_alternate_screen() {
        let mut term = test_term(12, 3);
        feed(&mut term, b"\x1b[31mA\x1b[0m");
        assert_eq!(
            term.grid()[Line(0)][Column(0)].fg,
            Color::Named(NamedColor::Red)
        );

        feed(&mut term, "你".as_bytes());
        assert!(
            term.grid()[Line(0)][Column(1)]
                .flags
                .contains(Flags::WIDE_CHAR)
        );
        assert!(
            term.grid()[Line(0)][Column(2)]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        );

        feed(&mut term, b"\x1b[?1049hB");
        assert!(term.mode().contains(TermMode::ALT_SCREEN));
        assert!((0..12).any(|column| term.grid()[Line(0)][Column(column)].c == 'B'));
        feed(&mut term, b"\x1b[?1049l");
        assert!(!term.mode().contains(TermMode::ALT_SCREEN));
        assert_eq!(term.grid()[Line(0)][Column(0)].c, 'A');
    }

    #[test]
    fn caps_scrollback_at_ten_thousand_lines() {
        let mut term = test_term(4, 2);
        feed(&mut term, "x\r\n".repeat(10_050).as_bytes());
        assert_eq!(
            term.grid().total_lines() - term.grid().screen_lines(),
            10_000
        );
    }

    #[test]
    fn returns_selected_text() {
        let mut term = test_term(8, 2);
        feed(&mut term, b"hello");
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(1)),
            Side::Left,
        ));
        term.selection
            .as_mut()
            .unwrap()
            .update(Point::new(Line(0), Column(3)), Side::Right);
        assert_eq!(term.selection_to_string().as_deref(), Some("ell"));
    }

    #[test]
    fn block_selection_preserves_row_breaks_and_empty_rows() {
        let mut term = test_term(20, 4);
        feed(&mut term, "xxab  zz\r\nxx    zz\r\nxx你c zz".as_bytes());
        for (start, start_side, end, end_side) in [
            ((0, 2), Side::Left, (2, 5), Side::Right),
            ((2, 5), Side::Right, (0, 2), Side::Left),
        ] {
            term.selection = Some(Selection::new(
                SelectionType::Block,
                Point::new(Line(start.0), Column(start.1)),
                start_side,
            ));
            term.selection
                .as_mut()
                .unwrap()
                .update(Point::new(Line(end.0), Column(end.1)), end_side);
            assert_eq!(term.selection_to_string().as_deref(), Some("ab\n\n你c"));
        }
        term.selection.as_mut().unwrap().ty = SelectionType::Simple;
        assert!(term.selection_to_string().unwrap().contains('\n'));
        term.selection = Some(Selection::new(
            SelectionType::Block,
            Point::new(Line(0), Column(0)),
            Side::Left,
        ));
        assert_eq!(term.selection_to_string(), None);
    }

    #[test]
    fn select_all_takes_the_scrollback_without_the_blank_lines_around_the_text() {
        let mut term = test_term(10, 3);
        select_all(&mut term);
        assert_eq!(term.selection, None);

        // Two blank lines scroll off the top first; the cursor ends on a
        // blank line below the text.
        feed(&mut term, b"\r\n\r\none\r\n  two  \r\nthree\r\nfour\r\n");
        select_all(&mut term);
        assert_eq!(
            term.selection_to_string().as_deref(),
            Some("one\n  two\nthree\nfour")
        );
    }

    #[test]
    fn supports_reverse_word_line_and_empty_selections() {
        let mut term = test_term(20, 2);
        feed(&mut term, b"alpha.txt beta");

        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(4)),
            Side::Right,
        ));
        term.selection
            .as_mut()
            .unwrap()
            .update(Point::new(Line(0), Column(1)), Side::Left);
        assert_eq!(term.selection_to_string().as_deref(), Some("lpha"));

        term.selection = Some(Selection::new(
            SelectionType::Semantic,
            Point::new(Line(0), Column(2)),
            Side::Left,
        ));
        assert_eq!(term.selection_to_string().as_deref(), Some("alpha.txt"));

        term.selection = Some(Selection::new(
            SelectionType::Lines,
            Point::new(Line(0), Column(7)),
            Side::Left,
        ));
        assert_eq!(
            term.selection_to_string().as_deref(),
            Some("alpha.txt beta\n")
        );

        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        ));
        assert_eq!(term.selection_to_string(), None);
    }

    #[test]
    fn selected_text_preserves_cjk_and_joins_soft_wrapped_lines() {
        let mut term = test_term(4, 2);
        feed(&mut term, "ab你cd".as_bytes());
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(1)),
            Side::Left,
        ));
        term.selection
            .as_mut()
            .unwrap()
            .update(Point::new(Line(1), Column(1)), Side::Right);
        assert_eq!(term.selection_to_string().as_deref(), Some("b你cd"));
    }

    #[test]
    fn wide_character_selection_highlights_both_grid_cells() {
        let cell = |flags, selected| TerminalCell {
            character: " ".into(),
            foreground: Color::Named(NamedColor::Foreground),
            background: Color::Named(NamedColor::Background),
            flags,
            selected,
            search: if selected {
                SearchMark::Match
            } else {
                SearchMark::None
            },
            link: None,
            highlight: None,
        };
        let mut cells = vec![
            cell(Flags::WIDE_CHAR, true),
            cell(Flags::WIDE_CHAR_SPACER, false),
            cell(Flags::empty(), false),
            cell(Flags::WIDE_CHAR, false),
            cell(Flags::WIDE_CHAR_SPACER, true),
            cell(Flags::empty(), false),
        ];

        normalize_wide_character_selection(&mut cells, 3);

        assert!(cells[0].selected);
        assert!(cells[1].selected);
        assert!(!cells[2].selected);
        assert!(cells[3].selected);
        assert!(cells[4].selected);
        assert!(!cells[5].selected);
        assert_eq!(cells[1].search, SearchMark::Match);
        assert_eq!(cells[3].search, SearchMark::Match);
        assert_eq!(cells[2].search, SearchMark::None);
    }

    #[test]
    fn the_scrollbar_counts_lines_from_the_top_of_the_history() {
        let mut term = test_term(8, 2);
        feed(&mut term, "1\r\n2\r\n3\r\n4\r\n5".as_bytes());
        assert_eq!(term.grid().history_size(), 3);

        scroll_to(&mut term, 0);
        assert_eq!(term.grid().display_offset(), 3);
        scroll_to(&mut term, 2);
        assert_eq!(term.grid().display_offset(), 1);
        // Past the bottom is the bottom.
        scroll_to(&mut term, 10);
        assert_eq!(term.grid().display_offset(), 0);
    }

    #[test]
    fn assistant_scroll_holds_the_bottom_view_until_follow_is_enabled_again() {
        use crate::terminal::session_io::{FOLLOW_OUTPUT, HOLD_OUTPUT};

        let mut term = test_term(8, 2);
        let io = SessionIo::default();
        feed(&mut term, b"one\r\ntwo");
        assert_eq!(term.grid().display_offset(), 0);
        io.output_follow.store(HOLD_OUTPUT, Ordering::Release);
        let scroll = OutputScroll::capture(&io, &term);
        feed(&mut term, b"\r\nthree\r\nfour");
        scroll.restore(&mut term);
        assert_eq!(term.grid().display_offset(), 2);
        assert_eq!(term.grid()[Line(-2)][Column(0)].c, 'o');
        let scroll = OutputScroll::capture(&io, &term);
        feed(&mut term, b"\r\nfive");
        scroll.restore(&mut term);
        assert_eq!(term.grid().display_offset(), 3);
        io.output_follow.store(FOLLOW_OUTPUT, Ordering::Release);
        OutputScroll::capture(&io, &term).restore(&mut term);
        assert_eq!(term.grid().display_offset(), 0);
    }

    #[test]
    fn user_input_returns_to_bottom_and_clears_selection() {
        let mut term = test_term(8, 2);
        feed(&mut term, "one\r\ntwo\r\nthree\r\n".as_bytes());
        term.scroll_display(Scroll::Delta(2));
        term.selection = Some(Selection::new(
            SelectionType::Semantic,
            Point::new(Line(-1), Column(1)),
            Side::Left,
        ));
        assert!(term.grid().display_offset() > 0);
        assert!(term.selection.is_some());

        prepare_term_for_user_input(&mut term);

        assert_eq!(term.grid().display_offset(), 0);
        assert!(term.selection.is_none());
    }

    #[test]
    fn bracketed_paste_filters_escape_and_normalizes_newlines() {
        assert_eq!(
            encode_paste("a\r\nb\x1bc", TermMode::BRACKETED_PASTE),
            b"\x1b[200~a\nbc\x1b[201~"
        );
        assert_eq!(encode_paste("a\rb", TermMode::default()), b"a\nb");
    }

    #[test]
    fn a_command_takes_the_place_of_the_input_line_and_runs_on_enter() {
        assert_eq!(
            encode_command("ls -l", false, true, TermMode::BRACKETED_PASTE),
            Ok(b"\x05\x15ls -l".to_vec())
        );
        assert_eq!(
            encode_command("ls -l", true, true, TermMode::default()),
            Ok(b"\x05\x15ls -l\r".to_vec())
        );
        // Not replacing, only the command.
        assert_eq!(
            encode_command("dir", true, false, TermMode::default()),
            Ok(b"dir\r".to_vec())
        );
        // Several lines wait on the line only in a bracketed paste.
        let lines = "for f in *\ndo echo $f\ndone";
        assert!(encode_command(lines, false, true, TermMode::BRACKETED_PASTE).is_ok());
        assert!(encode_command(lines, false, true, TermMode::default()).is_err());
        assert!(encode_command(lines, true, true, TermMode::default()).is_ok());
        // vim and less have the keys to themselves.
        assert!(encode_command("ls", true, true, TermMode::ALT_SCREEN).is_err());
    }

    #[test]
    fn single_line_snippets_do_not_depend_on_stale_bracketed_paste_mode() {
        for mode in [TermMode::default(), TermMode::BRACKETED_PASTE] {
            assert_eq!(
                encode_command("root", false, false, mode),
                Ok(b"root".to_vec())
            );
            assert_eq!(
                encode_command("root", true, false, mode),
                Ok(b"root\r".to_vec())
            );
            assert_eq!(
                encode_command("~root", true, false, mode),
                Ok(b"~root\r".to_vec())
            );
        }
        for command in ["first\rsecond", "first\r\nsecond", "first\nsecond"] {
            assert!(encode_command(command, false, false, TermMode::default()).is_err());
            assert_eq!(
                encode_command(command, false, false, TermMode::BRACKETED_PASTE),
                Ok(b"\x1b[200~first\nsecond\x1b[201~".to_vec())
            );
        }
    }

    /// Sends its events, then stays quiet until shut down, as a shell does
    /// when nothing is typed.
    struct ScriptedTransport(Vec<TerminalTransportEvent>);

    impl super::super::TerminalTransport for ScriptedTransport {
        fn run(
            self: Box<Self>,
            _: TerminalSize,
            commands: mpsc::Receiver<TerminalTransportCommand>,
            events: async_channel::Sender<TerminalTransportEvent>,
        ) -> anyhow::Result<()> {
            for event in self.0 {
                events.send_blocking(event)?;
            }
            while let Ok(command) = commands.recv() {
                if matches!(command, TerminalTransportCommand::Shutdown) {
                    break;
                }
            }
            Ok(())
        }
    }

    /// A terminal whose transport plays `script`.
    fn run_script(script: Vec<TerminalTransportEvent>) -> TerminalRuntime {
        run_encoded_script(script, TerminalEncoding::Utf8, Arc::default())
    }

    fn run_encoded_script(
        script: Vec<TerminalTransportEvent>,
        encoding: TerminalEncoding,
        io: Arc<SessionIo>,
    ) -> TerminalRuntime {
        run_test_transport(Box::new(ScriptedTransport(script)), encoding, io)
    }

    fn run_test_transport(
        transport: Box<dyn super::super::TerminalTransport>,
        encoding: TerminalEncoding,
        io: Arc<SessionIo>,
    ) -> TerminalRuntime {
        let (ui_events, _) = mpsc::channel();
        TerminalRuntime::start(
            1,
            TerminalSize::new(40, 4, 8, 16),
            transport,
            ui_events,
            RuntimeOptions {
                highlights: Arc::default(),
                encoding,
                theme: Arc::new(Mutex::new(
                    TerminalTheme::default_for(gpui_kit::component::ThemeMode::Light).clone(),
                )),
                interaction: TerminalInteraction::default(),
                io,
                replay: None,
                kept_timestamps: None,
            },
        )
    }

    /// The screen's text once it holds `text`, or what it holds after two
    /// seconds of waiting.
    fn screen_once_it_shows(runtime: &TerminalRuntime, text: &str) -> String {
        let started = Instant::now();
        loop {
            let term = runtime.term.lock();
            let screen = (0..4)
                .map(|line| {
                    term.grid()[Line(line)]
                        .into_iter()
                        .filter(|cell| !cell.flags.contains(Flags::WIDE_CHAR_SPACER))
                        .map(|cell| cell.c)
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect::<Vec<_>>()
                .join("\n");
            drop(term);
            if screen.contains(text) || started.elapsed() > Duration::from_secs(2) {
                return screen;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_update_left_open_is_drawn_once_its_time_is_up() {
        // `printf '\e[?2026h'`, or a program killed between beginning a
        // frame and ending it: nothing ends the update.
        let started = Instant::now();
        let runtime = run_script(vec![
            TerminalTransportEvent::Started,
            TerminalTransportEvent::Output(b"before \x1b[?2026hframe".to_vec()),
        ]);
        assert!(screen_once_it_shows(&runtime, "before frame").contains("before frame"));
        // Held back meanwhile, as the update asked.
        assert!(started.elapsed() >= Duration::from_millis(150));
    }

    #[test]
    fn encoded_output_is_streamed_to_the_emulator_while_logs_keep_wire_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wire.log");
        let io = Arc::new(SessionIo::default());
        io.set_recording(Recording::open(&path, false).unwrap());
        let raw = encode_input(
            TerminalEncoding::Gb18030,
            "\x1b[31m中文😀\x1b[0m".as_bytes().to_vec(),
        )
        .unwrap();
        let script = raw
            .iter()
            .map(|byte| TerminalTransportEvent::Output(vec![*byte]))
            .collect();
        let runtime = run_encoded_script(script, TerminalEncoding::Gb18030, io.clone());
        let screen = screen_once_it_shows(&runtime, "中文😀");
        assert!(screen.contains("中文😀"), "{screen}");
        io.stop_recording();
        assert_eq!(std::fs::read(path).unwrap(), raw);
    }

    #[test]
    fn hex_receive_bypasses_the_legacy_decoder() {
        let io = Arc::new(SessionIo::default());
        io.receive_hex.store(true, Ordering::Release);
        let runtime = run_encoded_script(
            vec![TerminalTransportEvent::Output(vec![0xd6, 0xd0, 0, 0xff])],
            TerminalEncoding::Gbk,
            io,
        );
        let screen = screen_once_it_shows(&runtime, "D6 D0 00 FF");
        assert!(screen.contains("D6 D0 00 FF"), "{screen}");
    }

    #[test]
    fn what_a_terminal_kept_is_drawn_above_its_shell() {
        let runtime = run_script(vec![
            TerminalTransportEvent::Replay(b"$ ls\r\nsrc\r\n".to_vec()),
            TerminalTransportEvent::Started,
            TerminalTransportEvent::Output(b"$ ".to_vec()),
        ]);
        let screen = screen_once_it_shows(&runtime, "src\n$");
        assert!(screen.starts_with("$ ls\nsrc\n$"), "{screen}");
    }

    /// What a terminal connected again in its tab showed (issue #162) is
    /// on its new screen from the start, the new shell below it.
    #[test]
    fn what_a_reconnected_terminal_showed_is_there_from_the_start() {
        let (ui_events, _) = mpsc::channel();
        let script = vec![
            TerminalTransportEvent::Started,
            TerminalTransportEvent::Output(b"new$ ".to_vec()),
        ];
        let runtime = TerminalRuntime::start(
            2,
            TerminalSize::new(40, 4, 8, 16),
            Box::new(ScriptedTransport(script)),
            ui_events,
            RuntimeOptions {
                encoding: TerminalEncoding::default(),
                highlights: Arc::default(),
                theme: Arc::new(Mutex::new(
                    TerminalTheme::default_for(gpui_kit::component::ThemeMode::Light).clone(),
                )),
                interaction: TerminalInteraction::default(),
                io: Arc::default(),
                replay: Some(b"old$ ls\r\nsrc\r\n".to_vec()),
                kept_timestamps: None,
            },
        );
        assert_eq!(line_text(&runtime.term.lock(), 1), "src");
        let screen = screen_once_it_shows(&runtime, "new$");
        assert!(screen.starts_with("old$ ls\nsrc\nnew$"), "{screen}");
    }

    #[test]
    fn an_update_ended_in_time_is_drawn_whole() {
        let runtime = run_script(vec![
            TerminalTransportEvent::Output(b"\x1b[?2026hone ".to_vec()),
            TerminalTransportEvent::Output(b"two\x1b[?2026l".to_vec()),
        ]);
        assert!(screen_once_it_shows(&runtime, "one two").contains("one two"));
    }

    #[test]
    fn a_program_that_ends_mid_frame_still_shows_the_frame_and_its_exit() {
        let runtime = run_script(vec![
            TerminalTransportEvent::Output(b"\x1b[?2026hframe".to_vec()),
            TerminalTransportEvent::Exited {
                code: 137,
                signal: None,
            },
        ]);
        let screen = screen_once_it_shows(&runtime, "退出码 137");
        assert!(screen.contains("frame"), "{screen}");
        assert!(screen.contains("[进程已退出，退出码 137]"), "{screen}");
    }

    #[test]
    fn output_that_never_pauses_does_not_hold_an_update_open() {
        let mut term = test_term(40, 4);
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, b"\x1b[?2026hframe");
        assert!(!end_overdue_sync(&mut processor, &mut term));
        assert_eq!(line_text(&term, 0), "");
        thread::sleep(Duration::from_millis(160));
        assert!(end_overdue_sync(&mut processor, &mut term));
        assert_eq!(line_text(&term, 0), "frame");
        // Done with, the next output is drawn as it comes.
        processor.advance(&mut term, b" more");
        assert_eq!(line_text(&term, 0), "frame more");
    }

    /// A transport the test speaks through: what it sends comes out as
    /// the transport's events, and the commands it gets go back to it.
    struct PipedTransport {
        events: mpsc::Receiver<TerminalTransportEvent>,
        commands: mpsc::Sender<TerminalTransportCommand>,
    }

    impl super::super::TerminalTransport for PipedTransport {
        fn run(
            self: Box<Self>,
            _: TerminalSize,
            commands: mpsc::Receiver<TerminalTransportCommand>,
            events: async_channel::Sender<TerminalTransportEvent>,
        ) -> anyhow::Result<()> {
            let incoming = self.events;
            thread::spawn(move || {
                while let Ok(event) = incoming.recv() {
                    if events.send_blocking(event).is_err() {
                        break;
                    }
                }
            });
            while let Ok(command) = commands.recv() {
                let shutdown = matches!(command, TerminalTransportCommand::Shutdown);
                let _ = self.commands.send(command);
                if shutdown {
                    break;
                }
            }
            Ok(())
        }
    }

    /// A terminal 60 by 6 on a [`PipedTransport`]: the runtime, what the
    /// test sends as the transport, the commands the transport gets, and
    /// what the parser thread tells the UI.
    fn piped() -> (
        TerminalRuntime,
        mpsc::Sender<TerminalTransportEvent>,
        mpsc::Receiver<TerminalTransportCommand>,
        mpsc::Receiver<TerminalUiEvent>,
    ) {
        let (events, events_in) = mpsc::channel();
        let (commands_out, commands) = mpsc::channel();
        let (ui_events, ui) = mpsc::channel();
        let runtime = TerminalRuntime::start(
            1,
            TerminalSize::new(60, 6, 8, 16),
            Box::new(PipedTransport {
                events: events_in,
                commands: commands_out,
            }),
            ui_events,
            RuntimeOptions {
                highlights: Arc::default(),
                encoding: TerminalEncoding::default(),
                theme: Arc::new(Mutex::new(
                    TerminalTheme::default_for(gpui_kit::component::ThemeMode::Light).clone(),
                )),
                interaction: TerminalInteraction::default(),
                io: Arc::default(),
                replay: None,
                kept_timestamps: None,
            },
        );
        events.send(TerminalTransportEvent::Started).unwrap();
        (runtime, events, commands, ui)
    }

    fn screen_text(runtime: &TerminalRuntime) -> String {
        let term = runtime.term.lock();
        (0..term.screen_lines() as i32)
            .map(|line| {
                term.grid()[Line(line)]
                    .into_iter()
                    .filter(|cell| !cell.flags.contains(Flags::WIDE_CHAR_SPACER))
                    .map(|cell| cell.c)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn serial_isp_gate_blocks_runtime_writes_including_focus_reports() {
        let (runtime, _events, commands, _ui) = piped();
        runtime.serial_isp_active.store(true, Ordering::Release);
        runtime.write(b"manual".to_vec());
        runtime.write(b"\x1b[I".to_vec());
        assert!(commands.try_recv().is_err());
        runtime.serial_isp_active.store(false, Ordering::Release);
        runtime.write(b"ok".to_vec());
        assert!(
            matches!(next_command(&commands), Some(TerminalTransportCommand::Write(bytes)) if bytes == b"ok")
        );
    }

    /// Wait for `done` to hold, two seconds at most.
    fn eventually(mut done: impl FnMut() -> bool) -> bool {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(2) {
            if done() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// The next command the transport got that is not a resize, if one
    /// comes soon.
    fn next_command(
        commands: &mpsc::Receiver<TerminalTransportCommand>,
    ) -> Option<TerminalTransportCommand> {
        loop {
            match commands.recv_timeout(Duration::from_millis(300)) {
                Ok(TerminalTransportCommand::Resize(_)) => {}
                Ok(command) => return Some(command),
                Err(_) => return None,
            }
        }
    }

    const SZ_STARTS: &[u8] = b"rz\r**\x18B00000000000000\r\x8a\x11";

    #[test]
    fn sz_asks_for_a_folder_and_keeps_the_keys_but_ctrl_c() {
        let (runtime, events, commands, ui) = piped();
        events
            .send(TerminalTransportEvent::Output(
                [b"$ sz notes.txt\r\n".as_slice(), SZ_STARTS].concat(),
            ))
            .unwrap();
        let asked = ui
            .iter()
            .find(|event| matches!(event.kind, TerminalUiEventKind::ZmodemAsk(_)));
        assert!(matches!(
            asked.map(|event| event.kind),
            Some(TerminalUiEventKind::ZmodemAsk(ZmodemDirection::Download))
        ));
        assert!(runtime.transferring());
        // The header is not for the screen.
        assert_eq!(screen_text(&runtime).lines().next(), Some("$ sz notes.txt"));
        assert!(!screen_text(&runtime).contains("B00"));

        // Keys go nowhere meanwhile; Ctrl+C cancels.
        runtime.write(b"ls".to_vec());
        runtime.write(b"\x03".to_vec());
        match next_command(&commands) {
            Some(TerminalTransportCommand::WriteData(bytes)) => {
                assert!(bytes.starts_with(&[0x18; 10]));
            }
            other => panic!("expected the cancel, got {other:?}"),
        }
        assert!(eventually(|| screen_text(&runtime).contains("已取消")));
        assert!(eventually(|| !runtime.transferring()));
        runtime.write(b"ls".to_vec());
        assert!(matches!(
            next_command(&commands),
            Some(TerminalTransportCommand::Write(bytes)) if bytes == b"ls"
        ));
    }

    #[test]
    fn a_folder_chosen_starts_the_download_and_a_lost_connection_ends_it() {
        let folder = tempfile::tempdir().unwrap();
        let (runtime, events, commands, ui) = piped();
        events
            .send(TerminalTransportEvent::Output(SZ_STARTS.to_vec()))
            .unwrap();
        assert!(ui.iter().any(|event| matches!(
            event.kind,
            TerminalUiEventKind::ZmodemAsk(ZmodemDirection::Download)
        )));
        runtime
            .zmodem
            .try_send(ZmodemControl::Reply(ZmodemReply::Folder(
                folder.path().to_path_buf(),
            )))
            .unwrap();
        match next_command(&commands) {
            // ZRINIT: ready to receive.
            Some(TerminalTransportCommand::WriteData(bytes)) => {
                assert!(bytes.starts_with(b"**\x18B01"));
            }
            other => panic!("expected ZRINIT, got {other:?}"),
        }
        assert!(eventually(
            || screen_text(&runtime).contains("正在用 ZMODEM 下载到")
        ));

        events
            .send(TerminalTransportEvent::Failed("断了".into()))
            .unwrap();
        assert!(eventually(
            || screen_text(&runtime).contains("传输中断：连接已断开")
        ));
        assert!(eventually(|| !runtime.transferring()));
    }

    /// A connection lost under the shell says why, where an exit code
    /// would go (issue #140).
    #[test]
    fn a_lost_connection_is_said_with_its_reason() {
        let (runtime, events, _commands, ui) = piped();
        events.send(TerminalTransportEvent::Started).unwrap();
        events
            .send(TerminalTransportEvent::Lost("连接被重置".into()))
            .unwrap();
        assert!(ui.iter().any(|event| matches!(
            &event.kind,
            TerminalUiEventKind::Failed(reason) if reason == "连接被重置"
        )));
        assert!(eventually(
            || screen_text(&runtime).contains("连接已断开：连接被重置")
        ));
        assert!(!screen_text(&runtime).contains("退出码"));
    }

    #[test]
    fn a_lost_connection_flushes_pending_sync_frame_and_resets_sync_state() {
        let runtime = run_script(vec![
            TerminalTransportEvent::Started,
            TerminalTransportEvent::Output(b"\x1b[?2026hframe".to_vec()),
            TerminalTransportEvent::Lost("连接被重置".into()),
        ]);
        let screen = screen_once_it_shows(&runtime, "连接已断开：连接被重置");
        assert!(screen.contains("frame"), "{screen}");
        assert!(screen.contains("连接已断开：连接被重置"), "{screen}");
        assert!(!runtime.synchronized_output.load(Ordering::Acquire));
    }

    #[test]
    fn waiting_stops_at_the_deadline_but_not_before_what_has_come() {
        // Something comes in the end, so a wait past the deadline fails the
        // test rather than hangs it.
        let (late, receiver) = async_channel::unbounded();
        let (control, controls) = async_channel::unbounded();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(1));
            let _ = late.send_blocking(0);
        });
        let soon = Instant::now() + Duration::from_millis(20);
        assert!(matches!(
            receive(&receiver, &controls, Some(soon)),
            Received::Overdue
        ));
        assert!(Instant::now() >= soon);

        let (sender, receiver) = async_channel::unbounded();
        sender.send_blocking(1).unwrap();
        let past = Instant::now();
        assert!(matches!(
            receive(&receiver, &controls, Some(past)),
            Received::Event(1)
        ));
        sender.send_blocking(2).unwrap();
        assert!(matches!(
            receive(&receiver, &controls, None),
            Received::Event(2)
        ));
        // What the UI thread tells a transfer comes between events.
        control.send_blocking('c').unwrap();
        assert!(matches!(
            receive(&receiver, &controls, None),
            Received::Control('c')
        ));
        drop(sender);
        assert!(matches!(
            receive(&receiver, &controls, None),
            Received::Closed
        ));
    }
}
