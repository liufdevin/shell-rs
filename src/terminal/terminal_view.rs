use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, atomic::AtomicBool, mpsc};
use std::time::Duration;

use alacritty_terminal::index::{Column, Line, Point as TerminalPoint, Side};
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::COUNT;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenu},
    notification::Notification,
    resizable::{ResizableState, h_resizable, resizable_panel},
    scroll::{ScrollableElement as _, Scrollbar},
    spinner::Spinner,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use unicode_width::UnicodeWidthChar as _;

use crate::app::{
    CatalogIcon, ClearTerminal, CopyTerminal, CopyTerminalFindResults, DismissTerminalFind,
    FindInTerminal, FindNextInTerminal, FindPreviousInTerminal, PasteTerminal, SelectAllTerminal,
    ShowTool, TerminalZoom, ToggleComposePane, ToggleTerminalFindOption, ToggleWideTerminal,
    ToolKind, TranslateSelection, TranslateTerminalBuffer, ZoomTerminalAt, ZoomTerminalIn,
    ZoomTerminalOut, ZoomTerminalReset, parse_keys,
};
use crate::connection::{ConnectionPromptReply, Latency};
use crate::i18n::{UiLocale, t};
use crate::translation::{
    Settings as TranslationSettings, SharedCredentialStore, TerminalTranslationEvent,
    TerminalTranslationView, Translator,
};

use super::box_drawing::{self, CellMetrics};
use super::font;
use super::local_shell::dropped_paths;
use super::log_filter::LogResults;
use super::mouse::{self, MouseReport, ReportButton, ReportKind};
use super::scrollbar::{ScrollbackHandle, WideScrollHandle};
use super::search::{SearchMark, SearchOptions, SearchPosition, TerminalFindOption};
use super::{
    BackspaceKey, MiddleClick, RightClick, SearchDirection, SerialExchangeOutcome, SerialExpect,
    SharedTerminalTransportFactory, TerminalColors, TerminalEngine, TerminalEvent, TerminalFont,
    TerminalInput, TerminalInputEvent, TerminalInteraction, TerminalLifecycle, TerminalSize,
    TerminalSnapshot, TerminalStatus, TerminalTheme, WideColumns, WideTerminalSettings,
    ZmodemReply,
};

pub const TERMINAL_KEY_CONTEXT: &str = "Terminal";
/// Key context of a terminal's find bar.
pub const TERMINAL_FIND_KEY_CONTEXT: &str = "TerminalFind";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TerminalPresentation {
    serial_progress: Option<String>,
    status: TerminalStatus,
    generation: u64,
    title: Option<String>,
    unread_output: bool,
    latency: Option<Latency>,
    recording: Option<PathBuf>,
    modes: super::SerialDataModes,
    command_group: super::CommandGroupStatus,
}

/// How long typing in the find bar pauses before the scrollback is searched.
/// A full search of a long scrollback takes a frame or more, so it waits for
/// the query to settle rather than running on every keystroke.
const FIND_DEBOUNCE: Duration = Duration::from_millis(80);

/// How many rows of output a terminal translation takes from the scrollback.
/// Full-screen programs have no scrollback, so their current screen is all.
const TRANSLATION_SCREEN_LINES: usize = 10_000;

/// How long the pointer rests on a link before its address shows.
const LINK_TOOLTIP_DELAY: Duration = Duration::from_millis(500);

/// How often a selection drag held past the top or the bottom scrolls on,
/// and the most lines a step takes, however far out the pointer is.
const EDGE_SCROLL_INTERVAL: Duration = Duration::from_millis(50);
const EDGE_SCROLL_MOST: i32 = 10;

/// The key held to open a link with a click, as the tooltip names it.
#[cfg(target_os = "macos")]
const OPEN_LINK_KEY: &str = "⌘";
#[cfg(not(target_os = "macos"))]
const OPEN_LINK_KEY: &str = "Ctrl";

/// Whether `modifiers` hold the key that opens a link: ⌘, or Ctrl where
/// there is no ⌘. A plain click selects text, as it always has.
fn opens_links(modifiers: &Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.platform
    } else {
        modifiers.control
    }
}

fn text_selection_type(click_count: usize, modifiers: Modifiers) -> SelectionType {
    if modifiers.alt {
        return SelectionType::Block;
    }
    match click_count {
        2 => SelectionType::Semantic,
        count if count >= 3 => SelectionType::Lines,
        _ => SelectionType::Simple,
    }
}

/// What a key does in a terminal whose connection has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndedKey {
    /// Enter: connect again in the same tab.
    Reconnect,
    /// Space: close the tab.
    Close,
}

/// The key's meaning once the connection has ended: a fresh press of plain
/// Enter or Space, nothing held, typed through an input method or
/// modified.
fn ended_key(event: &KeyDownEvent, lifecycle: &TerminalLifecycle) -> Option<EndedKey> {
    let ended = matches!(
        lifecycle,
        TerminalLifecycle::Exited { .. } | TerminalLifecycle::Failed(_)
    );
    if !ended
        || event.keystroke.modifiers != Modifiers::default()
        || event.is_held
        || event.prefer_character_input
    {
        return None;
    }
    match event.keystroke.key.as_str() {
        "enter" => Some(EndedKey::Reconnect),
        "space" => Some(EndedKey::Close),
        _ => None,
    }
}

/// What a terminal is called for screen readers. Asked for each time it is
/// drawn, so it follows the interface language.
type TerminalLabel = Rc<dyn Fn(&App) -> SharedString>;

/// What a terminal's owner adds to its context menu, built as the menu
/// opens.
#[derive(Clone)]
pub struct TerminalMenuItems {
    /// More to copy, below 复制.
    pub copy: CopyItems,
    /// The commands at the bottom, from the terminal's lifecycle.
    pub commands: CommandItems,
}

pub type CopyItems = Rc<dyn Fn(PopupMenu, &App) -> PopupMenu>;
pub type CommandItems = Rc<dyn Fn(PopupMenu, &TerminalLifecycle) -> PopupMenu>;

/// Whether 撰写窗格 shows, for the check of its item in the context menu.
/// The workspace owns the pane and keeps this in step.
#[derive(Clone, Copy, Debug, Default)]
pub struct ComposePaneShown(pub bool);

impl Global for ComposePaneShown {}

/// Whether the user muted the crowded-`htop` hint for the rest of this run.
#[derive(Clone, Copy, Debug, Default)]
struct HtopHintMuted(bool);

impl Global for HtopHintMuted {}

/// The open find bar of one terminal.
struct FindBar {
    input: Entity<InputState>,
    /// The search waiting for typing to pause, if any.
    pending: Option<Task<()>>,
    options: SearchOptions,
    matching_lines: bool,
    paused: bool,
    results: Rc<LogResults>,
    selected: Option<usize>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    filter_task: Option<Task<()>>,
    revision: u64,
    source_revision: u64,
    filtered_output: Option<(u64, u64)>,
    _subscription: Subscription,
}

impl FindBar {
    /// A uniform list normally keeps its pixel offset when row height changes.
    /// Keep the first visible result instead, or the tail when already there.
    fn preserve_scroll_on_zoom(&self) {
        let count = self.results.lines.len();
        if !self.matching_lines || count == 0 {
            return;
        }
        let state = self.scroll.0.borrow();
        let Some(size) = state.last_item_size else {
            return;
        };
        if state.deferred_scroll_to_item.is_some() || size.contents.height <= size.item.height {
            return;
        }
        let offset = -state.base_handle.offset().y;
        let row_height = size.contents.height / count as f32;
        drop(state);
        if self.scroll.is_scrolled_to_end() == Some(true) {
            self.scroll.scroll_to_bottom();
        } else {
            let top = (offset / row_height).floor() as usize;
            self.scroll.scroll_to_item_strict(top, ScrollStrategy::Top);
        }
    }
}

gpui_kit::actions!(shellrs_terminal, [SendTab, SendBackTab, CopyIfSelected]);

/// The terminal's keys that no setting changes.
pub(crate) fn terminal_key_bindings() -> Vec<KeyBinding> {
    let mut bindings = vec![
        KeyBinding::new("tab", SendTab, Some(TERMINAL_KEY_CONTEXT)),
        KeyBinding::new("shift-tab", SendBackTab, Some(TERMINAL_KEY_CONTEXT)),
    ];
    // Shift+Insert pastes on Windows and Linux, as in Xshell, PuTTY and
    // Windows Terminal, besides 粘贴's own key (issue #145); Ctrl+Insert
    // copies what is selected, as in Xshell and Windows Terminal, and with
    // nothing selected goes to the program. Selection tools, as Feishu's and
    // Yuanbao's, press it to read what was selected (issue #158). A Mac
    // keyboard has no Insert: there both go to the program.
    if !cfg!(target_os = "macos") {
        bindings.push(KeyBinding::new(
            "shift-insert",
            PasteTerminal,
            Some(TERMINAL_KEY_CONTEXT),
        ));
        bindings.push(KeyBinding::new(
            "ctrl-insert",
            CopyIfSelected,
            Some(TERMINAL_KEY_CONTEXT),
        ));
    }
    bindings
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollTarget {
    History,
    AlternateScreen,
    /// The program asked for the mouse: the wheel is reported to it.
    Report,
    FontZoom,
}

#[derive(Clone, Copy, Debug, Default)]
struct ScrollAccumulator {
    fractional_lines: f32,
    target: Option<ScrollTarget>,
}

impl ScrollAccumulator {
    fn reset(&mut self) {
        self.fractional_lines = 0.;
        self.target = None;
    }

    fn consume(&mut self, delta: ScrollDelta, line_height: Pixels, target: ScrollTarget) -> i32 {
        if self.target != Some(target) {
            self.fractional_lines = 0.;
            self.target = Some(target);
        }

        // High-resolution wheels can send fractions of a line. Preserve
        // those for zoom without changing how programs receive scrolling.
        self.fractional_lines += match delta {
            ScrollDelta::Lines(delta) if target == ScrollTarget::FontZoom => delta.y,
            ScrollDelta::Lines(delta) => {
                self.fractional_lines = 0.;
                return delta.y.round() as i32;
            }
            ScrollDelta::Pixels(delta) => delta.y.as_f32() / line_height.as_f32().max(1.),
        };
        let complete_lines = self.fractional_lines.trunc() as i32;
        self.fractional_lines -= complete_lines as f32;
        complete_lines.clamp(-12, 12)
    }
}

/// Where the grid sits on screen and how large one cell of it is.
#[derive(Clone, Copy, Debug)]
struct TerminalGeometry {
    bounds: Bounds<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
}

impl TerminalGeometry {
    fn cell_bounds(&self, column: usize, row: usize, width: usize) -> Bounds<Pixels> {
        Bounds::new(
            point(
                self.bounds.left() + self.cell_width * column as f32,
                self.bounds.top() + self.line_height * row as f32,
            ),
            size(self.cell_width * width as f32, self.line_height),
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct TerminalViewport {
    window_id: WindowId,
    window_size: Size<Pixels>,
    font_size: Pixels,
    geometry: TerminalGeometry,
    columns: usize,
    rows: usize,
    display_offset: usize,
    cursor_bounds: Bounds<Pixels>,
    clip_bounds: Bounds<Pixels>,
}

#[derive(Clone, Copy, PartialEq)]
struct HeldColumns {
    columns: usize,
    window_id: WindowId,
    window_size: Size<Pixels>,
}

impl TerminalViewport {
    fn visible_columns(&self) -> usize {
        (self.clip_bounds.size.width / self.geometry.cell_width).floor() as usize
    }

    /// The cell on screen under `position`, if it is over the grid.
    fn cell_at(&self, position: gpui_kit::Point<Pixels>) -> Option<(usize, usize)> {
        screen_cell(&self.geometry, self.columns, self.rows, position)
    }

    /// The cell on screen nearest `position`, which may be outside: where a
    /// drag that left the terminal is reported.
    fn nearest_cell(&self, position: gpui_kit::Point<Pixels>) -> (usize, usize) {
        let (point, _) = self.grid_point(position);
        (
            point.column.0,
            (point.line.0 + self.display_offset as i32).max(0) as usize,
        )
    }

    /// How many lines a step scrolls with a selection drag at `position`:
    /// none over the grid, up into the history (positive) above it, down
    /// below it, the more the farther out, as every editor does.
    fn edge_scroll(&self, position: gpui_kit::Point<Pixels>) -> i32 {
        let top = self.geometry.bounds.top();
        let bottom = top + self.geometry.line_height * self.rows as f32;
        let line = self.geometry.line_height.as_f32().max(1.);
        let lines =
            |distance: Pixels| (1 + (distance.as_f32() / line) as i32).min(EDGE_SCROLL_MOST);
        if position.y < top {
            lines(top - position.y)
        } else if position.y >= bottom {
            -lines(position.y - bottom)
        } else {
            0
        }
    }

    fn grid_point(&self, position: gpui_kit::Point<Pixels>) -> (TerminalPoint, Side) {
        grid_point(
            position,
            self.geometry.bounds,
            self.geometry.cell_width,
            self.geometry.line_height,
            self.display_offset,
            self.columns,
            self.rows,
        )
    }
}

/// The link under the pointer, and where the pointer is.
#[derive(Clone, Debug, PartialEq)]
struct HoveredLink {
    /// Which link of the snapshot, as the cells number them.
    index: usize,
    uri: SharedString,
    position: gpui_kit::Point<Pixels>,
}

pub struct TerminalView {
    serial_service_config: Option<SerialServiceConfig>,
    serial_services: RefCell<Option<(u64, std::sync::Arc<crate::monitor::SerialServices>)>>,
    serial_service_override: Option<crate::host::MonitorChannel>,
    timestamp_subscription: Option<Subscription>,
    timestamp_target: Option<(
        Entity<crate::host::HostStore>,
        String,
        Option<crate::host::HostId>,
    )>,
    timestamp_marks: [Option<super::LineTimestamp>; 2],
    timestamp_generation: u64,
    engine: Entity<TerminalEngine>,
    tab_active: bool,
    tab_activated: bool,
    unread_output: bool,
    received_output_revision: (u64, u64),
    element_id: ElementId,
    label: TerminalLabel,
    focus_handle: FocusHandle,
    focus_window: WindowId,
    marked_text: String,
    marked_selection: Range<usize>,
    viewport: Option<TerminalViewport>,
    ime_cursor_bounds: Option<Bounds<Pixels>>,
    requested_size: TerminalSize,
    pending_size: Rc<Cell<Option<TerminalSize>>>,
    /// While the host sidebar is hidden, the terminal keeps the columns it
    /// had with the sidebar open. A window resize clears this and adapts.
    held_columns: Option<HeldColumns>,
    wide_scroll: Option<WideScrollHandle>,
    /// Owned by this view, including across reconnects and window transfers.
    font_size_override: Option<Pixels>,
    /// A selection drag is under way.
    selecting: bool,
    /// A selection drag held past the top or the bottom: how many lines
    /// each step scrolls, up when positive, and where across the edge row
    /// the selection ends. The steps run while it is set.
    edge_scroll: Option<(i32, Column, Side)>,
    edge_scroll_task: Option<Task<()>>,
    command_group_task: Option<Task<()>>,
    scroll_accumulator: ScrollAccumulator,
    context_menu: Option<(Entity<PopupMenu>, gpui_kit::Point<Pixels>)>,
    context_menu_subscription: Option<Subscription>,
    menu_items: Option<TerminalMenuItems>,
    /// Files dropped on it are for ZMODEM: see [`Self::take_dropped_files`].
    takes_dropped_files: bool,
    reconnect_action: Option<Box<dyn Action>>,
    close_action: Option<Box<dyn Action>>,
    cancel_action: Option<Box<dyn Action>>,
    /// Set by Enter or Space after the connection ended, until the
    /// terminal starts again: keys queued meanwhile do not act twice.
    reconnect_pending: bool,
    find: Option<FindBar>,
    /// The translated side of this terminal's split, when it is open.
    translation: Option<Entity<TerminalTranslationView>>,
    translation_subscription: Option<Subscription>,
    /// Reads the file a full-screen editor shows before the translation starts.
    translation_file_task: Option<Task<()>>,
    translation_split: Entity<ResizableState>,
    translation_split_id: ElementId,
    translation_id: SharedString,
    /// Counts opened translations so a stale file read cannot replace a new one.
    translation_generation: u64,
    /// Whether this terminal can open the right-sidebar Processes tool.
    offers_processes: bool,
    /// Shown when `htop`'s per-CPU meters fill the screen and hide processes.
    htop_hint_visible: bool,
    /// Dismissed for this terminal session.
    htop_hint_dismissed: bool,
    cursor_visible: bool,
    focused: bool,
    hovered_link: Option<HoveredLink>,
    /// The hovered link's address shows, the pointer having rested on it.
    link_tooltip: bool,
    link_tooltip_task: Option<Task<()>>,
    /// The button the program was told went down, until it hears it go up.
    reported_button: Option<ReportButton>,
    /// The cell the program last heard of: motion is reported once a cell.
    reported_cell: Option<(usize, usize)>,
    /// What the Backspace key sends: the host's choice, DEL for others.
    backspace: crate::host::Backspace,
    _subscriptions: Vec<Subscription>,
    _blink_task: Task<()>,
}

struct SerialServiceConfig {
    connector: std::sync::Arc<dyn crate::monitor::MonitorConnector>,
    settings: crate::host::MonitorSettings,
    candidates: Vec<(String, crate::host::HostLogin)>,
}

impl TerminalView {
    pub fn bind_timestamps(
        &mut self,
        store: Entity<crate::host::HostStore>,
        key: String,
        host: Option<crate::host::HostId>,
        cx: &mut Context<Self>,
    ) {
        let enabled = store.read(cx).timestamps_enabled(&key);
        self.engine
            .update(cx, |engine, cx| engine.set_timestamps_enabled(enabled, cx));
        let observed_key = key.clone();
        self.timestamp_subscription = Some(cx.observe(&store, move |this, store, cx| {
            let enabled = store.read(cx).timestamps_enabled(&observed_key);
            if this.engine.read(cx).timestamps_enabled() != enabled {
                this.engine
                    .update(cx, |engine, cx| engine.set_timestamps_enabled(enabled, cx));
                cx.notify();
            }
        }));
        self.timestamp_target = Some((store, key, host));
        cx.notify();
    }

    pub fn timestamp_command(
        &mut self,
        command: &crate::utilities::UtilityCommand,
        cx: &mut Context<Self>,
    ) {
        use crate::utilities::UtilityCommand;
        match command {
            UtilityCommand::SetBoundary(end) => {
                let generation = self.engine.read(cx).generation();
                if let Some(stamp) = self.engine.read(cx).selected_timestamp(*end) {
                    if self.timestamp_generation != generation {
                        self.timestamp_marks = [None, None];
                    }
                    self.timestamp_generation = generation;
                    self.timestamp_marks[usize::from(*end)] = Some(stamp);
                }
            }
            UtilityCommand::Toggle(enabled) => {
                if let Some((store, key, host)) = &self.timestamp_target {
                    store.update(cx, |store, cx| {
                        store.set_timestamps_enabled(key.clone(), *host, *enabled, cx)
                    });
                }
            }
            UtilityCommand::Pick(_, stamp)
                if self.engine.read(cx).timestamp_is_retained(*stamp) =>
            {
                let generation = self.engine.read(cx).generation();
                if self.timestamp_generation != generation || self.timestamp_marks[1].is_some() {
                    self.timestamp_marks = [None, None];
                }
                self.timestamp_generation = generation;
                if self.timestamp_marks[0].is_none() {
                    self.timestamp_marks[0] = Some(*stamp);
                } else {
                    self.timestamp_marks[1] = Some(*stamp);
                }
            }
            UtilityCommand::Clear => self.timestamp_marks = [None, None],
            UtilityCommand::Copy => {
                if let Some(text) = self.engine.read(cx).timestamped_selection() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            UtilityCommand::CopyDifference => {
                if let Some(text) = self.timestamp_difference(cx) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            _ => {}
        }
        cx.notify();
    }

    pub fn timestamp_marks(&self, cx: &App) -> [Option<super::LineTimestamp>; 2] {
        if self.engine.read(cx).generation() == self.timestamp_generation {
            self.timestamp_marks
        } else {
            [None, None]
        }
    }
    pub fn timestamp_difference(&self, cx: &App) -> Option<String> {
        let [Some(first), Some(last)] = self.timestamp_marks(cx) else {
            return None;
        };
        let millis = first.elapsed_ns.abs_diff(last.elapsed_ns) as f64 / 1_000_000.;
        Some(
            t!(
                "utilities.difference",
                seconds = format!("{:.3}", millis / 1000.),
                millis = format!("{millis:.3}")
            )
            .to_string(),
        )
    }
    pub fn timestamp_enabled(&self, cx: &App) -> bool {
        self.engine.read(cx).timestamps_enabled()
    }

    pub(crate) fn set_output_follow(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.engine.read(cx).set_output_follow(enabled);
        if enabled
            && let Some(find) = &self.find
            && !find.results.lines.is_empty()
        {
            find.scroll
                .scroll_to_item(find.results.lines.len() - 1, ScrollStrategy::Bottom);
        }
        cx.notify();
    }

    pub(crate) fn toggle_log_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.as_ref().is_some_and(|find| find.matching_lines) {
            self.dismiss_find(window, cx);
        } else {
            self.open_find(window, cx);
            self.toggle_find_option(TerminalFindOption::MatchingLines, window, cx);
        }
    }

    pub(crate) fn log_filter_active(&self) -> bool {
        self.find.as_ref().is_some_and(|find| find.matching_lines)
    }

    pub(crate) fn serial_log_filter(&self, cx: &App) -> Option<crate::serial::SerialLogFilter> {
        let find = self.find.as_ref().filter(|find| find.matching_lines)?;
        Some(crate::serial::SerialLogFilter {
            query: find.input.read(cx).value().to_string(),
            regex: find.options.regex,
            case_sensitive: find.options.case_sensitive,
        })
    }

    pub(crate) fn restore_serial_log_filter(
        &mut self,
        filter: crate::serial::SerialLogFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_find(window, cx);
        if let Some(find) = &mut self.find {
            find.matching_lines = true;
            find.options.regex = filter.regex;
            find.options.case_sensitive = filter.case_sensitive;
            find.input
                .update(cx, |input, cx| input.set_value(filter.query, window, cx));
            self.run_find(cx);
        }
    }

    pub(crate) fn log_export(&self, cx: &App) -> impl FnOnce() -> String + Send + 'static {
        let timestamps = self.timestamp_enabled(cx);
        let filtered = self
            .find
            .as_ref()
            .filter(|find| find.matching_lines)
            .map(|find| {
                find.results
                    .lines
                    .iter()
                    .map(|line| (line.text.clone(), line.timestamp))
                    .collect::<Vec<_>>()
            });
        let source = self.engine.read(cx).log_source();
        move || match filtered {
            Some(lines) => super::log_filter::format_log(
                lines
                    .iter()
                    .map(|(text, timestamp)| (text.as_ref(), *timestamp)),
                timestamps,
            ),
            None => source.text(timestamps),
        }
    }
    pub fn has_timestamp_target(&self, cx: &App) -> bool {
        self.timestamp_target
            .as_ref()
            .is_some_and(|(store, _, host)| {
                host.is_none_or(|host| store.read(cx).host(host).is_some())
            })
    }

    pub fn visible_timestamps(&self, cx: &App) -> Vec<super::LineTimestamp> {
        self.engine.read(cx).visible_timestamps()
    }

    pub fn timestamp_selection_available(&self, end: bool, cx: &App) -> bool {
        !self.find.as_ref().is_some_and(|find| find.matching_lines)
            && self.engine.read(cx).selected_timestamp(end).is_some()
    }

    pub fn timestamp_copy_available(&self, cx: &App) -> bool {
        !self.find.as_ref().is_some_and(|find| find.matching_lines)
            && self.engine.read(cx).has_selection()
    }
    pub fn new(
        element_id: impl Into<ElementId>,
        label: impl Fn(&App) -> SharedString + 'static,
        factory: SharedTerminalTransportFactory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_connection(
            element_id,
            label,
            factory,
            super::session_io::TerminalOptions::default(),
            window,
            cx,
        )
    }

    pub(super) fn new_connection(
        element_id: impl Into<ElementId>,
        label: impl Fn(&App) -> SharedString + 'static,
        factory: SharedTerminalTransportFactory,
        options: super::session_io::TerminalOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let element_id = element_id.into();
        let translation_id: SharedString = format!("terminal-translation-{element_id}").into();
        let translation_split_id: ElementId =
            format!("terminal-translation-split-{element_id}").into();
        // The standalone serial assistant has no remote host.
        let protocol = options.remote_protocol.or_else(|| {
            options
                .serial
                .as_ref()
                .map(|_| crate::host::ProtocolKind::Serial)
        });
        let wide = WideTerminalSettings::current(cx);
        let (wide_scroll, requested_size) = if wide.starts_wide(protocol) {
            (Some(WideScrollHandle::default()), wide.initial_size())
        } else {
            (None, TerminalSize::DEFAULT)
        };
        let engine =
            cx.new(|cx| TerminalEngine::new_connection(factory, options, requested_size, cx));
        let focus_handle = cx.focus_handle();
        let translation_split = cx.new(|_| ResizableState::default());
        let subscriptions = vec![
            cx.observe(&engine, |this, engine, cx| {
                let engine = engine.read(cx);
                let reset_route =
                    this.serial_services
                        .borrow()
                        .as_ref()
                        .is_some_and(|(generation, _)| {
                            *generation != engine.generation()
                                || engine.lifecycle() != &TerminalLifecycle::Running
                        });
                if reset_route {
                    this.clear_serial_services();
                }
                if this.tab_active && engine.lifecycle() == &TerminalLifecycle::Running {
                    this.tab_activated = true;
                }
                let revision = engine.received_output_revision();
                if revision != this.received_output_revision {
                    let same_connection = revision.0 == this.received_output_revision.0;
                    this.received_output_revision = revision;
                    if same_connection
                        && this.tab_activated
                        && !this.tab_active
                        && super::TerminalTabIndicators::is_enabled(cx)
                    {
                        this.unread_output = true;
                    }
                }
                this.refresh_log_filter(cx);
                this.refresh_htop_hint(cx);
                cx.notify();
            }),
            cx.observe_global::<HtopHintMuted>(|this, cx| {
                if cx
                    .try_global::<HtopHintMuted>()
                    .is_some_and(|muted| muted.0)
                {
                    this.htop_hint_visible = false;
                    cx.notify();
                }
            }),
            cx.observe_global::<super::TerminalTabIndicators>(|this, cx| {
                this.received_output_revision = this.engine.read(cx).received_output_revision();
                if !super::TerminalTabIndicators::is_enabled(cx) {
                    this.unread_output = false;
                    cx.notify();
                }
            }),
            cx.observe_global::<WideTerminalSettings>(|this, cx| {
                // Keep the user's per-tab toggle. Only the grid layout changes live.
                if this.wide_scroll.is_some() {
                    cx.notify();
                }
            }),
            cx.observe_global::<TerminalInteraction>(|this, cx| {
                this.cursor_visible = true;
                cx.notify();
            }),
            // The panel hears the engine's events through the view.
            cx.subscribe_in(
                &engine,
                window,
                |_, _, event: &TerminalEvent, window, cx| {
                    if let TerminalEvent::InputRejected(error) = event {
                        window.push_notification(Notification::error(error.clone()), cx);
                    }
                    cx.emit(event.clone())
                },
            ),
            cx.on_focus(&focus_handle, window, |this, window, cx| {
                if this.focus_window != window.window_handle().window_id() {
                    return;
                }
                this.focused = true;
                this.cursor_visible = true;
                this.engine.read(cx).set_focused(true);
                cx.notify();
            }),
            cx.on_blur(&focus_handle, window, |this, window, cx| {
                if this.focus_window != window.window_handle().window_id() {
                    return;
                }
                this.focused = false;
                this.cursor_visible = false;
                this.selecting = false;
                this.engine.read(cx).set_focused(false);
                cx.notify();
            }),
            // An open find bar's placeholder, in the new language.
            cx.observe_global_in::<UiLocale>(window, |this, window, cx| {
                if let Some(find) = &this.find {
                    find.input.update(cx, |input, cx| {
                        input.set_placeholder(t!("terminal.find.placeholder"), window, cx)
                    });
                }
            }),
        ];
        let blink_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        // Every blink is a frame, which costs the processor
                        // where it draws: the cursor stays on there.
                        let blinking = this.engine.read(cx).cursor_blinking()
                            && !crate::app::software_rendering();
                        if this.focused && blinking {
                            this.cursor_visible = !this.cursor_visible;
                            cx.notify();
                        } else if this.focused && !this.cursor_visible {
                            this.cursor_visible = true;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        Self {
            engine,
            serial_service_config: None,
            serial_services: RefCell::new(None),
            serial_service_override: None,
            timestamp_target: None,
            timestamp_subscription: None,
            timestamp_marks: [None, None],
            timestamp_generation: 0,
            tab_active: false,
            tab_activated: false,
            unread_output: false,
            received_output_revision: (1, 0),
            element_id,
            label: Rc::new(label),
            focus_handle,
            focus_window: window.window_handle().window_id(),
            marked_text: String::new(),
            marked_selection: 0..0,
            viewport: None,
            ime_cursor_bounds: None,
            requested_size,
            pending_size: Rc::default(),
            held_columns: None,
            wide_scroll,
            font_size_override: None,
            selecting: false,
            edge_scroll: None,
            edge_scroll_task: None,
            command_group_task: None,
            scroll_accumulator: ScrollAccumulator::default(),
            context_menu: None,
            context_menu_subscription: None,
            menu_items: None,
            takes_dropped_files: false,
            reconnect_action: None,
            close_action: None,
            cancel_action: None,
            reconnect_pending: false,
            find: None,
            translation: None,
            translation_subscription: None,
            translation_file_task: None,
            translation_split,
            translation_split_id,
            translation_id,
            translation_generation: 0,
            offers_processes: false,
            htop_hint_visible: false,
            htop_hint_dismissed: false,
            cursor_visible: true,
            focused: false,
            hovered_link: None,
            link_tooltip: false,
            link_tooltip_task: None,
            reported_button: None,
            reported_cell: None,
            backspace: crate::host::Backspace::Delete,
            _subscriptions: subscriptions,
            _blink_task: blink_task,
        }
    }

    pub(crate) fn new_serial_assistant(
        factory: SharedTerminalTransportFactory,
        encoding: crate::host::TerminalEncoding,
        modes: super::SerialDataModes,
        timestamps: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_connection(
            "serial-assistant-terminal",
            |_| t!("serial.assistant.title"),
            factory,
            super::session_io::TerminalOptions {
                serial: Some(("serial-assistant".into(), modes)),
                encoding,
                timestamps,
                ..Default::default()
            },
            window,
            cx,
        )
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus_handle, cx);
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn has_unread_output(&self) -> bool {
        self.unread_output
    }

    pub(crate) fn set_tab_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.tab_active == active && (!active || !self.unread_output) {
            return;
        }
        self.tab_active = active;
        self.received_output_revision = self.engine.read(cx).received_output_revision();
        if active {
            self.tab_activated |= self.engine.read(cx).lifecycle() == &TerminalLifecycle::Running;
            self.unread_output = false;
        }
        cx.notify();
    }

    pub(crate) fn observe_detached_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        self.attach_window(window, cx);
        vec![
            cx.on_focus(&self.focus_handle, window, |this, window, cx| {
                if this.focus_window != window.window_handle().window_id() {
                    return;
                }
                this.focused = true;
                this.cursor_visible = true;
                this.engine.read(cx).set_focused(true);
                cx.notify();
            }),
            cx.on_blur(&self.focus_handle, window, |this, window, cx| {
                if this.focus_window != window.window_handle().window_id() {
                    return;
                }
                this.focused = false;
                this.selecting = false;
                this.engine.read(cx).set_focused(false);
                cx.notify();
            }),
        ]
    }

    pub(crate) fn attach_window(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.focus_window = window.window_handle().window_id();
        self.focused = self.focus_handle.is_focused(window);
        self.cursor_visible = true;
        cx.notify();
    }

    /// What Enter and Space do once the connection has ended: reconnect,
    /// and close the tab. Only remote panels opt in, with their own
    /// terminal-scoped actions.
    pub(super) fn set_ended_actions(
        &mut self,
        reconnect: impl Action,
        close: impl Action,
        cx: &mut Context<Self>,
    ) {
        self.reconnect_action = Some(Box::new(reconnect));
        self.close_action = Some(Box::new(close));
        self.engine
            .update(cx, |engine, _| engine.enable_reconnect_on_enter());
    }

    pub(super) fn clear_ended_actions(&mut self, cx: &mut Context<Self>) {
        self.reconnect_action = None;
        self.close_action = None;
        self.engine
            .update(cx, |engine, _| engine.disable_reconnect_on_enter());
    }

    pub(super) fn set_cancel_action(&mut self, cancel: impl Action) {
        self.cancel_action = Some(Box::new(cancel));
    }

    pub(crate) fn resume_command_prompt(&self, output: Vec<u8>, cx: &App) {
        self.engine.read(cx).resume_command_prompt(output);
    }

    pub(crate) fn output_for_command_resume(&self, cx: &App) -> (Option<Vec<u8>>, bool) {
        self.engine.read(cx).output_for_command_resume()
    }

    pub fn restart(&mut self, cx: &mut Context<Self>) {
        self.reset_interaction();
        self.engine.update(cx, |engine, cx| engine.restart(cx));
    }

    pub fn restart_with_factory(
        &mut self,
        factory: SharedTerminalTransportFactory,
        cx: &mut Context<Self>,
    ) {
        self.reset_interaction();
        self.engine
            .update(cx, |engine, cx| engine.restart_with_factory(factory, cx));
    }

    /// Connect again with `factory`, what the terminal shows kept (issue
    /// #162); see [`TerminalEngine::reconnect_with_factory`].
    pub fn reconnect_with_factory(
        &mut self,
        factory: SharedTerminalTransportFactory,
        cx: &mut Context<Self>,
    ) {
        self.reset_interaction();
        self.engine
            .update(cx, |engine, cx| engine.reconnect_with_factory(factory, cx));
    }

    pub(super) fn set_reconnect_factory(
        &mut self,
        resolve: impl Fn(&App) -> Option<SharedTerminalTransportFactory> + 'static,
        cx: &mut Context<Self>,
    ) {
        self.engine
            .update(cx, |engine, _| engine.set_reconnect_factory(resolve));
    }

    pub fn reply_to_prompt(&self, request_id: u64, reply: ConnectionPromptReply, cx: &App) {
        self.engine.read(cx).reply_to_prompt(request_id, reply);
    }

    pub fn send_break(&self, cx: &App) {
        self.engine.read(cx).send_break();
    }

    pub(super) fn send_hex(&self, text: &str, cx: &App) -> Result<(), SharedString> {
        self.engine.read(cx).send_hex(text)
    }

    pub fn serial_modes(&self, cx: &App) -> super::SerialDataModes {
        self.engine.read(cx).serial_modes()
    }

    pub(crate) fn serial_tool_encoding(&self, cx: &App) -> crate::host::TerminalEncoding {
        self.engine.read(cx).serial_tool_encoding()
    }

    pub(crate) fn command_group_status(&self, cx: &App) -> super::CommandGroupStatus {
        self.engine.read(cx).command_group_status()
    }

    pub(crate) fn start_command_group(
        &mut self,
        name: String,
        steps: Vec<crate::host::SnippetStep>,
        cx: &mut Context<Self>,
    ) -> Result<(), SharedString> {
        self.engine.read(cx).start_command_group(name, steps)?;
        let generation = self.generation(cx);
        self.command_group_task = Some(cx.spawn(async move |this, cx| {
            let mut previous = super::CommandGroupStatus::Idle;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let Ok(Some(status)) = this.update(cx, |view, cx| {
                    if view.generation(cx) != generation {
                        return None;
                    }
                    let status = view.engine.read(cx).poll_command_group();
                    if status != previous {
                        cx.notify();
                    }
                    Some(status)
                }) else {
                    break;
                };
                if !status.is_active() {
                    break;
                }
                previous = status;
            }
        }));
        cx.notify();
        Ok(())
    }

    pub(crate) fn stop_command_group(&mut self, cx: &mut Context<Self>) {
        self.engine.read(cx).stop_command_group();
        self.command_group_task = None;
        cx.notify();
    }

    pub(crate) fn serial_tool_snapshot(&self, cx: &App) -> super::serial_tools::SerialToolSnapshot {
        self.engine.read(cx).serial_tool_snapshot()
    }

    pub(crate) fn serial_isp_active(&self, cx: &App) -> bool {
        self.engine.read(cx).serial_isp_active()
    }

    pub(crate) fn start_serial_isp(
        &mut self,
        request: crate::serial::isp::IspRequest,
        cx: &mut Context<Self>,
    ) -> Result<(), SharedString> {
        let result = self.engine.read(cx).start_serial_isp(request);
        cx.notify();
        result
    }

    pub(crate) fn serial_diagnostics(&self, cx: &App) -> Option<crate::serial::SerialDiagnostics> {
        self.engine.read(cx).serial_diagnostics()
    }

    pub(crate) fn serial_tool_capture(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.engine.read(cx).serial_tool_capture(enabled);
        cx.notify();
    }

    pub(crate) fn serial_tool_clear(&mut self, cx: &mut Context<Self>) {
        self.engine.read(cx).serial_tool_clear();
        cx.notify();
    }

    pub(crate) fn serial_tool_message(
        &self,
        text: &str,
        hex: bool,
        ending: crate::serial::SerialLineEnding,
        crc: bool,
        cx: &App,
    ) -> Result<Vec<u8>, SharedString> {
        let engine = self.engine.read(cx);
        Ok(crate::serial::prepare_message(
            engine.serial_tool_encode(text, hex)?,
            ending,
            crc,
        ))
    }

    pub(crate) fn serial_tool_send_bytes(
        &self,
        bytes: Vec<u8>,
        cx: &App,
    ) -> Result<(), SharedString> {
        self.engine.read(cx).serial_tool_send(bytes)
    }

    pub(crate) fn serial_tool_send_checked(
        &self,
        bytes: Vec<u8>,
        cx: &App,
    ) -> Result<std::sync::mpsc::Receiver<Result<(), String>>, SharedString> {
        self.engine.read(cx).serial_tool_send_checked(bytes)
    }

    pub(crate) fn serial_exchange(
        &self,
        bytes: Option<Vec<u8>>,
        expect: SerialExpect,
        idle_gap: Duration,
        timeout: Duration,
        cancelled: Arc<AtomicBool>,
        cx: &App,
    ) -> Result<mpsc::Receiver<Result<SerialExchangeOutcome, String>>, SharedString> {
        self.engine
            .read(cx)
            .serial_exchange(bytes, expect, idle_gap, timeout, cancelled)
    }

    pub(crate) fn serial_tool_rule(
        &mut self,
        rule: Option<(&str, &str, bool)>,
        cx: &mut Context<Self>,
    ) -> Result<(), SharedString> {
        let engine = self.engine.read(cx);
        let rule = rule
            .map(|(pattern, reply, hex)| {
                Ok::<_, SharedString>((
                    engine.serial_tool_encode(pattern, hex)?,
                    engine.serial_tool_encode(reply, hex)?,
                ))
            })
            .transpose()?;
        engine.serial_tool_rule(rule)?;
        cx.notify();
        Ok(())
    }

    pub(crate) fn serial_tool_baud(
        &self,
        baud: u32,
        cx: &App,
    ) -> Result<std::sync::mpsc::Receiver<Result<(), String>>, SharedString> {
        self.engine.read(cx).serial_tool_baud(baud)
    }

    pub(crate) fn set_serial_modes(&self, modes: super::SerialDataModes, cx: &mut Context<Self>) {
        self.engine.read(cx).set_serial_modes(modes);
        cx.notify();
    }

    pub(super) fn set_recording(
        &self,
        recording: super::session_io::Recording,
        cx: &mut Context<Self>,
    ) {
        self.engine.read(cx).set_recording(recording);
        cx.notify();
    }

    pub fn stop_recording(&self, cx: &mut Context<Self>) {
        self.engine.read(cx).stop_recording();
        cx.notify();
    }

    pub(super) fn take_recording(&self, cx: &App) -> Option<super::session_io::Recording> {
        self.engine.read(cx).take_recording()
    }

    pub fn is_recording(&self, cx: &App) -> bool {
        self.engine.read(cx).is_recording()
    }

    pub(super) fn recording_path(&self, cx: &App) -> Option<PathBuf> {
        self.engine.read(cx).recording_path()
    }

    pub(super) fn set_reconnect_settings(
        &self,
        settings: super::TerminalConnectionSettings,
        cx: &mut Context<Self>,
    ) {
        self.engine
            .update(cx, |engine, cx| engine.set_reconnect_settings(settings, cx));
    }

    /// Forget everything in progress on the screen that is going away: IME
    /// composition, a selection drag, the context menu and the find bar.
    fn reset_interaction(&mut self) {
        self.reconnect_pending = false;
        self.marked_text.clear();
        self.marked_selection = 0..0;
        self.ime_cursor_bounds = None;
        self.selecting = false;
        self.scroll_accumulator.reset();
        self.context_menu = None;
        self.context_menu_subscription = None;
        self.find = None;
        self.cursor_visible = true;
        self.hovered_link = None;
        self.link_tooltip = false;
        self.link_tooltip_task = None;
        self.reported_button = None;
        self.reported_cell = None;
    }

    pub fn shutdown(&mut self, cx: &mut Context<Self>) {
        self.clear_serial_services();
        self.reset_interaction();
        self.engine.update(cx, |engine, cx| engine.shutdown(cx));
    }

    pub fn stop(&mut self, message: &str, cx: &mut Context<Self>) {
        self.clear_serial_services();
        self.engine
            .update(cx, |engine, cx| engine.stop(message, cx));
    }

    pub fn status(&self, cx: &App) -> TerminalStatus {
        let status = self.engine.read(cx).status();
        if self.wide_scroll.is_some()
            && let Some(viewport) = self.viewport
        {
            status.with_wide_viewport(viewport.visible_columns())
        } else {
            status
        }
    }

    pub(super) fn presentation(&self, cx: &App) -> TerminalPresentation {
        TerminalPresentation {
            serial_progress: self.serial_progress(cx),
            status: self.status(cx),
            generation: self.generation(cx),
            title: self.title(cx),
            unread_output: self.unread_output,
            latency: self.latency(cx),
            recording: self.recording_path(cx),
            modes: self.serial_modes(cx),
            command_group: self.command_group_status(cx),
        }
    }

    pub fn lifecycle(&self, cx: &App) -> TerminalLifecycle {
        self.engine.read(cx).lifecycle().clone()
    }

    pub fn title(&self, cx: &App) -> Option<String> {
        self.engine.read(cx).title().map(str::to_owned)
    }

    /// The last lines of output, to draw again when the terminal next
    /// opens; `None` while a full-screen program has the screen.
    pub fn kept_output(&self, cx: &App) -> Option<Vec<u8>> {
        self.engine.read(cx).kept_output()
    }

    pub fn latency(&self, cx: &App) -> Option<Latency> {
        self.engine.read(cx).latency()
    }

    /// Which connection the terminal is on: counts up with every reconnect.
    pub fn generation(&self, cx: &App) -> u64 {
        self.engine.read(cx).generation()
    }

    pub(crate) fn matches_generation(&self, expected: Option<u64>, cx: &App) -> bool {
        expected == Some(self.generation(cx))
    }

    /// The folder the shell last reported on this connection, if it has.
    pub fn directory(&self, cx: &App) -> Option<super::ReportedDirectory> {
        self.engine.read(cx).directory().cloned()
    }

    /// Where channels beside the shell open: this terminal's connection,
    /// whichever one it is on at the time.
    pub fn channels(&self, cx: &App) -> super::TerminalChannels {
        self.engine.read(cx).channels()
    }

    /// Run `command` beside the shell, on this terminal's own connection;
    /// see [`super::ExecRequest`]. `None` while the shell is not running.
    pub fn exec(
        &self,
        command: String,
        cx: &App,
    ) -> Option<std::sync::mpsc::Receiver<super::ExecResult>> {
        if let Some(service) = self.shared_serial_services(cx) {
            return Some(service.execute(self.serial_service_sender(cx), command));
        }
        self.engine.read(cx).exec(command)
    }

    pub fn monitor(
        &self,
        command: String,
        cx: &App,
    ) -> Option<std::sync::mpsc::Receiver<super::ExecResult>> {
        if let Some(service) = self.shared_serial_services(cx) {
            return Some(service.execute_with_serial(
                self.serial_service_sender(cx),
                command,
                None,
            ));
        }
        self.engine.read(cx).monitor(command)
    }

    pub(crate) fn configure_serial_services(
        &mut self,
        connector: std::sync::Arc<dyn crate::monitor::MonitorConnector>,
        settings: crate::host::MonitorSettings,
        candidates: Vec<(String, crate::host::HostLogin)>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.serial_service_config.as_ref().is_none_or(|current| {
            current.settings != settings
                || current.candidates != candidates
                || !std::sync::Arc::ptr_eq(&current.connector, &connector)
        });
        self.serial_service_config = Some(SerialServiceConfig {
            connector,
            settings,
            candidates,
        });
        if changed {
            self.clear_serial_services();
            self.serial_service_override = None;
            cx.notify();
        }
    }

    fn clear_serial_services(&self) {
        if let Some((_, service)) = self.serial_services.borrow_mut().take() {
            service.cancel();
        }
    }

    fn shared_serial_services(
        &self,
        cx: &App,
    ) -> Option<std::sync::Arc<crate::monitor::SerialServices>> {
        let config = self.serial_service_config.as_ref()?;
        if self.lifecycle(cx) != super::TerminalLifecycle::Running {
            return None;
        }
        let generation = self.generation(cx);
        let mut current = self.serial_services.borrow_mut();
        if current.as_ref().is_none_or(|(on, _)| *on != generation) {
            if let Some((_, previous)) = current.take() {
                previous.cancel();
            }
            let mut settings = config.settings.clone();
            if let Some(channel) = self.serial_service_override {
                settings.channel = channel;
            }
            *current = Some((
                generation,
                crate::monitor::SerialServices::new(
                    config.connector.clone(),
                    settings,
                    config.candidates.clone(),
                ),
            ));
        }
        current.as_ref().map(|(_, service)| service.clone())
    }

    fn serial_service_sender(
        &self,
        cx: &App,
    ) -> Option<std::sync::mpsc::Sender<super::TerminalTransportCommand>> {
        self.engine
            .read(cx)
            .serial_query_allowed()
            .then(|| self.channels(cx).command_sender())
            .flatten()
    }

    pub(crate) fn has_serial_services(&self) -> bool {
        self.serial_service_config.is_some()
    }

    pub(crate) fn serial_input_revision(&self, cx: &App) -> u64 {
        self.engine.read(cx).input_revision()
    }

    pub(crate) fn serial_progress(&self, cx: &App) -> Option<String> {
        self.engine.read(cx).serial_progress()
    }

    pub(crate) fn cancel_serial_transfer(&self, cx: &App) {
        self.engine.read(cx).cancel_serial_transfer();
    }

    pub(crate) fn serial_drop_ready(&self, cx: &App) -> bool {
        let engine = self.engine.read(cx);
        engine.serial_query_allowed() && !engine.serial_isp_active()
    }

    pub(crate) fn serial_board_probe(
        &self,
        full: bool,
        background: bool,
        cx: &App,
    ) -> Option<std::sync::mpsc::Receiver<super::ExecResult>> {
        let engine = self.engine.read(cx);
        if !self.serial_drop_ready(cx) {
            return None;
        }
        let command = crate::serial::files::board_command(full);
        if background {
            engine.monitor(command)
        } else {
            engine.exec(command)
        }
    }

    pub(crate) fn serial_service_channel(&self) -> crate::host::MonitorChannel {
        self.serial_service_override
            .or_else(|| {
                self.serial_service_config
                    .as_ref()
                    .map(|config| config.settings.channel)
            })
            .unwrap_or_default()
    }

    pub(crate) fn serial_service_label(&self, cx: &App) -> String {
        self.serial_services
            .borrow()
            .as_ref()
            .filter(|(on, _)| *on == self.generation(cx))
            .map(|(_, service)| service.status().label)
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| t!("monitor.route.not_selected").to_string())
    }

    pub(crate) fn serial_service_problem(&self, cx: &App) -> Option<(String, String)> {
        self.serial_services
            .borrow()
            .as_ref()
            .filter(|(on, _)| *on == self.generation(cx))?
            .1
            .status()
            .problem()
    }

    pub(crate) fn reset_serial_service_retry(&self, cx: &App) {
        if let Some(service) = self.shared_serial_services(cx) {
            service.retry_now();
        }
    }

    pub(crate) fn retry_serial_services(&self, cx: &App) {
        if let Some(service) = self.shared_serial_services(cx) {
            let failed = service.status().problem().is_some();
            service.retry_now();
            if failed {
                // Some tools stop polling after loading. Wake recovery with a
                // harmless read as well as clearing the delay.
                let _ = service.execute_with_serial(
                    self.serial_service_sender(cx),
                    ":".to_string(),
                    None,
                );
            }
        }
    }

    pub(crate) fn serial_service_link(
        &self,
        cx: &App,
    ) -> Option<Box<dyn crate::monitor::MonitorLink>> {
        Some(
            self.shared_serial_services(cx)?
                .monitor_link(self.serial_service_sender(cx)),
        )
    }

    pub(crate) fn serial_service_monitor(
        &self,
        command: String,
        serial_command: String,
        cx: &App,
    ) -> Option<std::sync::mpsc::Receiver<super::ExecResult>> {
        Some(self.shared_serial_services(cx)?.execute_with_serial(
            self.serial_service_sender(cx),
            command,
            Some(serial_command),
        ))
    }

    pub(crate) fn serial_service_adb(&self, cx: &App) -> Option<crate::adb::AdbConnection> {
        self.serial_services
            .borrow()
            .as_ref()
            .filter(|(on, _)| *on == self.generation(cx))?
            .1
            .status()
            .adb
    }

    pub(crate) fn serial_service_boot(&self, cx: &App) -> Option<String> {
        self.serial_services
            .borrow()
            .as_ref()
            .filter(|(on, _)| *on == self.generation(cx))?
            .1
            .boot_id()
    }

    pub(crate) fn serial_service_ssh(&self, cx: &App) -> Option<crate::host::HostLogin> {
        self.serial_services
            .borrow()
            .as_ref()
            .filter(|(on, _)| *on == self.generation(cx))?
            .1
            .status()
            .ssh
    }

    pub(crate) fn adopt_serial_adb(&self, device: crate::adb::AdbConnection, cx: &App) {
        if let Some(service) = self.shared_serial_services(cx) {
            service.adopt_adb(device);
        }
    }

    pub(crate) fn adopt_serial_ssh(&self, id: String, login: crate::host::HostLogin, cx: &App) {
        if let Some(service) = self.shared_serial_services(cx) {
            service.adopt_ssh(id, login);
        }
    }

    pub(crate) fn select_serial_service(
        &mut self,
        channel: crate::host::MonitorChannel,
        cx: &mut Context<Self>,
    ) {
        let adb = (channel == crate::host::MonitorChannel::Adb)
            .then(|| self.serial_service_adb(cx))
            .flatten();
        self.serial_service_override = Some(channel);
        self.clear_serial_services();
        if let Some(device) = adb {
            self.adopt_serial_adb(device, cx);
        }
        let _ = self.exec(":".to_string(), cx);
        cx.notify();
    }

    pub(crate) fn select_serial_adb(
        &mut self,
        device: crate::adb::AdbConnection,
        cx: &mut Context<Self>,
    ) {
        self.serial_service_override = Some(crate::host::MonitorChannel::Adb);
        self.clear_serial_services();
        self.adopt_serial_adb(device, cx);
        cx.notify();
    }

    /// Take up an `exec --terminal` run; see [`TerminalEngine::run_command`].
    pub fn run_command(&self, run: super::RunHandle, cx: &App) -> Result<(), super::RunFailure> {
        self.engine.read(cx).run_command(run)
    }

    pub fn serial_transfer(
        &self,
        command: String,
        cx: &App,
    ) -> Option<std::sync::mpsc::Receiver<super::ExecResult>> {
        self.engine.read(cx).serial_transfer(command)
    }

    /// The last `lines` rows of output, as plain text, for the AI
    /// assistant: history and screen, not just what is in view.
    pub fn recent_text(&self, lines: usize, cx: &App) -> crate::terminal::TerminalText {
        self.engine.read(cx).recent_text(lines)
    }

    pub fn screen_text(&self, cx: &App) -> String {
        self.engine
            .read(cx)
            .display_snapshot(TerminalInteraction::current(cx).hide_ai_citations)
            .visible_text()
    }

    /// The translated side of this terminal's split, if it is open.
    pub fn has_terminal_translation(&self) -> bool {
        self.translation.is_some()
    }

    /// The translated text, for tests and for callers that need what the
    /// split shows without reading the rendered tree.
    pub fn terminal_translation_text(&self, cx: &App) -> Option<String> {
        self.translation
            .as_ref()
            .map(|translation| translation.read(cx).text())
    }

    /// The stable element ID of the split's translation side.
    pub fn terminal_translation_element_id(&self) -> ElementId {
        ElementId::from((
            ElementId::from("terminal-translation"),
            self.translation_id.clone(),
        ))
    }

    /// Translate the current screen or recent output beside the terminal.
    /// A full-screen editor's file is read back over the terminal's own
    /// connection when possible, so `vi` shows the whole document rather
    /// than only the rows on screen.
    pub fn show_terminal_translation(
        &mut self,
        settings: TranslationSettings,
        translator: std::sync::Arc<dyn Translator>,
        credentials: SharedCredentialStore,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let captured = self.engine.read(cx).recent_text(TRANSLATION_SCREEN_LINES);
        let can_read_file = settings.provider != crate::translation::Provider::YoudaoDictionary;
        self.close_terminal_translation(cx);
        let translation_id = self.translation_id.clone();
        let translation = cx.new(|_| {
            TerminalTranslationView::new(translation_id, settings, translator, credentials, window)
        });
        let subscription = cx.subscribe_in(
            &translation,
            window,
            |_this, _, event: &TerminalTranslationEvent, window, cx| {
                if matches!(event, TerminalTranslationEvent::Closed) {
                    cx.defer_in(window, |this, window, cx| {
                        this.close_terminal_translation(cx);
                        window.focus(&this.focus_handle, cx);
                    });
                }
            },
        );
        self.translation = Some(translation.clone());
        self.translation_subscription = Some(subscription);

        if captured.text.trim().is_empty() {
            translation.update(cx, |translation, cx| {
                translation.begin(
                    String::new(),
                    crate::translation::TerminalTranslationSource::Screen,
                    window,
                    cx,
                )
            });
            return;
        }

        let file = (captured.full_screen && can_read_file)
            .then(|| super::vi_file::vi_file_name(&captured.text))
            .flatten();
        if let Some(name) = file {
            let directory = self.directory(cx);
            if let Some(command) = super::vi_file::vi_file_command(&name, directory.as_ref())
                && let Some(reply) = self.exec(command, cx)
            {
                translation.update(cx, |translation, cx| {
                    translation.reading_file(name.clone(), cx)
                });
                let generation = self.translation_generation;
                let screen = captured.text.clone();
                let pane = translation.downgrade();
                self.translation_file_task = Some(cx.spawn_in(window, async move |this, cx| {
                    let answer = super::exec_answer(reply, cx).await;
                    let file_text = answer
                        .and_then(|result| result.ok())
                        .filter(|text| !text.trim().is_empty());
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.translation_generation != generation {
                            return;
                        }
                        let Some(pane) = pane.upgrade() else {
                            return;
                        };
                        if let Some(text) = file_text {
                            pane.update(cx, |pane, cx| {
                                pane.begin(
                                    text,
                                    crate::translation::TerminalTranslationSource::File {
                                        name: name.clone().into(),
                                    },
                                    window,
                                    cx,
                                )
                            });
                        } else {
                            pane.update(cx, |pane, cx| {
                                pane.begin(
                                    screen.clone(),
                                    crate::translation::TerminalTranslationSource::ScreenAfterFile,
                                    window,
                                    cx,
                                )
                            });
                        }
                    });
                }));
                return;
            }
        }

        let source = if captured.full_screen {
            crate::translation::TerminalTranslationSource::Screen
        } else {
            crate::translation::TerminalTranslationSource::History
        };
        translation.update(cx, |translation, cx| {
            translation.begin(captured.text, source, window, cx)
        });
    }

    fn close_terminal_translation(&mut self, cx: &mut Context<Self>) {
        self.translation_generation = self.translation_generation.wrapping_add(1);
        self.translation = None;
        self.translation_subscription.take();
        self.translation_file_task = None;
        cx.notify();
    }

    pub(crate) fn set_connection_encoding(
        &self,
        encoding: crate::host::TerminalEncoding,
        cx: &mut Context<Self>,
    ) {
        self.engine
            .update(cx, |engine, _| engine.set_connection_encoding(encoding));
    }

    /// Copy what is selected, and say whether anything was.
    pub fn copy_selection(&self, cx: &mut App) -> bool {
        let Some(text) = self
            .engine
            .read(cx)
            .selection_text()
            .filter(|text| !text.is_empty())
        else {
            return false;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }

    /// What is selected, without changing the clipboard.
    pub fn selection_text(&self, cx: &App) -> Option<String> {
        self.engine
            .read(cx)
            .selection_text()
            .filter(|text| !text.is_empty())
    }

    /// Select all the text, the scrollback with it. With 选中复制 on, it
    /// goes to the clipboard, as what the mouse selects does.
    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.selecting = false;
        self.engine.update(cx, |engine, cx| engine.select_all(cx));
        if TerminalInteraction::current(cx).copy_on_select {
            self.copy_selection(cx);
        }
    }

    pub fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if !self.engine.read(cx).lifecycle().accepts_input() {
            return;
        }
        let Some(input) = cx.read_from_clipboard().as_ref().and_then(pasted) else {
            return;
        };
        self.send_input(input, cx);
    }

    /// Put `command` on the shell's input line, with `replace` in place of
    /// what is typed there, and with `run` run it; see
    /// [`TerminalEngine::enter_command`].
    pub fn enter_command(
        &mut self,
        command: &str,
        run: bool,
        replace: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), SharedString> {
        self.engine.read(cx).enter_command(command, run, replace)?;
        self.selecting = false;
        self.scroll_accumulator.reset();
        self.cursor_visible = true;
        cx.notify();
        Ok(())
    }

    /// Have the Backspace key send what `backspace` says, as the host does.
    pub fn set_backspace(&mut self, backspace: crate::host::Backspace) {
        self.backspace = backspace;
    }

    /// Add the owner's items to the terminal's own in the context menu.
    pub fn set_menu_items(&mut self, items: TerminalMenuItems) {
        self.menu_items = Some(items);
    }

    /// Tell of files dropped on the terminal ([`TerminalEvent::FilesDropped`]),
    /// which a remote terminal uploads with ZMODEM, instead of pasting their
    /// paths as a local terminal does.
    pub fn take_dropped_files(&mut self) {
        self.takes_dropped_files = true;
    }

    /// Files dropped on the terminal: told of, or their paths pasted as
    /// the shell reads them, as Terminal.app and Windows Terminal do (issue
    /// #181). The terminal takes the focus, so typing goes on there.
    fn drop_files(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        self.drop_external_paths(paths.paths(), window, cx);
    }

    pub fn drop_external_paths(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.takes_dropped_files {
            cx.emit(TerminalEvent::FilesDropped(paths.to_vec()));
            return;
        }
        if paths.is_empty() {
            return;
        }
        window.focus(&self.focus_handle, cx);
        self.send_input(TerminalInput::Paste(dropped_paths(paths)), cx);
    }

    /// See [`TerminalEngine::zmodem_reply`].
    pub fn zmodem_reply(&self, reply: ZmodemReply, cx: &App) {
        self.engine.read(cx).zmodem_reply(reply);
    }

    /// See [`TerminalEngine::upload_dropped`].
    pub fn upload_dropped(
        &mut self,
        files: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Result<(), SharedString> {
        self.engine.read(cx).upload_dropped(files)?;
        self.selecting = false;
        self.scroll_accumulator.reset();
        self.cursor_visible = true;
        cx.notify();
        Ok(())
    }

    /// Clear the screen and the scrollback, keeping the prompt line.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.selecting = false;
        self.scroll_accumulator.reset();
        self.engine
            .update(cx, |engine, cx| engine.clear_keeping_prompt(cx));
    }

    /// A page of the scrollback, as the wheel scrolls it (issue #148).
    /// False in a full-screen program, which has none: the key is its.
    pub fn scroll_page(&mut self, up: bool, cx: &mut Context<Self>) -> bool {
        if self.engine.read(cx).mode().contains(TermMode::ALT_SCREEN) {
            return false;
        }
        // The text under the pointer moves on.
        self.hover_link(None, cx);
        self.engine
            .update(cx, |engine, cx| engine.scroll_page(up, cx));
        true
    }

    /// Open the find bar and put the cursor in it. An open bar selects its
    /// query again. A selection, when there is one, becomes the query.
    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selection = self
            .engine
            .read(cx)
            .selection_text()
            .filter(|text| !text.is_empty() && !text.contains('\n'));
        let input = match &self.find {
            Some(find) => find.input.clone(),
            None => {
                let input = cx.new(|cx| {
                    InputState::new(window, cx).placeholder(t!("terminal.find.placeholder"))
                });
                let subscription = cx.subscribe_in(
                    &input,
                    window,
                    |this, _, event: &InputEvent, _, cx| match event {
                        InputEvent::Change => this.schedule_find(cx),
                        InputEvent::PressEnter { shift, .. } => {
                            let direction = if *shift {
                                SearchDirection::Up
                            } else {
                                SearchDirection::Down
                            };
                            this.step_find(direction, cx);
                        }
                        _ => {}
                    },
                );
                self.find = Some(FindBar {
                    input: input.clone(),
                    pending: None,
                    options: SearchOptions::default(),
                    matching_lines: false,
                    paused: false,
                    results: Rc::default(),
                    selected: None,
                    scroll: UniformListScrollHandle::default(),
                    focus: cx.focus_handle(),
                    filter_task: None,
                    revision: 0,
                    source_revision: self.engine.read(cx).output_revision(),
                    filtered_output: None,
                    _subscription: subscription,
                });
                input
            }
        };
        if let Some(query) = selection {
            input.update(cx, |input, cx| input.set_value(query, window, cx));
            self.run_find(cx);
        }
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        cx.notify();
    }

    /// Whether its find bar is open.
    pub fn is_finding(&self) -> bool {
        self.find.is_some()
    }

    /// Focus the next match up or down. A query still being typed is searched
    /// first, and that search picks the match to focus.
    pub fn step_find(&mut self, direction: SearchDirection, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        if find.pending.take().is_some() {
            self.run_find(cx);
            return;
        }
        if find.matching_lines {
            let count = find.results.lines.len();
            if count == 0 {
                return;
            }
            let selected = match (find.selected, direction) {
                (Some(selected), SearchDirection::Down) => (selected + 1) % count,
                (Some(selected), SearchDirection::Up) => (selected + count - 1) % count,
                (None, SearchDirection::Down) => 0,
                (None, SearchDirection::Up) => count - 1,
            };
            find.selected = Some(selected);
            find.scroll
                .scroll_to_item(selected, ScrollStrategy::Nearest);
            cx.notify();
            return;
        }
        self.engine
            .update(cx, |engine, cx| engine.step_search(direction, cx));
    }

    /// Close the find bar, drop its highlights and hand the keyboard back to
    /// the terminal.
    pub fn dismiss_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.take().is_none() {
            return;
        }
        self.engine.update(cx, |engine, cx| engine.clear_search(cx));
        self.focus(window, cx);
        cx.notify();
    }

    fn schedule_find(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        find.revision = find.revision.wrapping_add(1);
        find.filter_task = None;
        find.results = Rc::default();
        find.selected = None;
        find.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FIND_DEBOUNCE).await;
            _ = this.update(cx, |this, cx| this.run_find(cx));
        }));
        if find.matching_lines {
            cx.notify();
        }
    }

    fn run_find(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        find.pending = None;
        find.filtered_output = None;
        let query = find.input.read(cx).value();
        let options = find.options;
        self.engine.update(cx, |engine, cx| {
            engine.search_with_options(&query, options, cx)
        });
        self.start_log_filter(cx);
        cx.notify();
    }

    pub fn toggle_find_option(
        &mut self,
        option: TerminalFindOption,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(find) = &mut self.find else {
            return;
        };
        match option {
            TerminalFindOption::Regex => find.options.regex = !find.options.regex,
            TerminalFindOption::CaseSensitive => {
                find.options.case_sensitive = !find.options.case_sensitive
            }
            TerminalFindOption::MatchingLines => find.matching_lines = !find.matching_lines,
            TerminalFindOption::Pause => find.paused = !find.paused,
        }
        find.revision = find.revision.wrapping_add(1);
        find.filter_task = None;
        find.pending = None;
        find.input.update(cx, |input, cx| input.focus(window, cx));
        if option == TerminalFindOption::Pause && find.paused {
            cx.notify();
            return;
        }
        self.run_find(cx);
    }

    pub fn copy_find_results(&self, cx: &mut App) {
        if let Some(find) = self
            .find
            .as_ref()
            .filter(|find| find.matching_lines && !find.results.lines.is_empty())
        {
            cx.write_to_clipboard(ClipboardItem::new_string(find.results.text()));
        }
    }

    fn refresh_log_filter(&mut self, cx: &mut Context<Self>) {
        let wanted = self.find.as_ref().is_some_and(|find| {
            find.matching_lines
                && !find.paused
                && find.pending.is_none()
                && find.filter_task.is_none()
                && find.source_revision != self.engine.read(cx).output_revision()
        });
        if wanted {
            self.start_log_filter(cx);
        }
    }

    fn start_log_filter(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        find.source_revision = self.engine.read(cx).output_revision();
        if !find.matching_lines || find.filter_task.is_some() {
            return;
        }
        let query = find.input.read(cx).value().to_string();
        if query.is_empty() || self.engine.read(cx).search_error().is_some() {
            find.results = Rc::default();
            find.selected = None;
            return;
        }
        let source = self.engine.read(cx).log_source();
        let output = self.received_output_revision;
        let options = find.options;
        let revision = find.revision;
        find.filter_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let result = cx
                .background_spawn(async move { source.filter(&query, options) })
                .await;
            _ = this.update(cx, |this, cx| {
                let Some(find) = &mut this.find else {
                    return;
                };
                if find.revision != revision {
                    return;
                }
                let selected_text = find.selected.and_then(|selected| {
                    find.results
                        .lines
                        .get(selected)
                        .map(|line| (selected, line.text.clone()))
                });
                find.selected = selected_text
                    .and_then(|(selected, text)| {
                        if result
                            .lines
                            .get(selected)
                            .is_some_and(|line| line.text == text)
                        {
                            Some(selected)
                        } else {
                            result.lines.iter().position(|line| line.text == text)
                        }
                    })
                    .or_else(|| (!result.lines.is_empty()).then_some(0));
                find.results = Rc::new(result);
                // Reflow also triggers a new filter pass, without receiving new output.
                if find.filtered_output.replace(output) != Some(output)
                    && this.engine.read(cx).output_follows()
                    && !find.results.lines.is_empty()
                {
                    find.scroll
                        .scroll_to_item(find.results.lines.len() - 1, ScrollStrategy::Bottom);
                }
                find.filter_task = None;
                cx.notify();
                this.refresh_log_filter(cx);
            });
        }));
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_handle.is_focused(window)
            && matches!(self.lifecycle(cx), TerminalLifecycle::Starting)
            && event.keystroke.modifiers.control
            && event.keystroke.key == "c"
            && let Some(cancel) = self.cancel_action.as_ref()
        {
            window.dispatch_action(cancel.boxed_clone(), cx);
            cx.stop_propagation();
            return;
        }
        let ended_action = match ended_key(event, &self.lifecycle(cx)) {
            Some(EndedKey::Reconnect) => self.reconnect_action.as_ref(),
            Some(EndedKey::Close) => self.close_action.as_ref(),
            None => None,
        };
        if self.focus_handle.is_focused(window)
            && !self.reconnect_pending
            && let Some(action) = ended_action
        {
            // Dispatch is deferred. Latch immediately so queued key events cannot
            // restart this connection twice before its lifecycle becomes Starting.
            self.reconnect_pending = true;
            window.dispatch_action(action.boxed_clone(), cx);
            cx.stop_propagation();
            return;
        }
        if self.send_input(TerminalInput::Key(event.keystroke.clone()), cx) {
            cx.stop_propagation();
        }
    }

    /// The columns the terminal last laid out, for the sidebar's
    /// compatibility hold and for tests.
    pub fn requested_columns(&self) -> usize {
        self.requested_size.columns()
    }

    pub(crate) fn toggle_wide_mode(&mut self, cx: &mut Context<Self>) {
        self.wide_scroll = self.wide_scroll.is_none().then(WideScrollHandle::default);
        self.hover_link(None, cx);
        self.scroll_accumulator.reset();
        cx.notify();
    }

    fn reveal_cursor(&self) {
        if let (Some(scroll), Some(viewport)) = (&self.wide_scroll, self.viewport) {
            scroll.reveal(viewport.cursor_bounds);
        }
    }

    pub(crate) fn scroll_columns(&mut self, columns: i32, cx: &mut Context<Self>) {
        if let Some(viewport) = self.viewport
            && self.scroll_horizontal(-viewport.geometry.cell_width * columns as f32, cx)
        {
            return;
        }
        cx.propagate();
    }

    fn scroll_horizontal(&mut self, delta: Pixels, cx: &mut Context<Self>) -> bool {
        let Some(scroll) = &self.wide_scroll else {
            return false;
        };
        if scroll.overflow().is_zero() {
            return false;
        }
        scroll.scroll_by(delta);
        self.hover_link(None, cx);
        cx.notify();
        true
    }

    /// Keep the current columns while the host sidebar is hidden. The
    /// terminal keeps its programs' layout; the wider area becomes
    /// background. A window resize clears this through the element.
    pub(crate) fn hold_columns(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(viewport) = self.viewport else {
            return;
        };
        if self.held_columns.is_some()
            || viewport.window_id != window.window_handle().window_id()
            || viewport.window_size != window.viewport_size()
        {
            return;
        }
        self.held_columns = Some(HeldColumns {
            columns: self
                .pending_size
                .get()
                .unwrap_or(self.requested_size)
                .columns(),
            window_id: viewport.window_id,
            window_size: viewport.window_size,
        });
        cx.notify();
    }

    /// Give up a held width, for example when the sidebar opens again.
    pub(crate) fn release_columns(&mut self, cx: &mut Context<Self>) {
        if self.held_columns.take().is_some() {
            cx.notify();
        }
    }

    fn resize(&mut self, size: TerminalSize, cx: &mut Context<Self>) {
        if size == self.requested_size {
            return;
        }
        self.requested_size = size;
        self.scroll_accumulator.reset();
        self.engine.update(cx, |engine, cx| engine.resize(size, cx));
    }

    /// The wheel. `cell` is the one under the pointer, nearest when it is
    /// off the grid, and `side` which half of it.
    fn scroll(
        &mut self,
        delta: ScrollDelta,
        line_height: Pixels,
        cell: (usize, usize),
        side: Side,
        modifiers: Modifiers,
        cx: &mut Context<Self>,
    ) {
        let pixels = delta.pixel_delta(line_height);
        let horizontal = if pixels.x.abs() > pixels.y.abs() {
            pixels.x
        } else if modifiers.shift {
            pixels.y
        } else {
            Pixels::ZERO
        };
        if !horizontal.is_zero() && self.scroll_horizontal(horizontal, cx) {
            return;
        }
        let mode = self.engine.read(cx).mode();
        // Shift scrolls the history even while the program has the mouse.
        let target = if mode.intersects(TermMode::MOUSE_MODE) && !modifiers.shift {
            ScrollTarget::Report
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            ScrollTarget::AlternateScreen
        } else {
            ScrollTarget::History
        };
        let lines = self.scroll_accumulator.consume(delta, line_height, target);
        if lines == 0 {
            return;
        }
        // The text under the pointer moves on.
        self.hover_link(None, cx);
        if target == ScrollTarget::Report {
            let button = if lines > 0 {
                ReportButton::WheelUp
            } else {
                ReportButton::WheelDown
            };
            for _ in 0..lines.unsigned_abs().min(12) {
                self.report_mouse(button, ReportKind::Press, cell, modifiers, cx);
            }
        } else if target == ScrollTarget::AlternateScreen {
            let sequence = if lines > 0 { b"\x1bOA" } else { b"\x1bOB" };
            for _ in 0..lines.unsigned_abs().min(12) {
                self.engine.read(cx).write(sequence.to_vec());
            }
        } else if self.selecting {
            // Dragging, the selection follows the pointer into the text
            // that scrolls under it.
            self.engine.update(cx, |engine, cx| {
                engine.scroll_selection(lines, cell.1, Column(cell.0), side, cx)
            });
        } else {
            self.engine
                .update(cx, |engine, cx| engine.scroll(lines, cx));
        }
    }

    fn font(&self, cx: &App) -> TerminalFont {
        let mut font = TerminalFont::current(cx);
        if let Some(size) = self.font_size_override {
            font.size = size;
        }
        font
    }

    /// Current text size, including any shrinkage to fit a wide grid.
    pub fn font_size(&self, cx: &App) -> Pixels {
        if let Some(size) = self.font_size_override {
            return size;
        }
        if self.wide_scroll.is_some()
            && WideTerminalSettings::current(cx).auto_fit
            && !self.find.as_ref().is_some_and(|find| find.matching_lines)
            && let Some(viewport) = self.viewport
        {
            return viewport.font_size;
        }
        TerminalFont::current(cx).size
    }

    pub(crate) fn zoom(&mut self, zoom: TerminalZoom, window: &Window, cx: &mut Context<Self>) {
        let next = match zoom {
            TerminalZoom::Reset => {
                self.scroll_accumulator.reset();
                None
            }
            TerminalZoom::In | TerminalZoom::Out => {
                let wide = WideTerminalSettings::current(cx);
                let auto_fit = self.wide_scroll.is_some() && wide.auto_fit;
                let default = TerminalFont::current(cx);
                let size = if let Some(size) = self.font_size_override {
                    size
                } else if auto_fit
                    && !self.find.as_ref().is_some_and(|find| find.matching_lines)
                    && let Some(viewport) = self.viewport
                {
                    // Reset and zoom can arrive before paint updates the old
                    // manual size. Measure the default against the current grid.
                    font::grid_metrics(
                        gpui_kit::font(default.family(cx)),
                        default.size,
                        viewport.clip_bounds.size.width,
                        self.held_columns.map(|held| held.columns),
                        Some(wide),
                        window,
                    )
                    .font_size
                } else {
                    default.size
                };
                let step = if zoom == TerminalZoom::In { 1. } else { -1. };
                let range = font::FONT_SIZE_RANGE;
                let next = px((size.as_f32() + step).clamp(*range.start(), *range.end()));
                if next == size {
                    return;
                }
                // Returning to the configured size should follow future default
                // changes. In auto-fit mode an explicit size still overrides fit.
                (auto_fit || next != default.size).then_some(next)
            }
        };
        if self.font_size_override != next {
            if let Some(find) = &self.find {
                find.preserve_scroll_on_zoom();
            }
            self.font_size_override = next;
            self.held_columns = None;
            self.hover_link(None, cx);
            cx.notify();
        }
    }

    /// Resolve both keyboard and pointer actions on the owning terminal's
    /// dispatch path. A split can be active without having keyboard focus.
    fn zoom_handler<A: Action>(
        &self,
        direction: TerminalZoom,
        cx: &Context<Self>,
    ) -> impl Fn(&A, &mut Window, &mut App) + 'static {
        let action = ZoomTerminalAt {
            target: cx.weak_entity(),
            direction,
        };
        let focus = self.focus_handle.clone();
        move |_, window, cx| focus.dispatch_action(&action, window, cx)
    }

    fn zoom_with_wheel(
        &mut self,
        event: &ScrollEvent,
        line_height: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !event.modifiers.control || event.modifiers.alt || event.modifiers.platform {
            return false;
        }
        let steps =
            self.scroll_accumulator
                .consume(event.delta, line_height, ScrollTarget::FontZoom);
        if steps > 0 {
            self.focus_handle
                .dispatch_action(&ZoomTerminalIn, window, cx);
        } else if steps < 0 {
            self.focus_handle
                .dispatch_action(&ZoomTerminalOut, window, cx);
        }
        true
    }

    fn start_selection(
        &mut self,
        point: TerminalPoint,
        side: Side,
        selection_type: SelectionType,
        cx: &mut Context<Self>,
    ) {
        self.selecting = true;
        self.engine.update(cx, |engine, cx| {
            engine.start_selection(point, side, selection_type, cx)
        });
    }

    fn update_selection(&mut self, point: TerminalPoint, side: Side, cx: &mut Context<Self>) {
        // Keep the half-cell boundary chosen on mouse down. Expanding the
        // anchor to a whole cell when the drag changes direction pulls in
        // adjacent punctuation, such as the slash before a selected path name.
        self.engine
            .update(cx, |engine, cx| engine.update_selection(point, side, cx));
    }

    /// The pointer moved while dragging a selection: it ends there, and
    /// held past the top or the bottom (`lines` from `edge_scroll`), the
    /// view scrolls on by steps, taking the selection with it, until the
    /// pointer comes back or lets go.
    fn drag_selection(
        &mut self,
        point: TerminalPoint,
        side: Side,
        lines: i32,
        cx: &mut Context<Self>,
    ) {
        self.update_selection(point, side, cx);
        if lines == 0 {
            self.stop_edge_scroll();
            return;
        }
        self.edge_scroll = Some((lines, point.column, side));
        if self.edge_scroll_task.is_some() {
            return;
        }
        self.edge_scroll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(EDGE_SCROLL_INTERVAL).await;
                let Ok(true) = this.update(cx, |this, cx| this.step_edge_scroll(cx)) else {
                    break;
                };
            }
        }));
    }

    /// One step of a drag held past the edge; whether to go on.
    fn step_edge_scroll(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((lines, column, side)) = self.edge_scroll.filter(|_| self.selecting) else {
            self.stop_edge_scroll();
            return false;
        };
        // The row at the edge the pointer is past.
        let row = if lines > 0 { 0 } else { usize::MAX };
        self.engine.update(cx, |engine, cx| {
            engine.scroll_selection(lines, row, column, side, cx)
        });
        true
    }

    fn stop_edge_scroll(&mut self) {
        self.edge_scroll = None;
        self.edge_scroll_task = None;
    }

    /// The mouse let go of a selection. With 选中复制 on, what it took in
    /// goes to the clipboard; a click that selected nothing leaves it be.
    fn finish_selection(&mut self, cx: &mut Context<Self>) {
        self.selecting = false;
        self.stop_edge_scroll();
        if TerminalInteraction::current(cx).copy_on_select {
            self.copy_selection(cx);
        }
    }

    /// Tell the program of the mouse, if it asked to hear of it. Shift keeps
    /// the mouse for selecting text, unless a reported button is down.
    /// Whether the program was told.
    fn report_mouse(
        &mut self,
        button: ReportButton,
        kind: ReportKind,
        cell: (usize, usize),
        modifiers: Modifiers,
        cx: &mut Context<Self>,
    ) -> bool {
        let mode = self.engine.read(cx).mode();
        let held = self.reported_button.is_some();
        let block_selection =
            modifiers.alt && matches!(button, ReportButton::Left | ReportButton::None);
        if ((modifiers.shift || block_selection || self.selecting) && !held)
            || !mouse::wants(mode, kind, held)
        {
            return false;
        }
        let button = match kind {
            ReportKind::Motion if self.reported_cell == Some(cell) => return true,
            ReportKind::Motion => self.reported_button.unwrap_or(ReportButton::None),
            _ => button,
        };
        let report = MouseReport {
            button,
            kind,
            column: cell.0,
            row: cell.1,
            alt: modifiers.alt,
            control: modifiers.control,
        };
        if let Some(bytes) = mouse::encode(report, mode) {
            self.engine.read(cx).write(bytes);
        }
        self.reported_cell = Some(cell);
        if kind == ReportKind::Press
            && matches!(
                button,
                ReportButton::Left | ReportButton::Middle | ReportButton::Right
            )
        {
            self.reported_button = Some(button);
        }
        true
    }

    /// A button went up: the program hears of it if it heard it go down.
    fn release_mouse(
        &mut self,
        button: ReportButton,
        cell: (usize, usize),
        modifiers: Modifiers,
        cx: &mut Context<Self>,
    ) {
        if self.reported_button == Some(button) {
            self.report_mouse(button, ReportKind::Release, cell, modifiers, cx);
            self.reported_button = None;
        }
    }

    /// The pointer moved onto a link or off one. Its address shows once the
    /// pointer rests there.
    fn hover_link(&mut self, link: Option<HoveredLink>, cx: &mut Context<Self>) {
        let same = match (&self.hovered_link, &link) {
            (Some(hovered), Some(link)) => hovered.index == link.index && hovered.uri == link.uri,
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        self.link_tooltip = false;
        self.link_tooltip_task = link.as_ref().map(|_| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(LINK_TOOLTIP_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    this.link_tooltip = true;
                    cx.notify();
                });
            })
        });
        self.hovered_link = link;
        cx.notify();
    }

    fn send_user_input(&mut self, bytes: impl Into<Vec<u8>>, cx: &mut Context<Self>) {
        self.send_input(TerminalInput::Bytes(bytes.into()), cx);
    }

    fn send_input(&mut self, input: TerminalInput, cx: &mut Context<Self>) -> bool {
        if !self.receive_input(&input, cx) {
            return false;
        }
        cx.emit(TerminalEvent::Input(TerminalInputEvent::new(
            input,
            self.generation(cx),
        )));
        true
    }

    /// Apply broadcast input without emitting it again. Each terminal encodes
    /// keys and bracketed paste using its own mode; no focus is transferred.
    pub(crate) fn receive_input(&mut self, input: &TerminalInput, cx: &mut Context<Self>) -> bool {
        if !self.lifecycle(cx).accepts_input() || self.engine.read(cx).sends_hex() {
            return false;
        }
        let engine = self.engine.read(cx);
        let sent = match input {
            TerminalInput::Key(key) => {
                let backspace = if engine.is_serial() {
                    engine.backspace_key()
                } else {
                    match self.backspace {
                        crate::host::Backspace::Delete => BackspaceKey::Delete,
                        crate::host::Backspace::ControlH => BackspaceKey::Backspace,
                    }
                };
                let Some(bytes) = encode_key_with_backspace(key, engine.mode(), backspace) else {
                    return false;
                };
                engine.send_user_input(bytes)
            }
            TerminalInput::Bytes(bytes) => engine.send_user_input(bytes.clone()),
            TerminalInput::Paste(text) => engine.paste(text),
        };
        if !sent {
            return true;
        }
        self.reveal_cursor();
        self.hover_link(None, cx);
        self.selecting = false;
        self.scroll_accumulator.reset();
        self.cursor_visible = true;
        cx.notify();
        true
    }

    fn prepare_for_user_input(&mut self, cx: &mut Context<Self>) {
        self.reveal_cursor();
        self.selecting = false;
        self.scroll_accumulator.reset();
        self.cursor_visible = true;
        self.engine.read(cx).prepare_for_user_input();
    }

    /// Right-clicking does what 右键行为 says, unless the program asked
    /// for the mouse: the terminal element tells it and stops the click.
    fn right_click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match TerminalInteraction::current(cx).right_click {
            RightClick::Nothing => {}
            RightClick::Paste => {
                self.focus(window, cx);
                self.paste_clipboard(cx);
            }
            RightClick::Enter => {
                self.focus(window, cx);
                self.send_input(TerminalInput::Key(Keystroke::parse("enter").unwrap()), cx);
            }
            RightClick::Menu => self.open_context_menu(event, window, cx),
        }
    }

    fn middle_click(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let action = TerminalInteraction::current(cx).middle_click;
        if action == MiddleClick::Application {
            return false;
        }
        self.focus(window, cx);
        match action {
            MiddleClick::Paste => self.paste_clipboard(cx),
            MiddleClick::Enter => {
                self.send_input(TerminalInput::Key(Keystroke::parse("enter").unwrap()), cx);
            }
            MiddleClick::Application | MiddleClick::Nothing => {}
        }
        true
    }

    fn open_context_menu(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus(window, cx);
        let engine = self.engine.read(cx);
        let has_selection = engine.has_selection();
        let wide_mode = self.wide_scroll.is_some();
        let wide = WideTerminalSettings::current(cx);
        let wide_label = if wide.columns == WideColumns::Auto {
            t!("terminal.menu.wide_auto")
        } else {
            t!("terminal.menu.wide", columns = wide.minimum(0))
        };
        let lifecycle = engine.lifecycle().clone();
        let can_clear = engine.accepts_clear();
        let can_paste = lifecycle.accepts_input()
            && cx.read_from_clipboard().as_ref().and_then(pasted).is_some();
        let action_context = self.focus_handle.clone();
        let owner_items = self.menu_items.clone();
        let compose_shown = cx
            .try_global::<ComposePaneShown>()
            .is_some_and(|shown| shown.0);
        let translation_enabled = cx
            .try_global::<crate::translation::TranslationEnabled>()
            .is_some_and(|enabled| enabled.0);
        let menu = PopupMenu::build(window, cx, move |menu, _, cx| {
            let menu = menu
                .action_context(action_context)
                .menu_with_icon_and_disabled(
                    t!("terminal.menu.copy"),
                    Icon::new(IconName::Copy),
                    Box::new(CopyTerminal),
                    !has_selection,
                );
            let menu = match &owner_items {
                Some(items) => (items.copy)(menu, cx),
                None => menu,
            };
            let menu = if translation_enabled {
                menu.menu_with_disabled(
                    t!("translation.translate_selection"),
                    Box::new(TranslateSelection),
                    !has_selection,
                )
                .menu_with_icon(
                    t!("translation.terminal.action"),
                    Icon::new(CatalogIcon::Languages),
                    Box::new(TranslateTerminalBuffer),
                )
            } else {
                menu
            };
            let menu = menu
                .menu_with_icon_and_disabled(
                    t!("terminal.menu.paste"),
                    Icon::new(CatalogIcon::ClipboardPaste),
                    Box::new(PasteTerminal),
                    !can_paste,
                )
                .menu_with_icon(
                    t!("terminal.menu.select_all"),
                    Icon::new(CatalogIcon::SquareDashedText),
                    Box::new(SelectAllTerminal),
                )
                .separator()
                .menu_with_icon(
                    t!("terminal.menu.find"),
                    Icon::new(IconName::Search),
                    Box::new(FindInTerminal),
                )
                .menu_with_icon_and_disabled(
                    t!("terminal.menu.clear"),
                    Icon::new(CatalogIcon::Eraser),
                    Box::new(ClearTerminal),
                    !can_clear,
                )
                .menu_with_check(wide_label, wide_mode, Box::new(ToggleWideTerminal))
                .menu_with_check(
                    t!("terminal.menu.compose"),
                    compose_shown,
                    Box::new(ToggleComposePane),
                );
            match &owner_items {
                Some(items) => (items.commands)(menu.separator(), &lifecycle),
                None => menu,
            }
        });
        let terminal = cx.weak_entity();
        let subscription = window.subscribe(&menu, cx, move |_, _: &DismissEvent, _, cx| {
            _ = terminal.update(cx, |terminal, cx| {
                terminal.context_menu = None;
                terminal.context_menu_subscription = None;
                cx.notify();
            });
        });
        menu.focus_handle(cx).focus(window, cx);
        self.context_menu = Some((menu, event.position));
        self.context_menu_subscription = Some(subscription);
        cx.notify();
    }

    fn set_viewport(&mut self, viewport: TerminalViewport, ime_cursor_bounds: Bounds<Pixels>) {
        self.viewport = Some(viewport);
        self.ime_cursor_bounds = Some(ime_cursor_bounds);
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<TerminalEvent> for TerminalView {}

impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let length = self.marked_text.encode_utf16().count();
        adjusted_range.replace(0..length);
        Some(self.marked_text.clone())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.marked_selection.clone(),
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.marked_text.is_empty()).then(|| 0..self.marked_text.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked_text.clear();
        self.marked_selection = 0..0;
        cx.notify();
    }

    fn paste(&mut self, item: ClipboardItem, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = pasted(&item) {
            self.send_input(input, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text.clear();
        self.marked_selection = 0..0;
        self.send_user_input(text.as_bytes().to_vec(), cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prepare_for_user_input(cx);
        self.marked_text = new_text.to_owned();
        let length = new_text.encode_utf16().count();
        self.marked_selection = new_selected_range.unwrap_or(length..length);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        self.ime_cursor_bounds
            .or_else(|| self.viewport.map(|viewport| viewport.cursor_bounds))
    }

    fn character_index_for_point(
        &mut self,
        _: gpui_kit::Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.marked_selection.end)
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.marked_text.encode_utf16().count())
    }

    fn accepts_text_input(&self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        self.engine.read(cx).lifecycle().accepts_input()
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self
            .engine
            .read(cx)
            .display_snapshot(TerminalInteraction::current(cx).hide_ai_citations);
        let font = self.font(cx);
        let scrollback = ScrollbackHandle::new(
            self.engine.read(cx).scrollback(),
            &snapshot,
            font.row_height(window),
        );
        let view = cx.entity();
        let context_menu = self.context_menu.clone();
        let element = TerminalElement {
            view: view.clone(),
            snapshot,
            focus_handle: self.focus_handle.clone(),
            cursor_visible: self.cursor_visible,
            marked_text: self.marked_text.clone(),
            marked_selection: self.marked_selection.clone(),
            requested_size: self.requested_size,
            pending_size: self.pending_size.clone(),
            held_columns: self.held_columns,
            wide_scroll: self.wide_scroll.clone(),
            manual_zoom: self.font_size_override.is_some(),
            line_height: font.row_height(window),
        };

        let stamps = element.snapshot.timestamps.clone();
        let row_height = font.row_height(window);
        let marks = self.timestamp_marks(cx);
        let owner = cx.entity_id();
        let has_stamps = self.engine.read(cx).timestamps_enabled();
        let timestamp_width = if has_stamps {
            window
                .text_system()
                .shape_line(
                    "[ 00:00:00:000 ]".into(),
                    font.size,
                    &[TextRun {
                        len: "[ 00:00:00:000 ]".len(),
                        font: gpui_kit::font(font.family(cx)),
                        color: cx.theme().foreground,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    }],
                    None,
                )
                .width()
        } else {
            Pixels::ZERO
        };
        let gutter = v_flex()
            .id("terminal-timestamps")
            .test_support()
            .flex_shrink_0()
            .w(timestamp_width)
            .overflow_hidden()
            .on_scroll(cx.listener(move |this, event: &ScrollEvent, window, cx| {
                if !this.zoom_with_wheel(event, row_height, window, cx)
                    && !this.engine.read(cx).mode().contains(TermMode::ALT_SCREEN)
                {
                    let lines = this.scroll_accumulator.consume(
                        event.delta,
                        row_height,
                        ScrollTarget::History,
                    );
                    this.engine
                        .update(cx, |engine, cx| engine.scroll(lines, cx));
                }
                cx.stop_propagation();
            }))
            .on_key_down(|_, _, cx| cx.stop_propagation())
            .children(stamps.into_iter().map(|stamp| {
                div().h(row_height).children(stamp.map(|stamp| {
                    Button::new(("timestamp-row", stamp.id))
                        .ghost()
                        .w_full()
                        .h(row_height)
                        .p_0()
                        .child(
                            div()
                                .id(("timestamp-text", stamp.id))
                                .test_support()
                                .w_full()
                                .font_family(font.family(cx))
                                .text_size(font.size)
                                .line_height(row_height)
                                .whitespace_nowrap()
                                .aria_label(stamp.display())
                                .child(stamp.display()),
                        )
                        .accessibility_label(stamp.full())
                        .selected(marks.contains(&Some(stamp)))
                        .on_click(move |_, window, cx| {
                            window.dispatch_action(
                                Box::new(crate::app::UtilityAction(
                                    crate::utilities::UtilityCommand::Pick(owner, stamp),
                                )),
                                cx,
                            )
                        })
                }))
            }));

        let terminal = div()
            .id(self.element_id.clone())
            .test_support()
            .key_context(TERMINAL_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .font_family(font.family(cx))
            .text_size(font.size)
            .aria_label((self.label)(cx))
            .on_action(cx.listener(|this, _: &SendTab, _, cx| {
                this.send_user_input(vec![b'\t'], cx);
            }))
            .on_action(cx.listener(|this, _: &SendBackTab, _, cx| {
                this.send_user_input(b"\x1b[Z".to_vec(), cx);
            }))
            // The selection stays, and with none the key goes on to
            // `on_key_down`, which sends it to the program.
            .on_action(cx.listener(|this, _: &CopyIfSelected, _, cx| {
                if !this.copy_selection(cx) {
                    cx.propagate();
                }
            }))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::right_click))
            .on_drop(cx.listener(Self::drop_files))
            .child(
                h_flex()
                    .size_full()
                    .items_start()
                    .when(has_stamps, |row| row.child(gutter))
                    .child(
                        div()
                            .id("terminal-grid")
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(element),
                    ),
            )
            .when_some(context_menu, |terminal, (menu, position)| {
                terminal.child(
                    deferred(
                        anchored()
                            .position(position)
                            .snap_to_window_with_margin(px(8.))
                            .child(menu),
                    )
                    .with_priority(gpui_kit::base::POPUP_PRIORITY),
                )
            })
            // Below the pointer, so the pointer stays on the link.
            .when_some(
                self.hovered_link.clone().filter(|_| self.link_tooltip),
                |terminal, link| {
                    terminal.child(
                        deferred(
                            anchored()
                                .position(link.position + point(px(0.), px(20.)))
                                .snap_to_window_with_margin(px(8.))
                                .child(link_tooltip(link.uri, window, cx)),
                        )
                        .with_priority(1),
                    )
                },
            );

        // The find bar takes its own row above the grid: keys typed into it
        // must not bubble to the terminal's key handler, which would send
        // them to the shell, and it must not cover terminal output.
        let terminal_body = div()
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .p_2()
            // The margin and the part of a cell the grid does not fill are
            // the terminal's too.
            .bg(TerminalColors::current(cx).background())
            .when_some(
                super::TerminalBackground::current(cx),
                |container, picture| {
                    container.children(super::TerminalBackground::layers(
                        picture,
                        TerminalColors::current(cx).background(),
                    ))
                },
            )
            // An I-beam over the text, as in other terminals; the scrollbar
            // and a link under the open key set their own pointer over it.
            .cursor_text()
            // The left margin belongs to the grid too: pressing there starts
            // a selection at column 0 instead of losing the mouse event.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    let Some(viewport) = this.viewport else {
                        return;
                    };
                    if event.position.x >= viewport.clip_bounds.left() {
                        return;
                    }
                    this.focus(window, cx);
                    let (point, side) = viewport.grid_point(event.position);
                    let selection_type = text_selection_type(event.click_count, event.modifiers);
                    this.start_selection(point, side, selection_type, cx);
                    cx.stop_propagation();
                }),
            )
            .child(terminal)
            // Over the whole margin, so the thumb lies mostly beside the text.
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .child(
                        canvas(
                            {
                                let scrollback = scrollback.clone();
                                let wide_scroll = self.wide_scroll.clone();
                                move |bounds, _, _| {
                                    scrollback.set_viewport(bounds);
                                    if let Some(scroll) = &wide_scroll {
                                        scroll.set_track_bottom(bounds.bottom());
                                    }
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full(),
                    )
                    .child(Scrollbar::vertical(&scrollback).id("terminal-scrollbar"))
                    .when_some(self.wide_scroll.as_ref(), |layer, scroll| {
                        layer.child(Scrollbar::horizontal(scroll).id("terminal-wide-scrollbar"))
                    }),
            )
            .when_some(self.find.as_ref(), |container, find| {
                if find.matching_lines {
                    container.child(self.render_filtered_logs(find, cx))
                } else {
                    container
                }
            })
            .when(
                self.htop_hint_visible && !self.find.as_ref().is_some_and(|f| f.matching_lines),
                |container| {
                    container.child(
                        div()
                            .absolute()
                            .bottom_2()
                            .left_2()
                            .right_2()
                            .child(self.render_htop_hint(cx)),
                    )
                },
            );

        let terminal_column = v_flex()
            .on_action(self.zoom_handler::<ZoomTerminalIn>(TerminalZoom::In, cx))
            .on_action(self.zoom_handler::<ZoomTerminalOut>(TerminalZoom::Out, cx))
            .on_action(self.zoom_handler::<ZoomTerminalReset>(TerminalZoom::Reset, cx))
            .size_full()
            .min_h_0()
            .min_w_0()
            .when_some(self.find.as_ref(), |container, find| {
                container.child(self.render_find_bar(find, window, cx))
            })
            .child(terminal_body);

        if let Some(translation) = &self.translation {
            h_resizable(self.translation_split_id.clone())
                .with_state(&self.translation_split)
                .child(
                    resizable_panel()
                        .flex_basis(relative(0.58))
                        .size_range(px(280.)..Pixels::MAX)
                        .child(terminal_column),
                )
                .child(
                    resizable_panel()
                        .flex_basis(relative(0.42))
                        .size_range(px(260.)..Pixels::MAX)
                        .child(translation.clone()),
                )
                .into_any_element()
        } else {
            terminal_column.into_any_element()
        }
    }
}

/// Where a link leads and how to open it: the address may not be its text.
fn link_tooltip(uri: SharedString, window: &mut Window, cx: &mut App) -> AnyView {
    Tooltip::element(move |_, cx| {
        v_flex()
            .id("terminal-link-tooltip")
            .test_support()
            .aria_label(uri.clone())
            .max_w(rems(32.))
            .child(uri.clone())
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("terminal.link.open_hint", key = OPEN_LINK_KEY)),
            )
    })
    .build(window, cx)
}

impl TerminalView {
    pub(crate) fn set_offers_processes(&mut self, offers: bool) {
        self.offers_processes = offers;
    }

    fn refresh_htop_hint(&mut self, cx: &App) {
        let muted = cx
            .try_global::<HtopHintMuted>()
            .is_some_and(|muted| muted.0);
        if muted || self.htop_hint_dismissed {
            self.htop_hint_visible = false;
            return;
        }
        let engine = self.engine.read(cx);
        let mode = engine.mode();
        if !mode.contains(TermMode::ALT_SCREEN) {
            self.htop_hint_visible = false;
            return;
        }
        let snapshot = engine.snapshot();
        self.htop_hint_visible = super::htop_hint::is_htop_cpu_crowded(&snapshot, mode);
    }

    fn render_htop_hint(&self, cx: &Context<Self>) -> impl IntoElement {
        let focus = self.focus_handle.clone();
        let offers_processes = self.offers_processes;
        h_flex()
            .id("terminal-htop-hint")
            .test_support()
            .occlude()
            .w_full()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .px_2()
            .py_1()
            .bg(cx.theme().popover)
            .border_1()
            .border_color(cx.theme().border)
            .rounded(cx.theme().radius)
            .shadow_md()
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .min_w_0()
                    .child(
                        Icon::new(IconName::Info)
                            .small()
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().foreground)
                            .child(t!("terminal.htop_hint.message")),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("terminal-htop-zoom-out")
                            .outline()
                            .xsmall()
                            .label(t!("terminal.htop_hint.zoom_out"))
                            .on_click(move |_, window, cx| {
                                focus.dispatch_action(&ZoomTerminalOut, window, cx);
                                focus.focus(window, cx);
                            }),
                    )
                    .when(offers_processes, |bar| {
                        let focus = self.focus_handle.clone();
                        bar.child(
                            Button::new("terminal-htop-processes")
                                .outline()
                                .xsmall()
                                .label(t!("terminal.htop_hint.open_processes"))
                                .on_click(move |_, window, cx| {
                                    focus.dispatch_action(
                                        &ShowTool(ToolKind::Processes),
                                        window,
                                        cx,
                                    );
                                }),
                        )
                    })
                    .child(
                        Button::new("terminal-htop-copy-config")
                            .outline()
                            .xsmall()
                            .label(t!("terminal.htop_hint.copy_config"))
                            .on_click(|_, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    super::htop_hint::HTOP_COMPACT_COMMAND.to_owned(),
                                ));
                                window.push_notification(
                                    Notification::success(t!("terminal.htop_hint.copied")),
                                    cx,
                                );
                            }),
                    )
                    .child(
                        Button::new("terminal-htop-mute")
                            .ghost()
                            .xsmall()
                            .label(t!("terminal.htop_hint.mute"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                cx.set_global(HtopHintMuted(true));
                                this.htop_hint_visible = false;
                                this.focus(window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("terminal-htop-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip(t!("terminal.htop_hint.close"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.htop_hint_dismissed = true;
                                this.htop_hint_visible = false;
                                this.focus(window, cx);
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_find_bar(&self, find: &FindBar, window: &Window, cx: &App) -> impl IntoElement {
        let has_query = !find.input.read(cx).value().is_empty();
        let error = self
            .engine
            .read(cx)
            .search_error()
            .filter(|_| find.pending.is_none());
        let loading =
            find.matching_lines && find.filter_task.is_some() && find.results.lines.is_empty();
        let position = if find.matching_lines {
            (has_query && find.pending.is_none() && error.is_none() && !loading)
                .then(|| SearchPosition::new(find.selected, find.results.lines.len()))
        } else {
            self.engine
                .read(cx)
                .search_position()
                .filter(|_| has_query && find.pending.is_none())
        };
        let navigate = position.is_some_and(|position| position.total() > 0);
        let compact = self.viewport.is_none_or(|viewport| {
            viewport.clip_bounds.size.width
                < window.rem_size() * if find.matching_lines { 36. } else { 28. }
        });
        let action_context = find.input.read(cx).focus_handle(cx);
        let options = find.options;
        let matching_lines = find.matching_lines;
        let paused = find.paused;
        let has_results = !find.results.lines.is_empty();
        let controls = h_flex()
            .w_full()
            .gap_1()
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&find.input)
                        .id("terminal-find")
                        .small()
                        .appearance(false)
                        .prefix(Icon::new(IconName::Search).small()),
                ),
            )
            .when_some(position, |bar, position| {
                let label = position.label();
                let visible_label = if compact && position.total() == 0 {
                    "0/0".into()
                } else {
                    label.clone()
                };
                bar.child(
                    div()
                        .id("terminal-find-count")
                        .test_support()
                        .aria_label(label.clone())
                        .flex_none()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(visible_label),
                )
            })
            .when(loading, |bar| {
                bar.child(
                    div()
                        .id("terminal-find-loading")
                        .test_support()
                        .flex_none()
                        .aria_label(t!("terminal.find.loading"))
                        .child(Spinner::new().xsmall()),
                )
            })
            .when(!compact, |bar| {
                bar.child(
                    Button::new("terminal-find-regex")
                        .ghost()
                        .xsmall()
                        .flex_shrink_0()
                        .label(".*")
                        .accessibility_label(t!("terminal.find.regex"))
                        .tooltip(t!("terminal.find.regex"))
                        .selected(options.regex)
                        .on_click(|_, window, cx| {
                            window.dispatch_action(
                                Box::new(ToggleTerminalFindOption(TerminalFindOption::Regex)),
                                cx,
                            )
                        }),
                )
                .child(
                    Button::new("terminal-find-case")
                        .ghost()
                        .xsmall()
                        .flex_shrink_0()
                        .label("Aa")
                        .accessibility_label(t!("terminal.find.case_sensitive"))
                        .tooltip(t!("terminal.find.case_sensitive"))
                        .selected(options.case_sensitive)
                        .on_click(|_, window, cx| {
                            window.dispatch_action(
                                Box::new(ToggleTerminalFindOption(
                                    TerminalFindOption::CaseSensitive,
                                )),
                                cx,
                            )
                        }),
                )
                .child(
                    Button::new("terminal-find-lines")
                        .ghost()
                        .xsmall()
                        .flex_shrink_0()
                        .icon(CatalogIcon::ListFilter)
                        .accessibility_label(t!("terminal.find.matching_lines"))
                        .tooltip(t!("terminal.find.matching_lines"))
                        .selected(matching_lines)
                        .on_click(|_, window, cx| {
                            window.dispatch_action(
                                Box::new(ToggleTerminalFindOption(
                                    TerminalFindOption::MatchingLines,
                                )),
                                cx,
                            )
                        }),
                )
                .when(matching_lines, |bar| {
                    bar.child(
                        Button::new("terminal-find-pause")
                            .ghost()
                            .xsmall()
                            .flex_shrink_0()
                            .selected(paused)
                            .label(if paused {
                                t!("terminal.find.resume")
                            } else {
                                t!("terminal.find.pause")
                            })
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    Box::new(ToggleTerminalFindOption(TerminalFindOption::Pause)),
                                    cx,
                                )
                            }),
                    )
                    .child(
                        Button::new("terminal-find-copy-results")
                            .ghost()
                            .xsmall()
                            .flex_shrink_0()
                            .icon(IconName::Copy)
                            .accessibility_label(t!("terminal.find.copy_results"))
                            .tooltip(t!("terminal.find.copy_results"))
                            .disabled(find.results.lines.is_empty())
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(CopyTerminalFindResults), cx)
                            }),
                    )
                })
            })
            .when(compact, |bar| {
                bar.child(
                    Button::new("terminal-find-options")
                        .ghost()
                        .xsmall()
                        .flex_shrink_0()
                        .icon(IconName::Ellipsis)
                        .accessibility_label(t!("terminal.find.options"))
                        .tooltip(t!("terminal.find.options"))
                        .selected(options.regex || options.case_sensitive || matching_lines)
                        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                            let menu = menu
                                .action_context(action_context.clone())
                                .menu_with_check(
                                    t!("terminal.find.regex"),
                                    options.regex,
                                    Box::new(ToggleTerminalFindOption(TerminalFindOption::Regex)),
                                )
                                .menu_with_check(
                                    t!("terminal.find.case_sensitive"),
                                    options.case_sensitive,
                                    Box::new(ToggleTerminalFindOption(
                                        TerminalFindOption::CaseSensitive,
                                    )),
                                )
                                .menu_with_check(
                                    t!("terminal.find.matching_lines"),
                                    matching_lines,
                                    Box::new(ToggleTerminalFindOption(
                                        TerminalFindOption::MatchingLines,
                                    )),
                                );
                            if matching_lines {
                                menu.separator()
                                    .menu_with_check(
                                        if paused {
                                            t!("terminal.find.resume")
                                        } else {
                                            t!("terminal.find.pause")
                                        },
                                        paused,
                                        Box::new(ToggleTerminalFindOption(
                                            TerminalFindOption::Pause,
                                        )),
                                    )
                                    .menu_with_disabled(
                                        t!("terminal.find.copy_results"),
                                        Box::new(CopyTerminalFindResults),
                                        !has_results,
                                    )
                            } else {
                                menu
                            }
                        }),
                )
            })
            .when_some(error, |bar, error| {
                let message = t!("terminal.find.invalid_regex");
                bar.child(
                    div()
                        .id("terminal-find-error")
                        .test_support()
                        .flex_none()
                        .aria_label(message)
                        .child(Icon::new(IconName::Info).small())
                        .text_color(cx.theme().danger)
                        .tooltip(move |window, cx| Tooltip::new(error.clone()).build(window, cx)),
                )
            })
            .child(
                Button::new("terminal-find-previous")
                    .ghost()
                    .xsmall()
                    .flex_shrink_0()
                    .icon(IconName::ChevronUp)
                    .tooltip(t!("terminal.find.previous"))
                    .disabled(!navigate)
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(FindPreviousInTerminal), cx)
                    }),
            )
            .child(
                Button::new("terminal-find-next")
                    .ghost()
                    .xsmall()
                    .flex_shrink_0()
                    .icon(IconName::ChevronDown)
                    .tooltip(t!("terminal.find.next"))
                    .disabled(!navigate)
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(FindNextInTerminal), cx)
                    }),
            )
            .child(
                Button::new("terminal-find-close")
                    .ghost()
                    .xsmall()
                    .flex_shrink_0()
                    .icon(IconName::Close)
                    .tooltip(t!("terminal.find.close"))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(DismissTerminalFind), cx)
                    }),
            );
        v_flex()
            .id("terminal-find-bar")
            .test_support()
            .key_context(TERMINAL_FIND_KEY_CONTEXT)
            .occlude()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .px_2()
            .py_1()
            .bg(cx.theme().background)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(controls)
    }

    fn render_filtered_logs(&self, find: &FindBar, cx: &Context<Self>) -> impl IntoElement {
        let font = self.font(cx);
        let results = find.results.clone();
        let count = results.lines.len();
        let selected = find.selected;
        let measure = results
            .lines
            .iter()
            .enumerate()
            .max_by_key(|(_, line)| line.text.len())
            .map(|(index, _)| index);
        let focus = find.focus.clone();
        let timestamps = self.timestamp_enabled(cx);
        let theme = cx.theme();
        v_flex()
            .id("terminal-filtered-logs")
            .test_support()
            .key_context(TERMINAL_FIND_KEY_CONTEXT)
            .track_focus(&find.focus)
            .occlude()
            .absolute()
            .inset_0()
            .p_2()
            .gap_2()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(t!("terminal.find.read_only")),
            )
            .when(find.results.truncated, |panel| {
                panel.child(
                    div()
                        .id("terminal-filter-limit")
                        .test_support()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(t!("terminal.find.result_limit")),
                )
            })
            .child(
                div()
                    .id("terminal-filter-results")
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .relative()
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        window.focus(&focus, cx)
                    })
                    .child(
                        uniform_list("terminal-filter-lines", count, move |range, _, cx| {
                            range
                                .map(|index| {
                                    let line = &results.lines[index];
                                    let focused = selected == Some(index);
                                    let style = HighlightStyle {
                                        background_color: Some(cx.theme().warning.opacity(0.35)),
                                        font_weight: Some(FontWeight::BOLD),
                                        ..HighlightStyle::default()
                                    };
                                    h_flex()
                                        .id(SharedString::from(format!(
                                            "terminal-filter-row:{}",
                                            line.line
                                        )))
                                        .test_support()
                                        .aria_label(line.text.clone())
                                        .px_2()
                                        .py_1()
                                        .text_size(font.size)
                                        .whitespace_nowrap()
                                        .font_family(font.family(cx))
                                        .when(focused, |row| row.bg(cx.theme().list_active))
                                        .when(timestamps, |row| {
                                            let stamp = line
                                                .timestamp
                                                .map(|stamp| stamp.display())
                                                .unwrap_or_default();
                                            row.child(
                                                div()
                                                    .w_40()
                                                    .flex_shrink_0()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(stamp),
                                            )
                                        })
                                        .child(StyledText::new(line.text.clone()).with_highlights(
                                            line.spans.iter().map(|span| (span.clone(), style)),
                                        ))
                                })
                                .collect::<Vec<_>>()
                        })
                        .size_full()
                        .track_scroll(&find.scroll)
                        .with_horizontal_sizing_behavior(
                            ListHorizontalSizingBehavior::Unconstrained,
                        )
                        .with_width_from_item(measure),
                    )
                    // Handle zoom before the list's own wheel listener changes its offset.
                    .child(div().absolute().inset_0().on_scroll(cx.listener(
                        |this, event: &ScrollEvent, window, cx| {
                            let line_height = this.font(cx).row_height(window);
                            if this.zoom_with_wheel(event, line_height, window, cx) {
                                cx.stop_propagation();
                            }
                        },
                    )))
                    .vertical_scrollbar(&find.scroll),
            )
    }
}

struct TerminalElement {
    view: Entity<TerminalView>,
    snapshot: TerminalSnapshot,
    focus_handle: FocusHandle,
    cursor_visible: bool,
    marked_text: String,
    marked_selection: Range<usize>,
    requested_size: TerminalSize,
    pending_size: Rc<Cell<Option<TerminalSize>>>,
    held_columns: Option<HeldColumns>,
    wide_scroll: Option<WideScrollHandle>,
    manual_zoom: bool,
    line_height: Pixels,
}

struct TerminalPaintState {
    hitbox: Hitbox,
    viewport: TerminalViewport,
    lines: Vec<ShapedLine>,
    backgrounds: Vec<PaintQuad>,
    /// Box drawing and blocks, each clipped to its cell.
    drawn: Vec<(Bounds<Pixels>, PaintQuad)>,
    preedit: Vec<PreeditPaintCell>,
    cursor: Option<PaintQuad>,
    ime_cursor_bounds: Bounds<Pixels>,
}

struct PreeditPaintCell {
    bounds: Bounds<Pixels>,
    line: ShapedLine,
    background: PaintQuad,
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = TerminalPaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let bounds = window.pixel_snap_bounds(bounds);
        let text_style = window.text_style();
        let line_height = self.line_height;
        let window_id = window.window_handle().window_id();
        let window_size = window.viewport_size();
        let stable = self
            .held_columns
            .filter(|held| held.window_id == window_id && held.window_size == window_size);
        if stable.is_none()
            && let Some(expired) = self.held_columns
        {
            let terminal = self.view.clone();
            cx.defer(move |cx| {
                terminal.update(cx, |view, cx| {
                    if view.held_columns == Some(expired) {
                        view.release_columns(cx);
                    }
                });
            });
        }
        let wide = self.wide_scroll.as_ref().map(|_| {
            let mut wide = WideTerminalSettings::current(cx);
            wide.auto_fit &= !self.manual_zoom;
            wide
        });
        let font::GridMetrics {
            columns,
            font_size,
            cell_width,
        } = font::grid_metrics(
            text_style.font(),
            text_style.font_size.to_pixels(window.rem_size()),
            bounds.size.width,
            stable.map(|held| held.columns),
            wide,
            window,
        );
        let rows = ((bounds.size.height / line_height).floor() as usize).max(1);
        let requested_size = TerminalSize::new(
            columns,
            rows,
            cell_width.as_f32().round().clamp(1., u16::MAX as f32) as u16,
            line_height.as_f32().round().clamp(1., u16::MAX as f32) as u16,
        );
        if requested_size != self.requested_size || self.pending_size.get().is_some() {
            let schedule = self.pending_size.replace(Some(requested_size)).is_none();
            if schedule {
                let terminal = self.view.clone();
                let pending_size = self.pending_size.clone();
                cx.defer(move |cx| {
                    if let Some(size) = pending_size.take() {
                        terminal.update(cx, |terminal, cx| terminal.resize(size, cx));
                    }
                });
            }
        }

        let palette = TerminalPalette::new(cx);
        let left_out = super::TerminalBackground::current(cx).map(|_| palette.background);
        let mut geometry_bounds = bounds;
        if let Some(scroll) = &self.wide_scroll {
            let width = cell_width * self.snapshot.columns as f32;
            geometry_bounds.origin.x -= window.pixel_snap(scroll.layout(bounds, width, cell_width));
            geometry_bounds.size.width = width.max(bounds.size.width);
        }
        let geometry = TerminalGeometry {
            bounds: geometry_bounds,
            cell_width,
            line_height,
        };
        // The link under the pointer, lit a little brighter.
        let hovered_link = screen_cell(
            &geometry,
            self.snapshot.columns,
            self.snapshot.rows,
            window.mouse_position(),
        )
        .and_then(|(column, row)| {
            self.snapshot
                .cells
                .get(row * self.snapshot.columns + column)?
                .link
        });
        let scale = window.scale_factor();
        let metrics = CellMetrics::new(cell_width, line_height, font_size, scale);
        let mut lines = Vec::with_capacity(self.snapshot.rows);
        let mut backgrounds = Vec::new();
        let mut drawn = Vec::new();
        for (row_index, row) in self
            .snapshot
            .cells
            .chunks(self.snapshot.columns)
            .enumerate()
        {
            let mut text = String::new();
            let mut runs = Vec::new();
            let mut background_start = 0;
            let mut background_color = None;

            for (column, cell) in row.iter().enumerate() {
                let (foreground, background) = palette.cell_colors(
                    cell.foreground,
                    cell.background,
                    cell.flags,
                    &self.snapshot.colors,
                );
                let cell_background = if cell.selected {
                    palette.selection
                } else {
                    match cell.search {
                        SearchMark::Focused => cx.theme().warning,
                        SearchMark::Match => cx.theme().warning.opacity(0.35),
                        SearchMark::None => background,
                    }
                };
                if column == 0 {
                    background_color = Some(cell_background);
                } else if background_color != Some(cell_background) {
                    push_background(
                        &mut backgrounds,
                        geometry,
                        background_start..column,
                        row_index,
                        background_color.unwrap_or(palette.background),
                        left_out,
                    );
                    background_start = column;
                    background_color = Some(cell_background);
                }

                let character = painted_cell_text(&cell.character, cell.flags);
                let font = terminal_font(text_style.font(), cell.flags);
                // A rule's color, dimmed as the program dimmed the text.
                let highlight = cell.highlight.map(|highlight| {
                    let color = highlight.hsla();
                    if cell.flags.contains(Flags::DIM) {
                        color.opacity(0.66)
                    } else {
                        color
                    }
                });
                // Links always show as links, blue whatever color the
                // program gave them.
                let link = cell
                    .link
                    .map(|link| palette.link(hovered_link == Some(link)));
                // A rule colors a link's text too; the underline still says
                // it is one.
                let text_color = highlight.or(link).unwrap_or(foreground);
                let color = if cell.selected {
                    palette.foreground
                } else if cell.search == SearchMark::Focused {
                    cx.theme().warning_foreground
                } else {
                    text_color
                };
                // Drawn here, a space in the line keeps the cell.
                let mut characters = character.chars();
                let shapes = match (characters.next(), characters.next()) {
                    (Some(character), None) => box_drawing::shapes(character, metrics),
                    _ => None,
                };
                let character = match shapes {
                    Some(shapes) => {
                        let cell = geometry.cell_bounds(column, row_index, 1);
                        drawn.extend(
                            box_drawing::quads(&shapes, cell.origin, scale, color)
                                .map(|quad| (cell, quad)),
                        );
                        " "
                    }
                    None => character,
                };
                let len = character.len();
                text.push_str(character);
                runs.push(TextRun {
                    len,
                    font,
                    color,
                    background_color: None,
                    underline: match link {
                        Some(color) => Some(UnderlineStyle {
                            thickness: px(1.),
                            color: Some(color),
                            wavy: false,
                        }),
                        None => {
                            cell.flags
                                .intersects(Flags::ALL_UNDERLINES)
                                .then_some(UnderlineStyle {
                                    thickness: px(1.),
                                    color: Some(text_color),
                                    wavy: cell.flags.contains(Flags::UNDERCURL),
                                })
                        }
                    },
                    strikethrough: cell.flags.contains(Flags::STRIKEOUT).then_some(
                        StrikethroughStyle {
                            thickness: px(1.),
                            color: Some(text_color),
                        },
                    ),
                });
            }
            push_background(
                &mut backgrounds,
                geometry,
                background_start..row.len(),
                row_index,
                background_color.unwrap_or(palette.background),
                left_out,
            );
            let line = window.text_system().shape_line(
                text.into(),
                font_size,
                &runs,
                // `force_width` is the width of one glyph cell, not the maximum
                // width of the complete line. Passing the row width here sends
                // every character after the first one towards the right edge.
                Some(cell_width),
            );
            lines.push(line);
        }

        let cursor_bounds = geometry.cell_bounds(
            self.snapshot
                .cursor_column
                .min(self.snapshot.columns.saturating_sub(1)),
            self.snapshot
                .cursor_row
                .unwrap_or_default()
                .min(self.snapshot.rows.saturating_sub(1)),
            1,
        );
        let viewport = TerminalViewport {
            window_id,
            window_size,
            font_size,
            geometry,
            columns: self.snapshot.columns,
            rows: self.snapshot.rows,
            display_offset: self.snapshot.display_offset,
            cursor_bounds,
            clip_bounds: bounds,
        };
        let (preedit, ime_cursor_bounds) = build_preedit(
            &self.marked_text,
            self.marked_selection.clone(),
            self.snapshot.cursor_column,
            self.snapshot.cursor_row,
            viewport,
            text_style.font(),
            font_size,
            &palette,
            palette.selection,
            window,
        );
        let cursor = self
            .snapshot
            .cursor_row
            .filter(|_| {
                self.marked_text.is_empty()
                    && self.cursor_visible
                    && self.focus_handle.is_focused(window)
            })
            .and_then(|_| cursor_quad(cursor_bounds, self.snapshot.cursor_shape, &palette));

        TerminalPaintState {
            hitbox: window.insert_hitbox(bounds, HitboxBehavior::Normal),
            viewport,
            lines,
            backgrounds,
            drawn,
            preedit,
            cursor,
            ime_cursor_bounds,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        state: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Prepaint snaps the grid to device pixels for shaping and hit
        // testing. Paint must use that same rectangle, or the text sits a
        // fraction of a pixel away from the cells the pointer selects.
        window.handle_input(
            &self.focus_handle,
            ElementInputHandler::new(state.viewport.clip_bounds, self.view.clone()),
            cx,
        );
        let view = self.view.clone();
        let viewport = state.viewport;
        let ime_cursor_bounds = state.ime_cursor_bounds;
        view.update(cx, |view, cx| {
            // The window can change width without resizing a wide grid.
            if view.wide_scroll.is_some()
                && view
                    .viewport
                    .is_none_or(|old| old.visible_columns() != viewport.visible_columns())
            {
                cx.notify();
            }
            view.set_viewport(viewport, ime_cursor_bounds);
        });

        let bounds = state.viewport.geometry.bounds;
        let mask = ContentMask {
            bounds: viewport.clip_bounds,
        };
        window.with_content_mask(Some(mask), |window| {
            for background in state.backgrounds.drain(..) {
                window.paint_quad(background);
            }
            for (row, line) in state.lines.iter().enumerate() {
                let _ = line.paint(
                    point(
                        bounds.left(),
                        bounds.top() + state.viewport.geometry.line_height * row as f32,
                    ),
                    state.viewport.geometry.line_height,
                    TextAlign::Left,
                    Some(bounds.size.width),
                    window,
                    cx,
                );
            }
            for (cell, quad) in state.drawn.drain(..) {
                window.with_content_mask(Some(ContentMask { bounds: cell }), |window| {
                    window.paint_quad(quad)
                });
            }
            for cell in state.preedit.drain(..) {
                window.paint_quad(cell.background);
                let _ = cell.line.paint(
                    cell.bounds.origin,
                    cell.bounds.size.height,
                    TextAlign::Left,
                    Some(cell.bounds.size.width),
                    window,
                    cx,
                );
            }
            if let Some(cursor) = state.cursor.take() {
                window.paint_quad(cursor);
            }
        });

        let hitbox = state.hitbox.clone();
        let view = self.view.clone();
        let viewport = state.viewport;
        let links = Rc::new(ScreenLinks::new(&self.snapshot));

        // A hand over a link while the key that opens it is held; pressing
        // or letting go of the key changes it at once.
        let pointer_on_link = hitbox.is_hovered(window)
            && viewport
                .cell_at(window.mouse_position())
                .and_then(|cell| links.at(cell))
                .is_some();
        if pointer_on_link {
            if opens_links(&window.modifiers()) {
                window.set_cursor_style(CursorStyle::PointingHand, &hitbox);
            }
            let view = view.clone();
            window.on_modifiers_changed(move |_, _, cx| view.update(cx, |_, cx| cx.notify()));
        }

        // A click opens a link with ⌘ held; otherwise it goes to the program
        // that asked for the mouse, or selects text.
        window.on_mouse_event({
            let (hitbox, view, links) = (hitbox.clone(), view.clone(), links.clone());
            move |event: &MouseDownEvent, phase, window, cx| {
                if !phase.bubble() || !hitbox.is_hovered(window) {
                    return;
                }
                let Some(cell) = viewport.cell_at(event.position) else {
                    return;
                };
                let button = match event.button {
                    MouseButton::Left => ReportButton::Left,
                    MouseButton::Middle => ReportButton::Middle,
                    MouseButton::Right => ReportButton::Right,
                    _ => return,
                };
                if button == ReportButton::Left
                    && !event.modifiers.alt
                    && opens_links(&event.modifiers)
                    && let Some((_, uri)) = links.at(cell)
                {
                    cx.open_url(uri);
                    view.update(cx, |view, cx| view.hover_link(None, cx));
                    cx.stop_propagation();
                    return;
                }
                let reported = view.update(cx, |view, cx| {
                    view.focus(window, cx);
                    view.report_mouse(button, ReportKind::Press, cell, event.modifiers, cx)
                });
                if reported
                    || (button == ReportButton::Middle
                        && view.update(cx, |view, cx| view.middle_click(window, cx)))
                {
                    cx.stop_propagation();
                } else if button == ReportButton::Left {
                    let (point, side) = viewport.grid_point(event.position);
                    let selection_type = text_selection_type(event.click_count, event.modifiers);
                    view.update(cx, |view, cx| {
                        view.start_selection(point, side, selection_type, cx);
                    });
                    cx.stop_propagation();
                }
            }
        });

        // The link under the pointer, for its tooltip; and motion, for a
        // program that asked for it. A drag that leaves the terminal is
        // reported at its edge.
        window.on_mouse_event({
            let (hitbox, view, links) = (hitbox.clone(), view.clone(), links.clone());
            move |event: &MouseMoveEvent, phase, window, cx| {
                if !phase.bubble() {
                    return;
                }
                let cell = hitbox
                    .is_hovered(window)
                    .then(|| viewport.cell_at(event.position))
                    .flatten();
                let link = cell
                    .and_then(|cell| links.at(cell))
                    .map(|(index, uri)| HoveredLink {
                        index,
                        uri: uri.clone(),
                        position: event.position,
                    });
                view.update(cx, |view, cx| {
                    view.hover_link(link, cx);
                    let cell = match (cell, view.reported_button) {
                        (_, Some(_)) => Some(viewport.nearest_cell(event.position)),
                        (cell, None) => cell,
                    };
                    if let Some(cell) = cell {
                        view.report_mouse(
                            ReportButton::None,
                            ReportKind::Motion,
                            cell,
                            event.modifiers,
                            cx,
                        );
                    }
                });
            }
        });

        // A reported button going up is reported wherever it is let go.
        window.on_mouse_event({
            let view = view.clone();
            move |event: &MouseUpEvent, phase, _, cx| {
                if !phase.capture() {
                    return;
                }
                let button = match event.button {
                    MouseButton::Left => ReportButton::Left,
                    MouseButton::Middle => ReportButton::Middle,
                    MouseButton::Right => ReportButton::Right,
                    _ => return,
                };
                let cell = viewport.nearest_cell(event.position);
                view.update(cx, |view, cx| {
                    view.release_mouse(button, cell, event.modifiers, cx)
                });
            }
        });

        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
            if !phase.capture() || !view.read(cx).selecting {
                return;
            }
            if event.dragging() {
                let (point, side) = viewport.grid_point(event.position);
                let lines = viewport.edge_scroll(event.position);
                view.update(cx, |view, cx| view.drag_selection(point, side, lines, cx));
            } else {
                // Let go where the window did not hear it.
                view.update(cx, |view, cx| view.finish_selection(cx));
            }
        });

        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
            if event.button != MouseButton::Left || !phase.capture() || !view.read(cx).selecting {
                return;
            }
            let (point, side) = viewport.grid_point(event.position);
            view.update(cx, |view, cx| {
                view.update_selection(point, side, cx);
                view.finish_selection(cx);
            });
        });

        let hitbox = state.hitbox.clone();
        let view = self.view.clone();
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if !phase.bubble() || !hitbox.should_handle_scroll(window) {
                return;
            }
            if view.update(cx, |view, cx| {
                view.zoom_with_wheel(event, viewport.geometry.line_height, window, cx)
            }) {
                cx.stop_propagation();
                return;
            }
            let cell = viewport.nearest_cell(event.position);
            let (_, side) = viewport.grid_point(event.position);
            view.update(cx, |view, cx| {
                view.scroll(
                    event.delta,
                    viewport.geometry.line_height,
                    cell,
                    side,
                    event.modifiers,
                    cx,
                )
            });
            cx.stop_propagation();
        });
    }
}

fn painted_cell_text(character: &str, flags: Flags) -> &str {
    if flags.intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
        // Keep one shaped glyph for every emulator grid cell. In particular, a
        // wide-character spacer must remain present so the following glyph does
        // not move one column to the left.
        " "
    } else {
        character
    }
}

fn terminal_font(mut font: Font, flags: Flags) -> Font {
    // BOLD_ITALIC and DIM_BOLD are aliases composed from the basic flag bits.
    // Testing them with `intersects` would make every bold glyph italic and
    // every dim glyph bold, which is both semantically wrong and visibly soft.
    if flags.contains(Flags::BOLD) {
        font = font.bold();
    }
    if flags.contains(Flags::ITALIC) {
        font = font.italic();
    }
    font
}

#[derive(Debug, PartialEq, Eq)]
struct PreeditCellLayout {
    text: String,
    width: usize,
    utf16_range: Range<usize>,
}

fn preedit_cell_layouts(text: &str) -> Vec<PreeditCellLayout> {
    let mut layouts: Vec<PreeditCellLayout> = Vec::new();
    let mut utf16_offset = 0;

    for character in text.chars() {
        let utf16_len = character.len_utf16();
        let width = character.width().unwrap_or(1);
        if width == 0
            && let Some(previous) = layouts.last_mut()
        {
            previous.text.push(character);
            previous.utf16_range.end += utf16_len;
        } else {
            layouts.push(PreeditCellLayout {
                text: character.to_string(),
                width: width.max(1),
                utf16_range: utf16_offset..utf16_offset + utf16_len,
            });
        }
        utf16_offset += utf16_len;
    }

    layouts
}

fn advance_grid_position(column: &mut usize, row: &mut usize, width: usize, columns: usize) {
    if *column + width > columns {
        *column = 0;
        *row = row.saturating_add(1);
    }
    *column += width;
    if *column >= columns {
        *column = 0;
        *row = row.saturating_add(1);
    }
}

fn preedit_caret_position(
    layouts: &[PreeditCellLayout],
    utf16_index: usize,
    cursor_column: usize,
    cursor_row: usize,
    columns: usize,
) -> (usize, usize) {
    let mut column = cursor_column.min(columns.saturating_sub(1));
    let mut row = cursor_row;
    if utf16_index == 0 {
        return (column, row);
    }

    for layout in layouts {
        let width = layout.width.min(columns).max(1);
        if column + width > columns {
            column = 0;
            row = row.saturating_add(1);
        }
        if utf16_index <= layout.utf16_range.start {
            return (column, row);
        }
        advance_grid_position(&mut column, &mut row, width, columns);
        if utf16_index <= layout.utf16_range.end {
            return (column, row);
        }
    }

    (column, row)
}

#[allow(clippy::too_many_arguments)]
fn build_preedit(
    text: &str,
    selection: Range<usize>,
    cursor_column: usize,
    cursor_row: Option<usize>,
    viewport: TerminalViewport,
    font: Font,
    font_size: Pixels,
    palette: &TerminalPalette,
    selection_color: Hsla,
    window: &mut Window,
) -> (Vec<PreeditPaintCell>, Bounds<Pixels>) {
    let Some(cursor_row) = cursor_row else {
        return (Vec::new(), viewport.cursor_bounds);
    };
    if text.is_empty() {
        return (Vec::new(), viewport.cursor_bounds);
    }

    let layouts = preedit_cell_layouts(text);
    let text_utf16_len = text.encode_utf16().count();
    let caret_index = selection.end.min(text_utf16_len);
    let selection = selection.start.min(text_utf16_len)..selection.end.min(text_utf16_len);
    let mut column = cursor_column.min(viewport.columns.saturating_sub(1));
    let mut row = cursor_row.min(viewport.rows.saturating_sub(1));
    let caret = preedit_caret_position(&layouts, caret_index, column, row, viewport.columns);
    let mut painted = Vec::with_capacity(layouts.len());

    for layout in layouts {
        let width = layout.width.min(viewport.columns).max(1);
        if column + width > viewport.columns {
            column = 0;
            row = row.saturating_add(1);
        }
        let cell_bounds = viewport.geometry.cell_bounds(column, row, width);
        if row < viewport.rows {
            let selected = !selection.is_empty()
                && selection.start < layout.utf16_range.end
                && selection.end > layout.utf16_range.start;
            let run = TextRun {
                len: layout.text.len(),
                font: font.clone(),
                color: palette.foreground,
                background_color: None,
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(palette.cursor),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let line = window.text_system().shape_line(
                layout.text.into(),
                font_size,
                &[run],
                Some(viewport.geometry.cell_width * width as f32),
            );
            // The composition covers the cells it lies on, as other
            // terminals draw it: with the cursor back inside a line, the
            // text after it would otherwise show through (#64).
            let background = if selected {
                selection_color
            } else {
                palette.background
            };
            painted.push(PreeditPaintCell {
                bounds: cell_bounds,
                line,
                background: fill(cell_bounds, background),
            });
        }

        advance_grid_position(&mut column, &mut row, width, viewport.columns);
    }

    let caret_column = caret.0.min(viewport.columns.saturating_sub(1));
    let caret_row = caret.1.min(viewport.rows.saturating_sub(1));
    (
        painted,
        viewport.geometry.cell_bounds(caret_column, caret_row, 1),
    )
}

fn push_background(
    quads: &mut Vec<PaintQuad>,
    geometry: TerminalGeometry,
    columns: Range<usize>,
    row: usize,
    color: Hsla,
    left_out: Option<Hsla>,
) {
    if columns.is_empty() || left_out == Some(color) {
        return;
    }
    quads.push(fill(
        geometry.cell_bounds(columns.start, row, columns.len()),
        color,
    ));
}

fn cursor_quad(
    bounds: Bounds<Pixels>,
    shape: CursorShape,
    palette: &TerminalPalette,
) -> Option<PaintQuad> {
    let cursor = match shape {
        CursorShape::Hidden => return None,
        CursorShape::Block => bounds,
        CursorShape::Underline => Bounds::new(
            point(bounds.left(), bounds.bottom() - px(2.)),
            size(bounds.size.width, px(2.)),
        ),
        CursorShape::Beam => Bounds::new(bounds.origin, size(px(2.), bounds.size.height)),
        CursorShape::HollowBlock => {
            return Some(outline(bounds, palette.cursor, BorderStyle::Solid));
        }
    };
    Some(fill(cursor, palette.cursor.opacity(0.75)))
}

/// The cell on screen under `position`, if it is over the grid.
fn screen_cell(
    geometry: &TerminalGeometry,
    columns: usize,
    rows: usize,
    position: gpui_kit::Point<Pixels>,
) -> Option<(usize, usize)> {
    let local = position - geometry.bounds.origin;
    if local.x < px(0.) || local.y < px(0.) || columns == 0 || rows == 0 {
        return None;
    }
    let column = (local.x / geometry.cell_width).floor() as usize;
    let row = (local.y / geometry.line_height).floor() as usize;
    (column < columns && row < rows).then_some((column, row))
}

/// Which link each cell on screen belongs to, for the pointer's handlers.
struct ScreenLinks {
    columns: usize,
    cells: Vec<Option<usize>>,
    links: Vec<SharedString>,
}

impl ScreenLinks {
    fn new(snapshot: &TerminalSnapshot) -> Self {
        Self {
            columns: snapshot.columns,
            cells: snapshot.cells.iter().map(|cell| cell.link).collect(),
            links: snapshot.links.clone(),
        }
    }

    fn at(&self, (column, row): (usize, usize)) -> Option<(usize, &SharedString)> {
        let link = (*self.cells.get(row * self.columns + column)?)?;
        Some((link, self.links.get(link)?))
    }
}

fn grid_point(
    position: gpui_kit::Point<Pixels>,
    bounds: Bounds<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    display_offset: usize,
    columns: usize,
    rows: usize,
) -> (TerminalPoint, Side) {
    let grid_width = cell_width.as_f32() * columns as f32;
    let local_x = (position.x - bounds.left()).as_f32();
    let local_y = (position.y - bounds.top()).as_f32();
    let clamped_x = local_x.clamp(0., grid_width.max(0.));
    let clamped_y = local_y.clamp(0., line_height.as_f32() * rows as f32);
    let column =
        ((clamped_x / cell_width.as_f32()).floor() as usize).min(columns.saturating_sub(1));
    let row =
        ((clamped_y / line_height.as_f32()).floor() as usize).min(rows.saturating_sub(1)) as i32;
    let side = if local_x <= 0. {
        Side::Left
    } else if local_x >= grid_width {
        Side::Right
    } else if (clamped_x % cell_width.as_f32()) / cell_width.as_f32() < 0.5 {
        Side::Left
    } else {
        Side::Right
    };
    (
        TerminalPoint::new(Line(row - display_offset as i32), Column(column)),
        side,
    )
}

/// The colors of the terminal theme in effect, for one frame.
struct TerminalPalette {
    theme: TerminalTheme,
    foreground: Hsla,
    background: Hsla,
    cursor: Hsla,
    selection: Hsla,
}

impl TerminalPalette {
    fn new(cx: &App) -> Self {
        let theme = TerminalColors::current(cx);
        Self {
            theme: theme.clone(),
            foreground: theme.foreground(),
            background: theme.background(),
            cursor: theme.cursor(),
            selection: theme.selection(),
        }
    }

    /// A link's color, and a hovered link's: the theme's blue and bright
    /// blue, so they read on its background.
    fn link(&self, hovered: bool) -> Hsla {
        self.theme.indexed(if hovered { 12 } else { 4 })
    }

    fn cell_colors(
        &self,
        foreground: Color,
        background: Color,
        flags: Flags,
        overrides: &[Option<Rgb>; COUNT],
    ) -> (Hsla, Hsla) {
        let bold = flags.contains(Flags::BOLD);
        let bold_black = bold && foreground == Color::Named(NamedColor::Black);
        // Full-screen tools such as htop fill their meters with SGR 40. The
        // theme's black is meant for text, so using it behind a block leaves
        // a slab that does not match the terminal.
        let background = if background == Color::Named(NamedColor::Black)
            && !flags.contains(Flags::INVERSE)
            && overrides[NamedColor::Black as usize].is_none()
        {
            Color::Named(NamedColor::Background)
        } else {
            background
        };
        let mut foreground = if bold_black || (bold && self.theme.has_separate_bold_colors()) {
            match foreground {
                Color::Named(NamedColor::Foreground)
                    if overrides[NamedColor::Foreground as usize].is_none() =>
                {
                    self.theme.bold_foreground()
                }
                Color::Indexed(index @ 0..=7) => self.resolve(Color::Indexed(index + 8), overrides),
                Color::Named(named) if (named as usize) < 8 => {
                    self.resolve(Color::Indexed(named as u8 + 8), overrides)
                }
                _ => self.resolve(foreground, overrides),
            }
        } else {
            self.resolve(foreground, overrides)
        };
        let mut background = self.resolve(background, overrides);
        if flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut foreground, &mut background);
        }
        if flags.contains(Flags::DIM) {
            foreground = foreground.opacity(0.66);
        }
        (foreground, background)
    }

    fn resolve(&self, color: Color, overrides: &[Option<Rgb>; COUNT]) -> Hsla {
        let index = match color {
            Color::Spec(color) => return rgb_to_hsla(color),
            Color::Indexed(index) => index as usize,
            Color::Named(color) => color as usize,
        };
        if let Some(color) = overrides.get(index).copied().flatten() {
            return rgb_to_hsla(color);
        }
        let dim = |index: u8| self.theme.indexed(index).opacity(0.66);
        match color {
            Color::Named(NamedColor::BrightForeground) => self.theme.bold_foreground(),
            Color::Named(NamedColor::Foreground) => self.foreground,
            Color::Named(NamedColor::DimForeground) => self.foreground.opacity(0.66),
            Color::Named(NamedColor::Background) => self.background,
            Color::Named(NamedColor::Cursor) => self.cursor,
            Color::Named(NamedColor::DimBlack) => dim(0),
            Color::Named(NamedColor::DimRed) => dim(1),
            Color::Named(NamedColor::DimGreen) => dim(2),
            Color::Named(NamedColor::DimYellow) => dim(3),
            Color::Named(NamedColor::DimBlue) => dim(4),
            Color::Named(NamedColor::DimMagenta) => dim(5),
            Color::Named(NamedColor::DimCyan) => dim(6),
            Color::Named(NamedColor::DimWhite) => dim(7),
            Color::Named(named) => self.theme.indexed(named as u8),
            Color::Indexed(index) => self.theme.indexed(index),
            Color::Spec(_) => unreachable!(),
        }
    }
}

fn rgb_to_hsla(color: Rgb) -> Hsla {
    rgb(((color.r as u32) << 16) | ((color.g as u32) << 8) | color.b as u32).into()
}

/// What 粘贴 sends for `item`: its text, as a paste. With an image and no
/// text, the Ctrl+V key (issue #181): Claude Code and Codex read an image
/// from the clipboard themselves when it is pressed, and nothing else
/// reaches them from a clipboard without text.
fn pasted(item: &ClipboardItem) -> Option<TerminalInput> {
    if let Some(text) = item.text() {
        return Some(TerminalInput::Paste(text));
    }
    item.entries()
        .iter()
        .any(|entry| matches!(entry, ClipboardEntry::Image(_)))
        .then(|| TerminalInput::Key(parse_keys("ctrl-v").expect("Ctrl+V is a key")))
}

#[cfg(test)]
pub(crate) fn encode_key(keystroke: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    encode_key_with_backspace(keystroke, mode, BackspaceKey::Delete)
}

fn encode_key_with_backspace(
    keystroke: &Keystroke,
    mode: TermMode,
    backspace: BackspaceKey,
) -> Option<Vec<u8>> {
    if keystroke.modifiers.platform {
        return None;
    }
    let kitty = mode.intersects(
        TermMode::DISAMBIGUATE_ESC_CODES
            | TermMode::REPORT_EVENT_TYPES
            | TermMode::REPORT_ALL_KEYS_AS_ESC,
    );
    if kitty && let Some(sequence) = encode_kitty_key(keystroke) {
        return Some(sequence);
    }
    let modifiers = keystroke.modifiers;
    let key = keystroke.key.as_str();
    let modifier = 1
        + u8::from(modifiers.shift)
        + u8::from(modifiers.alt) * 2
        + u8::from(modifiers.control) * 4;
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    if let Some(sequence) = encode_named_key(key, modifier, app_cursor, kitty) {
        return Some(sequence);
    }
    let mut sequence = match key {
        "enter" => vec![b'\r'],
        "tab" if modifiers.shift => b"\x1b[Z".to_vec(),
        "tab" => vec![b'\t'],
        "backspace" if modifiers.control && backspace == BackspaceKey::Backspace => vec![0x7f],
        "backspace" => backspace.bytes().to_vec(),
        "escape" => vec![0x1b],
        _ if modifiers.control => {
            let character = keystroke.key_char.as_deref().unwrap_or(key);
            let byte = character.as_bytes().first().copied()?;
            match byte.to_ascii_lowercase() {
                b'a'..=b'z' => vec![byte.to_ascii_lowercase() - b'a' + 1],
                b' ' | b'@' => vec![0],
                b'[' => vec![0x1b],
                b'\\' => vec![0x1c],
                b']' => vec![0x1d],
                b'^' => vec![0x1e],
                b'_' => vec![0x1f],
                b'?' => vec![0x7f],
                _ => return None,
            }
        }
        _ if modifiers.alt => keystroke.key_char.as_ref()?.as_bytes().to_vec(),
        _ => return None,
    };
    if modifiers.alt {
        sequence.insert(0, 0x1b);
    }
    Some(sequence)
}

/// The arrows, Home and End, the editing keys and F1–F12, as xterm sends
/// them and `xterm-256color`'s terminfo tells programs: with modifiers, one
/// sequence carrying them as `modifier` (Shift 2, Alt 3, Ctrl 5, added up),
/// so Shift+F5 is `CSI 15;2~`, Midnight Commander's copy under a new name
/// (issue #145). Dropping them sent Ctrl+F5 as F5. `None` for other keys.
fn encode_named_key(key: &str, modifier: u8, app_cursor: bool, kitty: bool) -> Option<Vec<u8>> {
    let modified = modifier > 1;
    // `CSI 1;m A`; alone `SS3 A` where `ss3`, else `CSI A`.
    let letter = |final_byte: char, ss3: bool| {
        if modified {
            format!("\x1b[1;{modifier}{final_byte}")
        } else if ss3 {
            format!("\x1bO{final_byte}")
        } else {
            format!("\x1b[{final_byte}")
        }
    };
    let tilde = |number: u8| {
        if modified {
            format!("\x1b[{number};{modifier}~")
        } else {
            format!("\x1b[{number}~")
        }
    };
    let sequence = match key {
        "up" => letter('A', app_cursor),
        "down" => letter('B', app_cursor),
        "right" => letter('C', app_cursor),
        "left" => letter('D', app_cursor),
        // As xterm: zsh with oh-my-zsh turns the mode on and binds only
        // these, terminfo's khome and kend (#70).
        "home" => letter('H', app_cursor),
        "end" => letter('F', app_cursor),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => letter('P', true),
        "f2" => letter('Q', true),
        // The kitty keyboard protocol numbers F3: its `CSI 1;m R` reads as
        // the answer to a cursor position query.
        "f3" if kitty && modified => tilde(13),
        "f3" => letter('R', true),
        "f4" => letter('S', true),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        _ => return None,
    };
    Some(sequence.into_bytes())
}

/// A key as the kitty keyboard protocol tells it apart, once a program
/// asked for that: `CSI code ; modifiers u` for Esc, and for Enter, Tab,
/// Backspace, the space bar and characters typed with modifiers other than
/// Shift alone. Shift+Enter, which otherwise sends what Enter does, is how
/// Claude Code takes a new line. Every other key goes as it does without
/// the protocol, which the protocol keeps: plain Enter still runs `reset`
/// after a program that left the protocol on.
///
/// Only what the protocol's first flag asks for, and only presses: a
/// program asking for more gets this much and reads the rest as it would
/// without the protocol.
fn encode_kitty_key(keystroke: &Keystroke) -> Option<Vec<u8>> {
    let modifiers = keystroke.modifiers;
    let (code, text) = match keystroke.key.as_str() {
        "escape" => (27, false),
        "enter" => (13, false),
        "tab" => (9, false),
        "backspace" => (127, false),
        "space" => (32, true),
        key => {
            let mut characters = key.chars();
            let character = characters.next()?;
            if characters.next().is_some() {
                // A named key: arrows, F1… go as they do without the protocol.
                return None;
            }
            // Letters by their lowercase, as the protocol numbers them.
            (u32::from(character.to_ascii_lowercase()), true)
        }
    };
    let modified = modifiers.control || modifiers.alt || (modifiers.shift && !text);
    if !modified && code != 27 {
        return None;
    }
    let modifier = 1
        + u8::from(modifiers.shift)
        + u8::from(modifiers.alt) * 2
        + u8::from(modifiers.control) * 4;
    Some(
        if modifier == 1 {
            format!("\x1b[{code}u")
        } else {
            format!("\x1b[{code};{modifier}u")
        }
        .into_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::term::TermMode;
    use alacritty_terminal::term::cell::Flags;
    use gpui_kit::{Bounds, FontStyle, FontWeight, Keystroke, ScrollDelta, font, point, px, size};

    use super::{
        BackspaceKey, ScrollAccumulator, ScrollTarget, encode_key, encode_key_with_backspace,
        grid_point, painted_cell_text, preedit_caret_position, preedit_cell_layouts, terminal_font,
    };

    fn key(source: &str) -> Keystroke {
        crate::app::parse_keys(source).unwrap()
    }

    #[test]
    fn alt_selects_blocks_without_changing_plain_word_and_line_selection() {
        use alacritty_terminal::selection::SelectionType;
        use gpui_kit::Modifiers;

        for (count, expected) in [
            (1, SelectionType::Simple),
            (2, SelectionType::Semantic),
            (3, SelectionType::Lines),
        ] {
            assert_eq!(
                super::text_selection_type(count, Modifiers::none()),
                expected
            );
            assert_eq!(
                super::text_selection_type(
                    count,
                    Modifiers {
                        alt: true,
                        ..Modifiers::none()
                    }
                ),
                SelectionType::Block,
            );
        }
    }

    #[test]
    fn enter_reconnects_and_space_closes_only_on_a_fresh_plain_key_once_stopped() {
        use super::{EndedKey, ended_key};

        let stopped = super::TerminalLifecycle::Exited {
            code: 0,
            signal: None,
        };
        let event = gpui_kit::KeyDownEvent {
            keystroke: key("enter"),
            is_held: false,
            prefer_character_input: false,
        };
        assert_eq!(ended_key(&event, &stopped), Some(EndedKey::Reconnect));
        assert_eq!(
            ended_key(&event, &super::TerminalLifecycle::Failed("offline".into())),
            Some(EndedKey::Reconnect)
        );
        let mut space = event.clone();
        space.keystroke = key("space");
        assert_eq!(ended_key(&space, &stopped), Some(EndedKey::Close));
        for state in [
            super::TerminalLifecycle::Starting,
            super::TerminalLifecycle::Running,
            super::TerminalLifecycle::Closing,
        ] {
            assert_eq!(ended_key(&event, &state), None);
            assert_eq!(ended_key(&space, &state), None);
        }
        for name in [
            "shift-enter",
            "ctrl-enter",
            "alt-enter",
            "cmd-enter",
            "shift-space",
            "ctrl-space",
            "a",
        ] {
            let mut modified = event.clone();
            modified.keystroke = key(name);
            assert_eq!(ended_key(&modified, &stopped), None, "{name}");
        }
        let mut held = space.clone();
        held.is_held = true;
        assert_eq!(ended_key(&held, &stopped), None);
        let mut character_input = event;
        character_input.prefer_character_input = true;
        assert_eq!(ended_key(&character_input, &stopped), None);
    }

    #[test]
    fn encodes_control_and_cursor_keys() {
        assert_eq!(
            encode_key(&key("ctrl-c"), TermMode::default()),
            Some(vec![3])
        );
        assert_eq!(
            encode_key(&key("up"), TermMode::APP_CURSOR),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key(&key("shift-up"), TermMode::default()),
            Some(b"\x1b[1;2A".to_vec())
        );
    }

    #[test]
    fn home_and_end_follow_the_cursor_key_mode() {
        for (name, normal, application) in [
            ("home", b"\x1b[H", b"\x1bOH"),
            ("end", b"\x1b[F", b"\x1bOF"),
        ] {
            assert_eq!(
                encode_key(&key(name), TermMode::default()),
                Some(normal.to_vec())
            );
            assert_eq!(
                encode_key(&key(name), TermMode::APP_CURSOR),
                Some(application.to_vec())
            );
        }
        // With a modifier the mode makes no difference, as for the arrows.
        assert_eq!(
            encode_key(&key("shift-home"), TermMode::APP_CURSOR),
            Some(b"\x1b[1;2H".to_vec())
        );
    }

    /// As `xterm-256color`'s terminfo has them (`infocmp -1`), which
    /// programs such as Midnight Commander read (issue #145).
    #[test]
    fn function_and_editing_keys_carry_their_modifiers() {
        for (name, sequence) in [
            ("f1", "\x1bOP"),
            ("f5", "\x1b[15~"),
            ("insert", "\x1b[2~"),
            ("shift-f1", "\x1b[1;2P"),        // kf13
            ("shift-f3", "\x1b[1;2R"),        // kf15
            ("shift-f4", "\x1b[1;2S"),        // kf16
            ("shift-f5", "\x1b[15;2~"),       // kf17
            ("shift-f6", "\x1b[17;2~"),       // kf18
            ("ctrl-f5", "\x1b[15;5~"),        // kf29
            ("alt-f5", "\x1b[15;3~"),         // kf53, no Esc before it
            ("ctrl-shift-f12", "\x1b[24;6~"), // kf48
            ("shift-insert", "\x1b[2;2~"),    // kIC
            ("shift-delete", "\x1b[3;2~"),    // kDC
            ("ctrl-delete", "\x1b[3;5~"),     // kDC5
            ("shift-pageup", "\x1b[5;2~"),    // kPRV
            ("shift-pagedown", "\x1b[6;2~"),  // kNXT
            ("alt-up", "\x1b[1;3A"),          // kUP3
        ] {
            assert_eq!(
                encode_key(&key(name), TermMode::default()),
                Some(sequence.as_bytes().to_vec()),
                "{name}"
            );
        }
        // The kitty protocol numbers F3, whose letter form reads as a
        // cursor position; the rest go as they do without it.
        let kitty = TermMode::DISAMBIGUATE_ESC_CODES;
        for (name, sequence) in [
            ("shift-f3", "\x1b[13;2~"),
            ("f3", "\x1bOR"),
            ("shift-f5", "\x1b[15;2~"),
            ("ctrl-f1", "\x1b[1;5P"),
        ] {
            assert_eq!(
                encode_key(&key(name), kitty),
                Some(sequence.as_bytes().to_vec()),
                "{name}"
            );
        }
    }

    #[test]
    fn keys_are_told_apart_once_a_program_asks() {
        let kitty = TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALTERNATE_KEYS;
        for (name, sequence) in [
            ("shift-enter", "\x1b[13;2u"),
            ("alt-enter", "\x1b[13;3u"),
            ("ctrl-enter", "\x1b[13;5u"),
            ("escape", "\x1b[27u"),
            ("shift-tab", "\x1b[9;2u"),
            ("alt-backspace", "\x1b[127;3u"),
            ("ctrl-space", "\x1b[32;5u"),
            ("ctrl-c", "\x1b[99;5u"),
            ("ctrl-shift-a", "\x1b[97;6u"),
            ("alt-b", "\x1b[98;3u"),
        ] {
            assert_eq!(
                encode_key(&key(name), kitty),
                Some(sequence.as_bytes().to_vec()),
                "{name}"
            );
        }
        // What only one key sends goes as it does without the protocol.
        for (name, sequence) in [
            ("enter", "\r"),
            ("tab", "\t"),
            ("backspace", "\x7f"),
            ("up", "\x1b[A"),
            ("shift-up", "\x1b[1;2A"),
            ("pagedown", "\x1b[6~"),
        ] {
            assert_eq!(
                encode_key(&key(name), kitty),
                Some(sequence.as_bytes().to_vec()),
                "{name}"
            );
        }
        // Text is typed, Shift or not.
        for name in ["a", "shift-a", "space", "shift-space"] {
            assert_eq!(encode_key(&key(name), kitty), None, "{name}");
        }
        // Without the protocol Shift+Enter is Enter, as everywhere.
        assert_eq!(
            encode_key(&key("shift-enter"), TermMode::default()),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_key(&key("alt-enter"), TermMode::default()),
            Some(b"\x1b\r".to_vec())
        );
    }

    #[test]
    fn backspace_sends_what_the_host_says() {
        use crate::host::Backspace;
        let sent = |name: &str, backspace| {
            encode_key_with_backspace(
                &key(name),
                TermMode::default(),
                match backspace {
                    Backspace::Delete => BackspaceKey::Delete,
                    Backspace::ControlH => BackspaceKey::Backspace,
                },
            )
        };
        assert_eq!(sent("backspace", Backspace::Delete), Some(vec![0x7f]));
        assert_eq!(sent("ctrl-backspace", Backspace::Delete), Some(vec![0x7f]));
        assert_eq!(
            sent("alt-backspace", Backspace::Delete),
            Some(vec![0x1b, 0x7f])
        );
        assert_eq!(sent("backspace", Backspace::ControlH), Some(vec![0x08]));
        assert_eq!(
            sent("ctrl-backspace", Backspace::ControlH),
            Some(vec![0x7f])
        );
        assert_eq!(
            sent("alt-backspace", Backspace::ControlH),
            Some(vec![0x1b, 0x08])
        );
    }

    #[test]
    fn serial_backspace_matches_the_device() {
        for (backspace, expected) in [
            (BackspaceKey::Backspace, b"\x08".as_slice()),
            (BackspaceKey::Delete, b"\x7f".as_slice()),
            (BackspaceKey::Vt220, b"\x1b[3~".as_slice()),
        ] {
            assert_eq!(
                encode_key_with_backspace(&key("backspace"), TermMode::default(), backspace),
                Some(expected.to_vec())
            );
        }
    }

    #[test]
    fn leaves_platform_shortcuts_for_actions() {
        assert_eq!(encode_key(&key("cmd-t"), TermMode::default()), None);
    }

    #[test]
    fn wide_character_spacers_keep_their_grid_column() {
        assert_eq!(painted_cell_text("你", Flags::WIDE_CHAR), "你");
        assert_eq!(painted_cell_text("", Flags::WIDE_CHAR_SPACER), " ");
        assert_eq!(painted_cell_text("", Flags::LEADING_WIDE_CHAR_SPACER), " ");
        assert_eq!(painted_cell_text("secret", Flags::HIDDEN), " ");
    }

    #[test]
    fn visible_cell_text_is_not_rewritten_as_a_space() {
        for text in [
            " ", "中", "cite", "\u{e200}", "\u{e201}", "\u{e202}", "\u{e0b0}", "\u{f120}",
            "\u{f015}", " \u{301}",
        ] {
            assert_eq!(painted_cell_text(text, Flags::empty()), text);
        }
    }

    #[test]
    fn legacy_bold_black_keeps_meter_values_visible() {
        use alacritty_terminal::event::VoidListener;
        use alacritty_terminal::index::{Column, Line};
        use alacritty_terminal::term::{Config, Term};
        use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
        use gpui_kit::component::ThemeMode;

        use super::{TerminalPalette, TerminalSize, TerminalTheme};

        let size = TerminalSize::new(20, 2, 8, 16);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        Processor::<StdSyncHandler>::new().advance(
            &mut term,
            b"\x1b[1;30;40m 12.3%\x1b[0m]\x1b[1;30m7\x1b[0;32;40mX\x1b[30;40mY\
              \x1b[0;37;40m 5.3%",
        );
        let colors = std::array::from_fn(|index| term.colors()[index]);
        let row = &term.grid()[Line(0)];
        for theme in [
            TerminalTheme::default_for(ThemeMode::Dark),
            TerminalTheme::default_for(ThemeMode::Light),
            TerminalTheme::find("everforest-light").unwrap(),
        ] {
            let palette = TerminalPalette {
                foreground: theme.foreground(),
                background: theme.background(),
                cursor: theme.cursor(),
                selection: theme.selection(),
                theme: theme.clone(),
            };
            let cell_colors = |column| {
                let cell = &row[Column(column)];
                palette.cell_colors(cell.fg, cell.bg, cell.flags, &colors)
            };
            for (column, character) in " 12.3%]7".chars().enumerate() {
                assert_eq!(row[Column(column)].c, character);
                let foreground = if character == ']' {
                    theme.foreground()
                } else {
                    theme.indexed(8)
                };
                assert_eq!(cell_colors(column), (foreground, theme.background()));
            }
            assert_ne!(theme.indexed(8), theme.background());
            assert_eq!(cell_colors(8), (theme.indexed(2), theme.background()));
            assert_eq!(cell_colors(9), (theme.indexed(0), theme.background()));
            for (column, character) in " 5.3%".chars().enumerate() {
                let column = column + 10;
                assert_eq!(row[Column(column)].c, character);
                assert_eq!(cell_colors(column), (theme.indexed(7), theme.background()));
            }
        }
    }

    #[test]
    fn xshell_bold_colors_and_application_overrides_are_respected() {
        use alacritty_terminal::term::color::COUNT;
        use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
        let text = include_str!("../../tests/fixtures/xshell/3024 Day.xcs")
            .replace("text(bold)=4a4543", "text(bold)=123456");
        let theme = crate::terminal::import_xshell_schemes(text.as_bytes())
            .unwrap()
            .remove(0);
        let palette = super::TerminalPalette {
            foreground: theme.foreground(),
            background: theme.background(),
            cursor: theme.cursor(),
            selection: theme.selection(),
            theme,
        };
        let mut overrides = [None; COUNT];
        let colors = |foreground, flags, overrides: &[Option<Rgb>; COUNT]| {
            palette.cell_colors(
                foreground,
                Color::Named(NamedColor::Background),
                flags,
                overrides,
            )
        };
        assert_eq!(
            colors(
                Color::Named(NamedColor::Foreground),
                Flags::BOLD,
                &overrides
            )
            .0,
            gpui_kit::Hsla::from(gpui_kit::rgb(0x123456))
        );
        assert_eq!(
            colors(Color::Named(NamedColor::Red), Flags::BOLD, &overrides).0,
            gpui_kit::Hsla::from(gpui_kit::rgb(0xdb2d20))
        );
        assert_eq!(
            colors(Color::Indexed(1), Flags::empty(), &overrides).0,
            gpui_kit::Hsla::from(gpui_kit::rgb(0xe8bbd0))
        );
        overrides[NamedColor::Foreground as usize] = Some(Rgb { r: 4, g: 5, b: 6 });
        assert_eq!(
            colors(
                Color::Named(NamedColor::Foreground),
                Flags::BOLD,
                &overrides
            )
            .0,
            gpui_kit::Hsla::from(gpui_kit::rgb(0x040506))
        );
        assert_eq!(
            colors(
                Color::Spec(Rgb { r: 7, g: 8, b: 9 }),
                Flags::BOLD,
                &overrides
            )
            .0,
            gpui_kit::Hsla::from(gpui_kit::rgb(0x070809))
        );
    }

    #[test]
    fn ansi_bold_does_not_accidentally_make_text_italic() {
        let bold = terminal_font(font("Menlo"), Flags::BOLD);
        assert_eq!(bold.weight, FontWeight::BOLD);
        assert_eq!(bold.style, FontStyle::Normal);

        let italic = terminal_font(font("Menlo"), Flags::ITALIC);
        assert_eq!(italic.weight, FontWeight::NORMAL);
        assert_eq!(italic.style, FontStyle::Italic);
    }

    #[test]
    fn grid_hit_testing_clamps_to_viewport_and_applies_scrollback_offset() {
        let bounds = Bounds::new(point(px(10.), px(20.)), size(px(80.), px(40.)));
        let (top_left, left_side) =
            grid_point(point(px(0.), px(0.)), bounds, px(10.), px(20.), 3, 8, 2);
        assert_eq!(top_left.line.0, -3);
        assert_eq!(top_left.column.0, 0);
        assert_eq!(left_side, alacritty_terminal::index::Side::Left);

        let (bottom_right, right_side) =
            grid_point(point(px(200.), px(200.)), bounds, px(10.), px(20.), 3, 8, 2);
        assert_eq!(bottom_right.line.0, -2);
        assert_eq!(bottom_right.column.0, 7);
        assert_eq!(right_side, alacritty_terminal::index::Side::Right);
    }

    #[test]
    fn pixel_scrolling_accumulates_full_lines_and_resets_between_modes() {
        let mut accumulator = ScrollAccumulator::default();
        assert_eq!(
            accumulator.consume(
                ScrollDelta::Pixels(point(px(0.), px(4.))),
                px(10.),
                ScrollTarget::History,
            ),
            0
        );
        assert_eq!(
            accumulator.consume(
                ScrollDelta::Pixels(point(px(0.), px(7.))),
                px(10.),
                ScrollTarget::History,
            ),
            1
        );
        assert_eq!(
            accumulator.consume(
                ScrollDelta::Pixels(point(px(0.), px(-12.))),
                px(10.),
                ScrollTarget::History,
            ),
            -1
        );

        assert_eq!(
            accumulator.consume(
                ScrollDelta::Pixels(point(px(0.), px(9.))),
                px(10.),
                ScrollTarget::AlternateScreen,
            ),
            0
        );
        assert_eq!(
            accumulator.consume(
                ScrollDelta::Pixels(point(px(0.), px(2.))),
                px(10.),
                ScrollTarget::AlternateScreen,
            ),
            1
        );
    }

    #[test]
    fn preedit_layout_uses_utf16_ranges_and_terminal_cell_widths() {
        let layouts = preedit_cell_layouts("a你e\u{301}😀");
        assert_eq!(layouts.len(), 4);
        assert_eq!(layouts[0].width, 1);
        assert_eq!(layouts[1].width, 2);
        assert_eq!(layouts[1].utf16_range, 1..2);
        assert_eq!(layouts[2].text, "e\u{301}");
        assert_eq!(layouts[2].utf16_range, 2..4);
        assert_eq!(layouts[3].width, 2);
        assert_eq!(layouts[3].utf16_range, 4..6);

        assert_eq!(preedit_caret_position(&layouts, 2, 2, 3, 5), (0, 4));
        assert_eq!(preedit_caret_position(&layouts, 6, 2, 3, 5), (3, 4));
    }
}
