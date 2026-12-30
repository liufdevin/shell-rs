//! 终端: shared terminal emulation, transports and Dock panels.

mod background;
mod box_drawing;
mod broadcast;
mod cmder;
mod command_group;
mod command_history;
mod command_terminal;
#[cfg(any(windows, test))]
mod conpty_startup;
mod directory;
mod directory_setup;
mod encoding;
mod engine;
mod environment;
mod exec;
mod font;
mod highlight;
mod htop_hint;
mod input;
mod kept_output;
mod links;
mod local_pty;
mod local_shell;
mod local_terminal_panel;
mod log_filter;
mod model;
mod mouse;
mod notices;
mod plain_text;
mod prompt_line;
mod run;
mod scrollbar;
mod search;
mod serial_tools;
mod session_io;
mod shell_query;
mod terminal_panel;
mod terminal_view;
mod theme;
mod timestamps;
mod transport;
mod vi_file;
mod zmodem;

pub use background::{BackgroundImage, TerminalBackground};
pub(crate) use broadcast::BroadcastSelection;
pub use cmder::Cmder;
pub(crate) use command_group::CommandGroupStatus;
pub(crate) use command_history::{CommandHistory, SharedCommandHistory};
pub(crate) use command_terminal::command_terminal_factory_with_history;
pub use command_terminal::{SshCommand, command_terminal_factory};
pub use directory::ReportedDirectory;
pub use directory_setup::{
    FollowCheck, FollowSetup, check_command as directory_check_command,
    install_command as directory_install_command, installed as directory_installed,
    parse_check as parse_directory_check,
};
pub(crate) use encoding::{TerminalDecoder, encode_input, encode_secret};
pub use engine::{TerminalCell, TerminalEngine, TerminalEvent, TerminalSnapshot};
pub(crate) use environment::strip_launcher_vars;
pub use exec::{ExecTarget, exec_answer};
pub use font::{
    DEFAULT_FONT_SIZE, DEFAULT_LINE_HEIGHT, FONT_SIZE_RANGE, LINE_HEIGHT_RANGE, TerminalFont,
    TerminalFontPreview, is_font_installed, monospace_font_families, system_font_families,
};
pub use highlight::{
    HighlightColor, HighlightRule, HighlightSet, PatternError, TerminalHighlights, default_rules,
};
pub use input::{TerminalInput, TerminalInputEvent};
pub use kept_output::KEPT_LINES;
pub use local_pty::LocalPtyTransportProvider;
pub use local_shell::{
    LocalLaunch, LocalShell, LocalTerminalKind, LocalTerminalStart, command_words,
    default_shell_name, installed_shells, quote_word,
};
pub use local_terminal_panel::{LocalTerminalPanel, LocalTerminalPanelEvent, SavedName};
pub use model::TerminalTabIndicators;
pub use model::{
    LocalTerminalId, MiddleClick, RemoteTerminalId, RightClick, TerminalCursorStyle,
    TerminalInteraction, TerminalLifecycle, TerminalSize, TerminalStatus, WideColumns, WideScope,
    WideTerminalSettings,
};
pub use notices::TerminalNotice;
pub use plain_text::TerminalText;
pub(crate) use prompt_line::PromptLine;
pub use run::{
    BusyReason, RunContext, RunEvent, RunFailure, RunHandle, RunProgress, RunShell, RunTiming,
    TerminalRun,
};
pub use search::{SearchDirection, SearchMark, SearchPosition, TerminalFindOption};
pub use session_io::default_log_directory;
pub use session_io::{
    BackspaceKey, SerialDataModes, SerialPreferences, TerminalConnectionSettings,
};
pub(crate) use shell_query::Shell as ShellQuery;
pub(crate) use terminal_panel::TerminalCopy;
pub use terminal_panel::{TerminalPanel, TerminalPanelEvent};
pub use terminal_view::{
    ComposePaneShown, TERMINAL_FIND_KEY_CONTEXT, TERMINAL_KEY_CONTEXT, TerminalMenuItems,
    TerminalView,
};
pub(crate) use terminal_view::{SendBackTab, terminal_key_bindings};
pub(crate) use theme::parse_mobaxterm_schemes;
pub use theme::{TerminalColors, TerminalTheme, import_xshell_schemes};
pub use timestamps::LineTimestamp;
pub(crate) use transport::ActiveSerialExchange;
pub(crate) use transport::MONITOR_PAUSED;
pub(crate) use transport::send_event;
pub use transport::{
    BackgroundCommand, ChannelStream, ExecChannelRequest, ExecEnd, ExecLimits, ExecOutcome,
    ExecRequest, ExecResult, FixedLocalTerminalTransportProvider,
    FixedRemoteTerminalTransportProvider, FixedSerialTerminalTransportProvider,
    FixedTelnetTerminalTransportProvider, HostTerminalTransports, KeptBytes,
    LocalTerminalTransportProvider, RemoteTerminalTransportProvider, SerialExchangeEnd,
    SerialExchangeOutcome, SerialExchangeRequest, SerialExpect, SerialTerminalTransportProvider,
    SftpChannel, SftpChannelRequest, SharedLocalTerminalTransportProvider,
    SharedRemoteTerminalTransportProvider, SharedSerialTerminalTransportProvider,
    SharedTelnetTerminalTransportProvider, SharedTerminalTransportFactory,
    TelnetTerminalTransportProvider, TerminalChannels, TerminalTransport, TerminalTransportCommand,
    TerminalTransportEvent, TerminalTransportFactory,
};
pub use zmodem::{ZmodemDirection, ZmodemReply};
pub(crate) fn encode_serial_tool(
    encoding: crate::host::TerminalEncoding,
    text: &str,
    hex: bool,
) -> Result<Vec<u8>, gpui_kit::SharedString> {
    if text.len() > serial_tools::MESSAGE_LIMIT {
        return Err(crate::i18n::t!("serial.tool.invalid_data"));
    }
    let bytes = if hex {
        session_io::decode_hex(text)?
    } else {
        encoding::encode_input(encoding, text.as_bytes().to_vec())?
    };
    if bytes.is_empty() || bytes.len() > serial_tools::MESSAGE_LIMIT {
        return Err(crate::i18n::t!("serial.tool.invalid_data"));
    }
    Ok(bytes)
}
