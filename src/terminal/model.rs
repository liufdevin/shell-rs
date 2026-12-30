use std::fmt;

use alacritty_terminal::grid::Dimensions;
use gpui_kit::{App, Global, SharedString};
use serde::{Deserialize, Serialize};

use crate::i18n::t;

/// Stable identity for one local-terminal tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LocalTerminalId(pub u64);

/// Stable identity for one remote-terminal connection and its Dock tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RemoteTerminalId(pub u64);

/// The dimensions shared by the emulator and a terminal transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalSize {
    columns: usize,
    rows: usize,
    cell_width: u16,
    cell_height: u16,
}

impl TerminalSize {
    pub const DEFAULT: Self = Self::new(80, 24, 8, 16);

    pub const fn new(columns: usize, rows: usize, cell_width: u16, cell_height: u16) -> Self {
        Self {
            columns,
            rows,
            cell_width,
            cell_height,
        }
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn cell_width(&self) -> u16 {
        self.cell_width
    }

    pub fn cell_height(&self) -> u16 {
        self.cell_height
    }
}

impl Dimensions for TerminalSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// Process state shown by the terminal panel and the workspace status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalLifecycle {
    Starting,
    Running,
    Exited { code: u32, signal: Option<String> },
    Failed(String),
    Closing,
}

impl TerminalLifecycle {
    pub fn accepts_input(&self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn label(&self) -> SharedString {
        match self {
            Self::Starting => t!("terminal.lifecycle.starting"),
            Self::Running => t!("terminal.lifecycle.running"),
            Self::Exited { .. } => t!("terminal.lifecycle.exited"),
            Self::Failed(_) => t!("terminal.lifecycle.failed"),
            Self::Closing => t!("terminal.lifecycle.closing"),
        }
    }
}

impl fmt::Display for TerminalLifecycle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Exited {
                code,
                signal: Some(signal),
            } => t!(
                "terminal.lifecycle.exited_signal",
                signal = signal,
                code = code
            ),
            Self::Exited { code, signal: None } => {
                t!("terminal.lifecycle.exited_code", code = code)
            }
            Self::Failed(error) => t!("terminal.lifecycle.failed_with", error = error),
            state => state.label(),
        };
        formatter.write_str(&text)
    }
}

/// What the window's status bar shows of a terminal: whether it runs, and
/// how many columns and rows its screen has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalStatus {
    lifecycle: TerminalLifecycle,
    columns: usize,
    rows: usize,
    wide_visible_columns: Option<usize>,
    encoding: crate::host::TerminalEncoding,
}

impl TerminalStatus {
    pub fn new(lifecycle: TerminalLifecycle, columns: usize, rows: usize) -> Self {
        Self {
            lifecycle,
            columns,
            rows,
            wide_visible_columns: None,
            encoding: crate::host::TerminalEncoding::default(),
        }
    }

    pub fn lifecycle(&self) -> &TerminalLifecycle {
        &self.lifecycle
    }

    pub(super) fn with_encoding(mut self, encoding: crate::host::TerminalEncoding) -> Self {
        self.encoding = encoding;
        self
    }

    pub fn encoding(&self) -> crate::host::TerminalEncoding {
        self.encoding
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    /// How many full columns fit in the viewport when wide mode is active.
    pub fn wide_visible_columns(&self) -> Option<usize> {
        self.wide_visible_columns
    }

    pub(super) fn with_wide_viewport(mut self, visible: usize) -> Self {
        self.wide_visible_columns = Some(visible.min(self.columns));
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WideScope {
    #[default]
    All,
    Serial,
    Ssh,
    Local,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WideColumns {
    Auto,
    #[serde(rename = "160")]
    Col160,
    #[serde(rename = "200")]
    Col200,
    #[default]
    #[serde(rename = "240")]
    Col240,
    #[serde(rename = "320")]
    Col320,
    Custom,
}

/// Defaults for new terminals and layout preferences shared by wide tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WideTerminalSettings {
    pub enabled: bool,
    pub scope: WideScope,
    pub columns: WideColumns,
    pub custom_columns: usize,
    pub auto_fit: bool,
}

impl Default for WideTerminalSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            scope: WideScope::default(),
            columns: WideColumns::default(),
            custom_columns: 240,
            auto_fit: false,
        }
    }
}

impl Global for WideTerminalSettings {}

impl WideTerminalSettings {
    pub(crate) const RANGE: std::ops::RangeInclusive<usize> = 80..=512;

    pub(super) fn current(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }

    pub(super) fn starts_wide(self, protocol: Option<crate::host::ProtocolKind>) -> bool {
        use crate::host::ProtocolKind;
        self.enabled
            && match self.scope {
                WideScope::All => true,
                WideScope::Serial => protocol == Some(ProtocolKind::Serial),
                WideScope::Ssh => protocol == Some(ProtocolKind::Ssh),
                WideScope::Local => protocol.is_none(),
            }
    }

    pub(super) fn initial_size(self) -> TerminalSize {
        TerminalSize {
            columns: self.minimum(TerminalSize::DEFAULT.columns()),
            ..TerminalSize::DEFAULT
        }
    }

    pub(super) fn minimum(self, visible: usize) -> usize {
        match self.columns {
            WideColumns::Auto => visible.max(160).next_multiple_of(40),
            WideColumns::Col160 => 160,
            WideColumns::Col200 => 200,
            WideColumns::Col240 => 240,
            WideColumns::Col320 => 320,
            WideColumns::Custom => self.custom_columns,
        }
    }
}

/// 终端 → 终端交互: mouse behavior and the default cursor. A
/// global, set from the settings, because terminals do not depend on them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct TerminalInteraction {
    /// 选中复制: what a selection takes in goes to the clipboard once the
    /// mouse lets go. Off until the user turns it on.
    pub copy_on_select: bool,
    /// 右键行为.
    pub right_click: RightClick,
    pub middle_click: MiddleClick,
    /// The default shape; a terminal program can request its own.
    pub cursor_style: TerminalCursorStyle,
    /// Blink by default, unless a program chooses otherwise.
    pub cursor_blinking: bool,
    pub hide_ai_citations: bool,
}

impl Default for TerminalInteraction {
    fn default() -> Self {
        Self {
            copy_on_select: false,
            right_click: RightClick::default(),
            middle_click: MiddleClick::default(),
            cursor_style: TerminalCursorStyle::default(),
            cursor_blinking: true,
            hide_ai_citations: false,
        }
    }
}

impl Global for TerminalInteraction {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalTabIndicators {
    enabled: bool,
}

impl Global for TerminalTabIndicators {}

impl TerminalTabIndicators {
    pub fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    pub(super) fn is_enabled(cx: &App) -> bool {
        cx.try_global::<Self>()
            .is_none_or(|settings| settings.enabled)
    }
}

impl TerminalInteraction {
    /// What the terminals do now.
    pub fn current(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }
}

/// The cursor shapes offered in 终端交互, stored by key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalCursorStyle {
    #[default]
    Block,
    Underline,
    Beam,
}

impl TerminalCursorStyle {
    pub(crate) fn shape(self) -> alacritty_terminal::vte::ansi::CursorShape {
        use alacritty_terminal::vte::ansi::CursorShape;
        match self {
            Self::Block => CursorShape::Block,
            Self::Underline => CursorShape::Underline,
            Self::Beam => CursorShape::Beam,
        }
    }
}

/// What right-clicking in a terminal does. A program that asked for the
/// mouse never hears the right button.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RightClick {
    /// 无动作.
    Nothing,
    /// 粘贴: the clipboard, as ⌘V does.
    Paste,
    Enter,
    /// 显示菜单: copy, paste, find, clear and the owner's commands.
    #[default]
    Menu,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MiddleClick {
    #[default]
    Application,
    Nothing,
    Paste,
    Enter,
}

#[cfg(test)]
mod wide_terminal_tests {
    use super::{WideColumns, WideScope, WideTerminalSettings};
    use crate::host::ProtocolKind::{Serial, Ssh, Telnet};

    #[test]
    fn wide_terminal_scope_and_automatic_columns() {
        let mut settings = WideTerminalSettings::default();
        assert!(!settings.starts_wide(Some(Serial)));
        assert_eq!(settings.initial_size().columns(), 240);
        settings.enabled = true;
        for protocol in [None, Some(Serial), Some(Ssh), Some(Telnet)] {
            for (scope, applies) in [
                (WideScope::All, true),
                (WideScope::Local, protocol.is_none()),
                (WideScope::Serial, protocol == Some(Serial)),
                (WideScope::Ssh, protocol == Some(Ssh)),
            ] {
                settings.scope = scope;
                assert_eq!(settings.starts_wide(protocol), applies);
            }
        }
        settings.columns = WideColumns::Auto;
        assert_eq!(settings.initial_size().columns(), 160);
        assert_eq!(settings.minimum(165), 200);
        assert_eq!(settings.minimum(240), 240);
        assert_eq!(settings.minimum(321), 360);
    }
}
