use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, TITLE_BAR_HEIGHT, TitleBar,
    button::{Button, ButtonVariants as _, DropdownButton},
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app::{
    CatalogIcon, ConnectHost, MoveTitleBarItem, NewCmderTerminal, NewHost, NewLocalTerminal,
    NewTemporaryConnection, OpenAdbDevices, OpenFlashing, OpenLocalTerminalOptions, OpenRkFlashing,
    OpenSerialAssistant, QuickConnect, ResetTitleBarOrder, SetHostMenuSort, ShowCredentials,
    ShowForwards, ShowHosts, ShowRemoteManagement, ShowUpdate, StartLocalTerminal, ToggleHostPanel,
    ToggleTheme, ToggleTitleBarLock,
};
use crate::host::{HostId, HostStore, ProtocolKind, quick_hosts, sort_quick_hosts};
use crate::i18n::t;
use crate::serial::SerialPresence;
use crate::settings::{AppSettings, Choice as _, HostMenuSort, TitleBarDrop, TitleBarItem};
use crate::shared::{HostMark, RightClickMenu as _, tinted};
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
pub(super) fn render_title_bar(
    sidebar: Option<SidebarMode>,
    forwards: usize,
    update: Option<UpdateBadge>,
    cmder_available: bool,
    settings: &AppSettings,
    drag: &TitleBarDrag,
    store: Entity<HostStore>,
    serial_presence: Entity<SerialPresence>,
    connected_hosts: Rc<HashSet<HostId>>,
    active_host: Option<SharedString>,
    target: &FocusHandle,
    cx: &App,
) -> TitleBar {
    let show_update = target.clone();
    let toolbar = Toolbar {
        settings,
        sidebar,
        forwards,
        target,
        drag,
        cmder_available,
    };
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
                .child(toolbar.row("sidebar-mode", settings.title_bar.left_order(), cx))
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
                .child(toolbar.row("title-tools", settings.title_bar.right_order(), cx))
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
                })),
        )
}

#[derive(Default, Clone)]
pub(super) struct TitleBarDrag(Rc<Cell<Option<TitleBarItem>>>);

impl TitleBarDrag {
    pub(super) fn cancel(&self, window: &mut Window, cx: &mut App) -> bool {
        self.0.take().is_some() && cx.stop_active_drag(window)
    }
}

struct DragPreview {
    item: TitleBarItem,
    drag: TitleBarDrag,
}

impl Drop for DragPreview {
    fn drop(&mut self) {
        self.drag.0.set(None);
    }
}

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .id("title-bar-drag-preview")
            .test_support()
            .h_6()
            .px_1()
            .gap_1()
            .rounded(cx.theme().radius)
            .bg(cx.theme().popover)
            .text_color(cx.theme().popover_foreground)
            .shadow_md()
            .child(item_icon(self.item, cx).size_4())
            .when(
                matches!(
                    self.item,
                    TitleBarItem::LocalTerminal | TitleBarItem::CmderTerminal
                ),
                |row| row.child(Icon::new(IconName::ChevronDown).xsmall()),
            )
    }
}

fn item_icon(item: TitleBarItem, cx: &App) -> Icon {
    match item {
        TitleBarItem::Hosts => Icon::new(CatalogIcon::Server),
        TitleBarItem::Forwards => Icon::new(CatalogIcon::ArrowLeftRight),
        TitleBarItem::Credentials => Icon::new(CatalogIcon::KeyRound),
        TitleBarItem::RemoteManagement => Icon::new(CatalogIcon::Network),
        TitleBarItem::QuickConnect => Icon::new(IconName::Search),
        TitleBarItem::AdbDevices => Icon::default().path(crate::app::ADB_ICON),
        TitleBarItem::Flashing => Icon::default()
            .path(crate::app::FLASHING_ICON)
            .text_color(cx.theme().blue),
        TitleBarItem::RkFlashing => Icon::default()
            .path(crate::app::RK_FLASHING_ICON)
            .text_color(cx.theme().red),
        TitleBarItem::SerialAssistant => Icon::default().path(crate::app::SERIAL_ICON),
        TitleBarItem::TemporaryConnection => Icon::new(CatalogIcon::Zap),
        TitleBarItem::LocalTerminal => Icon::new(CatalogIcon::Terminal),
        TitleBarItem::CmderTerminal => Icon::new(CatalogIcon::SquareTerminal),
        TitleBarItem::Theme => Icon::new(if cx.theme().is_dark() {
            IconName::Sun
        } else {
            IconName::Moon
        }),
    }
}

struct Toolbar<'a> {
    settings: &'a AppSettings,
    sidebar: Option<SidebarMode>,
    forwards: usize,
    target: &'a FocusHandle,
    drag: &'a TitleBarDrag,
    cmder_available: bool,
}

impl Toolbar<'_> {
    fn visible(&self, item: TitleBarItem) -> bool {
        match item {
            TitleBarItem::Flashing => cfg!(windows) && self.settings.flashing_enabled,
            TitleBarItem::RkFlashing => cfg!(windows) && self.settings.rk_flashing_enabled,
            TitleBarItem::SerialAssistant => self.settings.window.show_serial_assistant,
            TitleBarItem::CmderTerminal => self.cmder_available,
            _ => true,
        }
    }

    fn button(&self, item: TitleBarItem, cx: &App) -> AnyElement {
        let (id, label, action): (_, _, Box<dyn Action>) = match item {
            TitleBarItem::Hosts => (
                "show-hosts",
                t!("workspace.title_bar.hosts"),
                Box::new(ShowHosts),
            ),
            TitleBarItem::Forwards => (
                "show-forwards",
                t!("workspace.title_bar.forwards"),
                Box::new(ShowForwards),
            ),
            TitleBarItem::Credentials => (
                "show-credentials",
                t!("workspace.title_bar.credentials"),
                Box::new(ShowCredentials),
            ),
            TitleBarItem::RemoteManagement => (
                "show-remote-management",
                t!("remote.title"),
                Box::new(ShowRemoteManagement),
            ),
            TitleBarItem::QuickConnect => (
                "title-quick-connect",
                t!("workspace.title_bar.quick_connect"),
                Box::new(QuickConnect),
            ),
            TitleBarItem::AdbDevices => (
                "open-adb-devices",
                t!("android.title"),
                Box::new(OpenAdbDevices),
            ),
            TitleBarItem::Flashing => (
                "open-flashing",
                t!("flashing.title"),
                Box::new(OpenFlashing),
            ),
            TitleBarItem::RkFlashing => (
                "open-rk-flashing",
                t!("rk_flashing.title"),
                Box::new(OpenRkFlashing),
            ),
            TitleBarItem::SerialAssistant => (
                "open-serial-assistant",
                t!("serial.assistant.title"),
                Box::new(OpenSerialAssistant),
            ),
            TitleBarItem::TemporaryConnection => (
                "temporary-connection",
                t!("workspace.title_bar.temporary_connection"),
                Box::new(NewTemporaryConnection),
            ),
            TitleBarItem::LocalTerminal => (
                "new-local-terminal",
                t!("workspace.title_bar.local_terminal"),
                Box::new(NewLocalTerminal),
            ),
            TitleBarItem::CmderTerminal => (
                "new-cmder-terminal",
                t!("workspace.title_bar.new_cmder_terminal"),
                Box::new(NewCmderTerminal),
            ),
            TitleBarItem::Theme => (
                "theme-toggle",
                if cx.theme().is_dark() {
                    t!("workspace.title_bar.to_light")
                } else {
                    t!("workspace.title_bar.to_dark")
                },
                Box::new(ToggleTheme),
            ),
        };
        let tooltip = match item {
            TitleBarItem::TemporaryConnection => {
                t!("workspace.title_bar.temporary_connection_tooltip")
            }
            TitleBarItem::LocalTerminal => t!("workspace.title_bar.new_local_terminal"),
            _ => label.clone(),
        };
        let dispatch = self.target.clone();
        let mut button = Button::new(id)
            .ghost()
            .small()
            .tooltip(tooltip)
            .accessibility_label(label)
            .map(|button| match item {
                TitleBarItem::Flashing => button.w_6().px_1().child(crate::flashing::FlashingMark),
                TitleBarItem::RkFlashing => button
                    .w_6()
                    .px_1()
                    .child(crate::rk_flashing::RkFlashingMark),
                _ => button.icon(item_icon(item, cx)),
            })
            .when(item.is_left(), |button| {
                let selected = matches!(
                    (item, self.sidebar),
                    (TitleBarItem::Hosts, Some(SidebarMode::Hosts))
                        | (TitleBarItem::Forwards, Some(SidebarMode::Forwards))
                        | (TitleBarItem::Credentials, Some(SidebarMode::Credentials))
                        | (TitleBarItem::RemoteManagement, Some(SidebarMode::Remote))
                );
                button.selected(selected).toggled(selected)
            })
            .when(
                item == TitleBarItem::Forwards && self.forwards > 0,
                |button| {
                    button
                        .label(self.forwards.to_string())
                        .accessibility_label(t!(
                            "workspace.title_bar.forwards_running",
                            count = self.forwards
                        ))
                },
            )
            .on_click(move |_, window, cx| dispatch.dispatch_action(action.as_ref(), window, cx));
        if !self.settings.title_bar.locked() {
            let drag = self.drag.clone();
            button
                .interactivity()
                .on_drag(item, move |&item, _, _, cx| {
                    drag.0.set(Some(item));
                    cx.new(|_| DragPreview {
                        item,
                        drag: drag.clone(),
                    })
                });
        }
        let control = match item {
            TitleBarItem::LocalTerminal => {
                local_terminal_button(id, button, LocalTerminalKind::Shell, self.target.clone())
                    .into_any_element()
            }
            TitleBarItem::CmderTerminal => {
                local_terminal_button(id, button, LocalTerminalKind::Cmder, self.target.clone())
                    .into_any_element()
            }
            _ => button.into_any_element(),
        };
        let preview = item;
        div()
            .id(SharedString::from(format!("title-bar-slot-{}", item.key())))
            .test_support()
            .flex_shrink_0()
            .drag_over::<TitleBarItem>(move |style, dragged, _, _| {
                if *dragged == preview {
                    style.opacity(0.4)
                } else {
                    style
                }
            })
            .child(control)
            .into_any_element()
    }

    fn row(&self, id: &'static str, order: &[TitleBarItem], cx: &App) -> impl IntoElement + use<> {
        let locked = self.settings.title_bar.locked();
        let default_order = self.settings.title_bar.is_default_order();
        let items: Vec<_> = order
            .iter()
            .copied()
            .filter(|&item| self.visible(item))
            .collect();
        let geometry = Rc::new(RefCell::new(Vec::new()));
        let measured = geometry.clone();
        let indicator = geometry.clone();
        let drag = self.drag.clone();
        let dispatch = self.target.clone();
        let menu_target = self.target.clone();
        let left = order.first().is_some_and(|item| item.is_left());
        h_flex()
            .relative()
            .when(!left, |row| row.gap_1())
            .children(items.iter().map(|&item| self.button(item, cx)))
            .on_children_prepainted(move |bounds, _, _| {
                *measured.borrow_mut() = items.iter().copied().zip(bounds).collect();
            })
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        let pointer = window.mouse_position();
                        if cx.has_active_drag()
                            && bounds.contains(&pointer)
                            && let Some(source) = drag.0.get()
                            && let Some((_, edge)) =
                                insertion(&indicator.borrow(), source, pointer.x)
                        {
                            let width = window.rem_size() / 8.;
                            let line = Bounds::new(
                                point(edge - width / 2., bounds.top()),
                                size(width, bounds.size.height),
                            );
                            window.paint_quad(fill(line, cx.theme().drag_border));
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
            .id(id)
            .test_support()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_drop(move |source: &TitleBarItem, window, cx| {
                if !locked
                    && let Some((destination, _)) =
                        insertion(&geometry.borrow(), *source, window.mouse_position().x)
                {
                    dispatch.dispatch_action(&MoveTitleBarItem((*source, destination)), window, cx);
                }
            })
            .context_menu(move |menu, _, _| {
                let lock = menu_target.clone();
                let reset = menu_target.clone();
                menu.item(
                    PopupMenuItem::new(t!("workspace.title_bar.lock"))
                        .checked(locked)
                        .on_click(move |_, window, cx| {
                            lock.dispatch_action(&ToggleTitleBarLock, window, cx)
                        }),
                )
                .item(
                    PopupMenuItem::new(t!("workspace.title_bar.reset"))
                        .icon(CatalogIcon::RotateCcw)
                        .disabled(default_order)
                        .on_click(move |_, window, cx| {
                            reset.dispatch_action(&ResetTitleBarOrder, window, cx)
                        }),
                )
            })
    }
}

fn insertion(
    items: &[(TitleBarItem, Bounds<Pixels>)],
    source: TitleBarItem,
    pointer: Pixels,
) -> Option<(TitleBarDrop, Pixels)> {
    let from = items.iter().position(|(item, _)| *item == source)?;
    let gap = items.partition_point(|(_, bounds)| bounds.center().x < pointer);
    if gap == from || gap == from + 1 {
        return None;
    }
    let edge = if gap == 0 {
        items[0].1.left()
    } else if gap == items.len() {
        items[gap - 1].1.right()
    } else {
        (items[gap - 1].1.right() + items[gap].1.left()) / 2.
    };
    let destination = if gap < from {
        TitleBarDrop::Before(items[gap].0)
    } else {
        TitleBarDrop::After(items[gap - 1].0)
    };
    Some((destination, edge))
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
    button: Button,
    kind: LocalTerminalKind,
    target: FocusHandle,
) -> DropdownButton {
    DropdownButton::new(SharedString::from(format!("{id}-menu")))
        .ghost()
        .small()
        .button(button)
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
