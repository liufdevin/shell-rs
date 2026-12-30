use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    separator::Separator,
    status_bar::StatusBar,
    tooltip::Tooltip,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app::CatalogIcon;
use crate::explorer::ExplorerStatus;
use crate::host::{COMMON_BAUD_RATES, ConnectionState, Host, TerminalEncoding};
use crate::i18n::t;
use crate::terminal::{TerminalLifecycle, TerminalPanel, TerminalStatus};

/// The active connection/process state on the left and terminal facts on the
/// right, ending in the size of the terminal in front, local or remote. With
/// no terminal in front there is no size to show.
#[derive(IntoElement)]
pub enum WorkspaceStatus {
    /// The remote terminal in front: its host as it took it, its own
    /// connection, and its state and size. The start page and the
    /// settings have none.
    Host(Option<(Host, ConnectionState)>, Option<TerminalStatus>),
    Local(TerminalStatus, bool),
    /// An SFTP tab: its own connection and what went wrong in it.
    Explorer(Option<Host>, ExplorerStatus),
    /// An editor: the connection of the SFTP tab a remote file goes through
    /// (none for a local file), then where the cursor is and how the file
    /// is encoded.
    Editor {
        remote: Option<(Option<Host>, ConnectionState)>,
        cursor: String,
        format: String,
    },
}

/// The icon for a connection state; a dropped one, like a problem, in red.
fn state_icon(state: ConnectionState, cx: &App) -> Icon {
    match state {
        ConnectionState::Connected => {
            Icon::new(IconName::CircleCheck).text_color(cx.theme().success)
        }
        ConnectionState::Connecting => {
            Icon::new(IconName::LoaderCircle).text_color(cx.theme().warning)
        }
        ConnectionState::Disconnected => {
            Icon::new(CatalogIcon::Unplug).text_color(cx.theme().danger)
        }
    }
}

/// 「已连接 web-01」: where the connection to `name` stands.
fn connection_text(state: ConnectionState, name: &str) -> SharedString {
    match state {
        ConnectionState::Disconnected => t!("workspace.status.disconnected_from", name = name),
        ConnectionState::Connecting => t!("workspace.status.connecting_to", name = name),
        ConnectionState::Connected => t!("workspace.status.connected_to", name = name),
    }
}

impl RenderOnce for WorkspaceStatus {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        self.with_context(None, None, None, cx)
    }
}

impl WorkspaceStatus {
    pub(super) fn with_context(
        self,
        system_info: Option<crate::monitor::MonitorStatus>,
        board: Option<AnyElement>,
        active_terminal: Option<Entity<TerminalPanel>>,
        cx: &App,
    ) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        // Red when something is wrong: a dropped connection, or an SFTP
        // tab's directory that could not be read.
        let mut alarming = false;
        // The right side: an editor tells its cursor and encoding instead
        // of the terminal's.
        let mut editor = None;
        let (text, icon, address, terminal): (
            SharedString,
            Icon,
            Option<String>,
            Option<TerminalStatus>,
        ) = match self {
            WorkspaceStatus::Editor {
                remote,
                cursor,
                format,
            } => {
                editor = Some((cursor, format));
                match remote {
                    Some((host, state)) => {
                        alarming = state == ConnectionState::Disconnected;
                        let name = host
                            .as_ref()
                            .map_or_else(|| "SFTP".into(), |host| host.name.clone());
                        (
                            connection_text(state, &name),
                            state_icon(state, cx),
                            host.map(|host| host.endpoint()),
                            None,
                        )
                    }
                    None => (
                        t!("workspace.status.local_file"),
                        Icon::new(CatalogIcon::Laptop).text_color(muted),
                        None,
                        None,
                    ),
                }
            }
            WorkspaceStatus::Host(active, terminal) => match active {
                Some((host, state)) => {
                    alarming = state == ConnectionState::Disconnected;
                    (
                        connection_text(state, &host.name),
                        state_icon(state, cx),
                        Some(host.endpoint()),
                        terminal,
                    )
                }
                None => (
                    ConnectionState::Disconnected.label(),
                    Icon::new(CatalogIcon::Unplug).text_color(muted),
                    None,
                    terminal,
                ),
            },
            WorkspaceStatus::Explorer(host, status) => {
                let name = host
                    .as_ref()
                    .map_or_else(|| "SFTP".into(), |host| host.name.clone());
                let state = connection_text(status.state, &name);
                let (text, icon) = match (status.state, status.problem) {
                    (ConnectionState::Disconnected, Some(problem)) => {
                        alarming = true;
                        (
                            t!("workspace.status.problem", state = state, problem = problem),
                            state_icon(status.state, cx),
                        )
                    }
                    // Connected, but a directory could not be read.
                    (ConnectionState::Connected, Some(problem)) => {
                        alarming = true;
                        (
                            problem,
                            Icon::new(IconName::CircleX).text_color(cx.theme().danger),
                        )
                    }
                    (now, _) => {
                        alarming = now == ConnectionState::Disconnected;
                        (state, state_icon(now, cx))
                    }
                };
                (text, icon, host.map(|host| host.endpoint()), None)
            }
            WorkspaceStatus::Local(status, command_terminal) => {
                let lifecycle = status.lifecycle();
                let icon = match lifecycle {
                    TerminalLifecycle::Running => {
                        Icon::new(IconName::CircleCheck).text_color(cx.theme().success)
                    }
                    TerminalLifecycle::Starting => {
                        Icon::new(IconName::LoaderCircle).text_color(cx.theme().warning)
                    }
                    TerminalLifecycle::Exited { .. }
                    | TerminalLifecycle::Failed(_)
                    | TerminalLifecycle::Closing => {
                        Icon::new(CatalogIcon::Terminal).text_color(muted)
                    }
                };
                (
                    if command_terminal {
                        match lifecycle {
                            TerminalLifecycle::Starting => t!("terminal.command.starting"),
                            TerminalLifecycle::Running => t!("terminal.command.title"),
                            TerminalLifecycle::Failed(_) => t!("terminal.command.failed"),
                            _ => t!("terminal.command.closed"),
                        }
                    } else {
                        match lifecycle {
                            TerminalLifecycle::Starting => t!("workspace.status.local_starting"),
                            TerminalLifecycle::Running => t!("workspace.status.local_running"),
                            TerminalLifecycle::Exited { .. } => t!("workspace.status.local_exited"),
                            TerminalLifecycle::Failed(_) => t!("workspace.status.local_failed"),
                            TerminalLifecycle::Closing => t!("workspace.status.local_closing"),
                        }
                    },
                    icon,
                    None,
                    Some(status),
                )
            }
        };

        let danger = cx.theme().danger;
        let has_system_info = system_info.is_some();
        let serial_baud_panel = active_terminal.as_ref().and_then(|panel| {
            let read = panel.read(cx);
            (read.host().is_serial() && read.lifecycle(cx) == TerminalLifecycle::Running).then(
                || {
                    let current = read
                        .host()
                        .protocol
                        .serial()
                        .map(|settings| settings.baud)
                        .unwrap_or(115_200);
                    (panel.clone(), current)
                },
            )
        });
        StatusBar::new()
            .text_sm()
            .left(
                div()
                    .id("status-connection")
                    .test_support()
                    .aria_label(text.clone())
                    .child(
                        h_flex()
                            .gap_1()
                            .when(alarming, |this| this.text_color(danger))
                            .child(icon.small())
                            .child(text),
                    ),
            )
            .when_some(address, |bar, address| {
                let bar = bar.left(Separator::vertical());
                if let Some((panel, current_baud)) = serial_baud_panel {
                    bar.left(
                        Button::new("status-serial-baud")
                            .ghost()
                            .xsmall()
                            .px_1p5()
                            .label(address)
                            .tooltip(t!("workspace.status.baud_tooltip"))
                            .dropdown_menu(move |mut menu, _, _| {
                                menu = menu.max_h(px(340.)).scrollable(true);
                                for rate in COMMON_BAUD_RATES
                                    .into_iter()
                                    .chain(std::iter::once(2_000_000))
                                {
                                    let panel = panel.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(rate.to_string())
                                            .checked(current_baud == rate)
                                            .on_click(move |_, window, cx| {
                                                panel.update(cx, |this, cx| {
                                                    this.switch_serial_baud(rate, window, cx);
                                                });
                                            }),
                                    );
                                }
                                let is_custom = !COMMON_BAUD_RATES.contains(&current_baud)
                                    && current_baud != 2_000_000;
                                let panel = panel.clone();
                                menu.separator().item(
                                    PopupMenuItem::new(t!("host.dialog.custom_baud_rate"))
                                        .checked(is_custom)
                                        .on_click(move |_, window, cx| {
                                            TerminalPanel::open_custom_baud_dialog(
                                                panel.clone(),
                                                window,
                                                cx,
                                            );
                                        }),
                                )
                            }),
                    )
                } else {
                    bar.left(address)
                }
            })
            .when_some(board, |bar, board| {
                bar.left(Separator::vertical()).left(board)
            })
            .when(has_system_info, |bar| bar.left(Separator::vertical()))
            .children(system_info)
            .map(|bar| match editor {
                Some((cursor, format)) => bar
                    .right(
                        div()
                            .id("status-editor-cursor")
                            .test_support()
                            .aria_label(cursor.clone())
                            .child(cursor),
                    )
                    .right(Separator::vertical())
                    .right(
                        div()
                            .id("status-editor-format")
                            .test_support()
                            .aria_label(format.clone())
                            .child(format),
                    ),
                None => bar
                    .right({
                        let current_encoding = terminal
                            .as_ref()
                            .map_or(TerminalEncoding::Utf8, |status| status.encoding());
                        let label = t!(
                            "workspace.status.encoding",
                            encoding = current_encoding.label()
                        );
                        if let Some(panel) = active_terminal.clone() {
                            Button::new("status-terminal-encoding")
                                .ghost()
                                .xsmall()
                                .px_1p5()
                                .label(label.clone())
                                .accessibility_label(label)
                                .tooltip(t!("workspace.status.encoding_tooltip"))
                                .dropdown_menu(move |mut menu, _, _| {
                                    for encoding in TerminalEncoding::ALL {
                                        let panel = panel.clone();
                                        menu = menu.item(
                                            PopupMenuItem::new(encoding.label())
                                                .checked(encoding == current_encoding)
                                                .on_click(move |_, window, cx| {
                                                    if encoding != current_encoding {
                                                        panel.update(cx, |this, cx| {
                                                            this.switch_encoding_for_next_connection(
                                                                encoding, window, cx,
                                                            );
                                                        });
                                                    }
                                                }),
                                        );
                                    }
                                    menu
                                })
                                .into_any_element()
                        } else {
                            div()
                                .id("status-terminal-encoding")
                                .test_support()
                                .aria_label(label.clone())
                                .child(label)
                                .into_any_element()
                        }
                    })
                    .right(Separator::vertical())
                    .right(t!("workspace.status.terminal_type")),
            })
            .when_some(terminal, |bar, terminal| {
                let (columns, rows) = (terminal.columns(), terminal.rows());
                let size = format!("{columns}×{rows}");
                let visible = terminal.wide_visible_columns();
                let size = if visible.is_some() {
                    t!("workspace.status.wide_size", size = size)
                } else {
                    size.into()
                };
                let explained = match visible {
                    Some(visible) if visible < columns => t!(
                        "workspace.status.wide_size_tooltip",
                        columns = columns,
                        visible = visible
                    ),
                    _ => t!("workspace.status.terminal_size", columns = columns, rows = rows),
                };
                bar.right(Separator::vertical()).right(
                    div()
                        .id("status-terminal-size")
                        .test_support()
                        .aria_label(size.clone())
                        .tooltip(move |window, cx| {
                            Tooltip::new(explained.clone()).build(window, cx)
                        })
                        .child(size),
                )
            })
    }
}
