use std::{collections::HashSet, rc::Rc};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, TITLE_BAR_HEIGHT, TitleBar,
    button::{Button, ButtonGroup, ButtonVariants as _, DropdownButton},
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app::{
    CatalogIcon, ConnectHost, NewCmderTerminal, NewHost, NewLocalTerminal, NewTemporaryConnection,
    OpenAdbDevices, OpenFlashing, OpenLocalTerminalOptions, OpenRkFlashing, OpenSerialAssistant,
    QuickConnect, SetHostMenuSort, ShowCredentials, ShowForwards, ShowHosts, ShowUpdate,
    StartLocalTerminal, ToggleHostPanel, ToggleTheme,
};
use crate::host::{HostId, HostStore, ProtocolKind, quick_hosts, sort_quick_hosts};
use crate::i18n::t;
use crate::serial::SerialPresence;
use crate::settings::{Choice as _, HostMenuSort};
use crate::shared::{HostMark, tinted};
use crate::terminal::{LocalTerminalKind, LocalTerminalStart};
use crate::update::UpdateBadge;

use super::sidebar::SidebarMode;

/// The custom title bar: the app name and the sidebar's switch on the left,
/// window-level commands on the right. Every button dispatches an action on
/// `target` (the workspace's focus handle) so the workspace handles it even
/// when nothing is focused.
///
/// `sidebar` is what the left dock is showing, or `None` while it is hidden;
/// `forwards` is how many port forwards are running; `update` is the
/// newer ShellRS waiting to be installed, when there is one.
#[allow(clippy::too_many_arguments)]
pub fn render_title_bar(
    sidebar: Option<SidebarMode>,
    forwards: usize,
    update: Option<UpdateBadge>,
    cmder_available: bool,
    settings: &crate::settings::AppSettings,
    store: Entity<HostStore>,
    serial_presence: Entity<SerialPresence>,
    connected_hosts: Rc<HashSet<HostId>>,
    active_host: Option<SharedString>,
    target: &FocusHandle,
    cx: &App,
) -> TitleBar {
    let dark = cx.theme().is_dark();
    let devices = target.clone();
    let rk_flashing = target.clone();
    let serial_assistant = target.clone();
    let cmder = target.clone();
    let (mode, quick, temporary, new_local, theme, show_update, flashing) = (
        target.clone(),
        target.clone(),
        target.clone(),
        target.clone(),
        target.clone(),
        target.clone(),
        target.clone(),
    );
    // The title bar drags the window on mouse down; keep clicks on its
    // controls from starting a drag.
    let no_drag = |_: &MouseDownEvent, _: &mut Window, cx: &mut App| cx.stop_propagation();
    TitleBar::new()
        .child(
            h_flex()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(crate::app::APP_NAME),
                )
                .child(
                    // Which list the sidebar shows. The choice stays marked
                    // while that list is up, and a hidden sidebar marks none.
                    div().on_mouse_down(MouseButton::Left, no_drag).child(
                        ButtonGroup::new("sidebar-mode")
                            .ghost()
                            .small()
                            .child(
                                Button::new("show-hosts")
                                    .icon(CatalogIcon::Server)
                                    .tooltip(t!("workspace.title_bar.hosts"))
                                    .accessibility_label(t!("workspace.title_bar.hosts"))
                                    .selected(sidebar == Some(SidebarMode::Hosts)),
                            )
                            .child(
                                Button::new("show-forwards")
                                    .icon(CatalogIcon::ArrowLeftRight)
                                    .tooltip(t!("workspace.title_bar.forwards"))
                                    .selected(sidebar == Some(SidebarMode::Forwards))
                                    // Forwards run whether or not their list
                                    // is showing, so the count is said here.
                                    .map(|button| match forwards {
                                        0 => button.accessibility_label(t!(
                                            "workspace.title_bar.forwards"
                                        )),
                                        running => button
                                            .label(running.to_string())
                                            .accessibility_label(t!(
                                                "workspace.title_bar.forwards_running",
                                                count = running
                                            )),
                                    }),
                            )
                            .child(
                                Button::new("show-credentials")
                                    .icon(CatalogIcon::KeyRound)
                                    .tooltip(t!("workspace.title_bar.credentials"))
                                    .accessibility_label(t!("workspace.title_bar.credentials"))
                                    .selected(sidebar == Some(SidebarMode::Credentials)),
                            )
                            .child(
                                Button::new("show-remote-management")
                                    .icon(CatalogIcon::Network)
                                    .tooltip(t!("remote.title"))
                                    .accessibility_label(t!("remote.title"))
                                    .selected(sidebar == Some(SidebarMode::Remote)),
                            )
                            .on_click(move |picked: &Vec<usize>, window, cx| {
                                match picked.first() {
                                    Some(0) => mode.dispatch_action(&ShowHosts, window, cx),
                                    Some(1) => mode.dispatch_action(&ShowForwards, window, cx),
                                    Some(2) => mode.dispatch_action(&ShowCredentials, window, cx),
                                    Some(3) => mode.dispatch_action(
                                        &crate::app::ShowRemoteManagement,
                                        window,
                                        cx,
                                    ),
                                    _ => {}
                                }
                            }),
                    ),
                )
                .when(sidebar != Some(SidebarMode::Hosts), |row| {
                    row.child(
                        h_flex()
                            .gap_1()
                            .on_mouse_down(MouseButton::Left, no_drag)
                            .child(sidebar_toggle(sidebar.is_some(), target))
                            .child(host_dropdown(
                                store,
                                serial_presence,
                                connected_hosts,
                                active_host,
                                settings.host_menu_sort,
                                target,
                            )),
                    )
                }),
        )
        .child(
            h_flex()
                .justify_end()
                .px_2()
                .gap_1()
                .on_mouse_down(MouseButton::Left, no_drag)
                .child(
                    Button::new("title-quick-connect")
                        .ghost()
                        .small()
                        .icon(IconName::Search)
                        .tooltip(t!("workspace.title_bar.quick_connect"))
                        .accessibility_label(t!("workspace.title_bar.quick_connect"))
                        .on_click(move |_, window, cx| {
                            quick.dispatch_action(&QuickConnect, window, cx)
                        }),
                )
                .child(
                    Button::new("open-adb-devices")
                        .ghost()
                        .small()
                        .icon(gpui_kit::component::Icon::default().path(crate::app::ADB_ICON))
                        .tooltip(t!("android.title"))
                        .accessibility_label(t!("android.title"))
                        .on_click(move |_, window, cx| {
                            devices.dispatch_action(&OpenAdbDevices, window, cx)
                        }),
                )
                .when(cfg!(windows) && settings.flashing_enabled, |row| {
                    row.child(
                        Button::new("open-flashing")
                            .ghost()
                            .small()
                            .w_6()
                            .px_1()
                            .child(crate::flashing::FlashingMark)
                            .tooltip(t!("flashing.title"))
                            .accessibility_label(t!("flashing.title"))
                            .on_click(move |_, window, cx| {
                                flashing.dispatch_action(&OpenFlashing, window, cx)
                            }),
                    )
                })
                .when(cfg!(windows) && settings.rk_flashing_enabled, |row| {
                    row.child(
                        Button::new("open-rk-flashing")
                            .ghost()
                            .small()
                            .w_6()
                            .px_1()
                            .child(crate::rk_flashing::RkFlashingMark)
                            .tooltip(t!("rk_flashing.title"))
                            .accessibility_label(t!("rk_flashing.title"))
                            .on_click(move |_, window, cx| {
                                rk_flashing.dispatch_action(&OpenRkFlashing, window, cx)
                            }),
                    )
                })
                .when(settings.window.show_serial_assistant, |row| {
                    row.child(
                        Button::new("open-serial-assistant")
                            .ghost()
                            .small()
                            .icon(
                                gpui_kit::component::Icon::default().path(crate::app::SERIAL_ICON),
                            )
                            .tooltip(t!("serial.assistant.title"))
                            .accessibility_label(t!("serial.assistant.title"))
                            .on_click(move |_, window, cx| {
                                serial_assistant.dispatch_action(&OpenSerialAssistant, window, cx)
                            }),
                    )
                })
                .child(
                    // Saved hosts are made in the host list; up here is the
                    // quick way in, to a host that is not saved.
                    Button::new("temporary-connection")
                        .ghost()
                        .small()
                        .icon(CatalogIcon::Zap)
                        .accessibility_label(t!("workspace.title_bar.temporary_connection"))
                        .tooltip(t!("workspace.title_bar.temporary_connection_tooltip"))
                        .on_click(move |_, window, cx| {
                            temporary.dispatch_action(&NewTemporaryConnection, window, cx)
                        }),
                )
                .child(local_terminal_button(
                    "new-local-terminal",
                    CatalogIcon::Terminal,
                    t!("workspace.title_bar.local_terminal"),
                    t!("workspace.title_bar.new_local_terminal"),
                    LocalTerminalKind::Shell,
                    new_local.clone(),
                ))
                .when(cmder_available, |row| {
                    row.child(local_terminal_button(
                        "new-cmder-terminal",
                        CatalogIcon::SquareTerminal,
                        t!("workspace.title_bar.new_cmder_terminal"),
                        t!("workspace.title_bar.new_cmder_terminal"),
                        LocalTerminalKind::Cmder,
                        cmder,
                    ))
                })
                .children(update.map(|update| {
                    // The one coloured button up here, in the colour of
                    // what it says: the only sign that an update waits.
                    Button::new("update-available")
                        .custom(tinted(
                            if update.trouble {
                                cx.theme().warning
                            } else {
                                cx.theme().success
                            },
                            cx,
                        ))
                        .small()
                        .icon(CatalogIcon::CircleArrowUp)
                        .tooltip(update.label.clone())
                        .accessibility_label(update.label)
                        .on_click(move |_, window, cx| {
                            show_update.dispatch_action(&ShowUpdate, window, cx)
                        })
                }))
                .child(
                    Button::new("theme-toggle")
                        .ghost()
                        .small()
                        .icon(if dark { IconName::Sun } else { IconName::Moon })
                        .tooltip(if dark {
                            t!("workspace.title_bar.to_light")
                        } else {
                            t!("workspace.title_bar.to_dark")
                        })
                        .on_click(move |_, window, cx| {
                            theme.dispatch_action(&ToggleTheme, window, cx)
                        }),
                ),
        )
}

/// The host list while the left sidebar is not showing it: saved hosts by
/// recency, each opening its own terminal; quick connect and new host stay
/// reachable from the same menu.
fn host_dropdown(
    store: Entity<HostStore>,
    serial_presence: Entity<SerialPresence>,
    connected_hosts: Rc<HashSet<HostId>>,
    active_host: Option<SharedString>,
    sort: HostMenuSort,
    target: &FocusHandle,
) -> impl IntoElement {
    let target = target.clone();
    let quick_target = target.clone();
    let new_target = target.clone();
    let label = active_host
        .map(short_host_label)
        .unwrap_or_else(|| t!("workspace.title_bar.hosts"));
    Button::new("host-dropdown")
        .ghost()
        .small()
        .icon(CatalogIcon::Server)
        .label(label)
        .dropdown_caret(true)
        .tooltip(t!("workspace.title_bar.host_dropdown_tooltip"))
        .accessibility_label(t!("workspace.title_bar.host_dropdown_tooltip"))
        .dropdown_menu(move |menu, window, cx| {
            let sort_target = target.clone();
            let menu = menu
                .item(
                    PopupMenuItem::new(t!("workspace.title_bar.quick_connect"))
                        .icon(IconName::Search)
                        .on_click({
                            let quick_target = quick_target.clone();
                            move |_, window, cx| {
                                quick_target.dispatch_action(&QuickConnect, window, cx)
                            }
                        }),
                )
                .separator()
                .submenu_with_icon(
                    Some(Icon::new(CatalogIcon::ListFilter)),
                    t!("workspace.title_bar.host_sort"),
                    window,
                    cx,
                    move |menu, _, _| {
                        HostMenuSort::ALL.iter().fold(menu, |menu, &choice| {
                            let dispatch = sort_target.clone();
                            menu.item(
                                PopupMenuItem::new(choice.label())
                                    .checked(choice == sort)
                                    .on_click(move |_, window, cx| {
                                        dispatch.dispatch_action(
                                            &SetHostMenuSort(choice),
                                            window,
                                            cx,
                                        )
                                    }),
                            )
                        })
                    },
                );
            let mut hosts = quick_hosts(store.read(cx));
            let mut online = (*connected_hosts).clone();
            online.extend(hosts.iter().filter_map(|host| {
                (host.protocol == ProtocolKind::Serial
                    && serial_presence
                        .read(cx)
                        .state_for(&host.address)
                        .is_online())
                .then_some(host.id)
            }));
            sort_quick_hosts(&mut hosts, sort, &online);
            let menu = if hosts.is_empty() {
                menu.separator()
                    .item(PopupMenuItem::new(t!("workspace.title_bar.no_hosts")).disabled(true))
            } else {
                hosts.into_iter().fold(menu.separator(), |menu, host| {
                    let id = host.id;
                    let presence = (host.protocol == ProtocolKind::Serial)
                        .then(|| serial_presence.read(cx).state_for(&host.address));
                    let dispatch = target.clone();
                    menu.item(
                        PopupMenuItem::element(move |_, _| {
                            h_flex()
                                .id(("host-menu-row", id.0))
                                .test_support()
                                .max_w(rems(24.))
                                .gap_2()
                                .child(
                                    HostMark::new(
                                        ("host-menu-mark", id.0),
                                        host.name.clone(),
                                        host.address.clone(),
                                        host.os,
                                    )
                                    .icon(host.icon.clone())
                                    .protocol(host.protocol)
                                    .when_some(presence, |mark, state| mark.serial_presence(state))
                                    .small()
                                    .without_tooltip(),
                                )
                                .child(div().min_w_0().truncate().child(host.name.clone()))
                        })
                        .on_click(move |_, window, cx| {
                            dispatch.dispatch_action(&ConnectHost(id), window, cx)
                        }),
                    )
                })
            };
            menu.separator().item(
                PopupMenuItem::new(t!("workspace.title_bar.new_host"))
                    .icon(IconName::Plus)
                    .on_click({
                        let new_target = new_target.clone();
                        move |_, window, cx| new_target.dispatch_action(&NewHost, window, cx)
                    }),
            )
        })
}

/// A host name is a label, not a paragraph: long ones keep their beginning
/// and their end gives way to the menu's detail line.
fn short_host_label(name: SharedString) -> SharedString {
    const MOST: usize = 22;
    if name.chars().count() <= MOST {
        return name;
    }
    let mut short: String = name.chars().take(MOST - 1).collect();
    short.push('…');
    short.into()
}

fn local_terminal_button(
    id: &'static str,
    icon: CatalogIcon,
    accessibility: SharedString,
    tooltip: SharedString,
    kind: LocalTerminalKind,
    target: FocusHandle,
) -> DropdownButton {
    let action_target = target.clone();
    DropdownButton::new(SharedString::from(format!("{id}-menu")))
        .ghost()
        .small()
        .button(
            Button::new(id)
                .ghost()
                .small()
                .icon(icon)
                .accessibility_label(accessibility)
                .tooltip(tooltip)
                .on_click(move |_, window, cx| match kind {
                    LocalTerminalKind::Shell => {
                        action_target.dispatch_action(&NewLocalTerminal, window, cx)
                    }
                    LocalTerminalKind::Cmder => {
                        action_target.dispatch_action(&NewCmderTerminal, window, cx)
                    }
                }),
        )
        .dropdown_menu(move |menu, _, _| {
            let options = target.clone();
            let administrator = target.clone();
            menu.item(
                PopupMenuItem::new(t!("workspace.title_bar.start_options")).on_click(
                    move |_, window, cx| {
                        options.dispatch_action(&OpenLocalTerminalOptions(kind), window, cx)
                    },
                ),
            )
            .item(
                PopupMenuItem::new(t!("workspace.title_bar.administrator_window"))
                    .disabled(!cfg!(windows))
                    .on_click(move |_, window, cx| {
                        administrator.dispatch_action(
                            &StartLocalTerminal(LocalTerminalStart {
                                kind,
                                administrator: true,
                                ..LocalTerminalStart::default()
                            }),
                            window,
                            cx,
                        )
                    }),
            )
        })
}

/// Position against the workspace, whose left edge is also the dock's,
/// rather than against TitleBar's platform-dependent traffic-light inset.
/// Used while the host tree is showing. With a host dropdown the two
/// buttons share a row in the title bar so their hitboxes stay separate.
pub(super) fn render_sidebar_toggle(
    sidebar_width: Pixels,
    target: &FocusHandle,
) -> impl IntoElement {
    h_flex()
        .absolute()
        .top_0()
        .left(sidebar_width)
        .h(TITLE_BAR_HEIGHT)
        .pl_2()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(sidebar_toggle(true, target))
}

fn sidebar_toggle(open: bool, target: &FocusHandle) -> Button {
    let target = target.clone();
    let label = if open {
        t!("workspace.title_bar.hide_sidebar")
    } else {
        t!("workspace.title_bar.show_sidebar")
    };
    Button::new("toggle-hosts")
        .ghost()
        .small()
        .icon(if open {
            IconName::PanelLeft
        } else {
            IconName::PanelLeftOpen
        })
        .tooltip(label.clone())
        .accessibility_label(label)
        .on_click(move |_, window, cx| target.dispatch_action(&ToggleHostPanel, window, cx))
}
