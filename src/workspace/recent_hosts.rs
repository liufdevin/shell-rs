use std::{cell::Cell, rc::Rc};

use crate::shared::RightClickMenu as _;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    list::ListItem,
    scroll::ScrollableElement as _,
    tag::Tag,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::app::{
    CatalogIcon, ConnectHost, ConnectSelected, EditHost, NewHost, NewLocalTerminal,
    NewTemporaryConnection, OpenExplorer, OpenSerialAssistant, QuickConnect, RECENT_HOSTS_CONTEXT,
};
use crate::host::{HostId, HostOs, HostStore, KindLabel as _, ProtocolKind, host_menu};
use crate::i18n::t;
use crate::shared::HostMark;

/// The center's empty state: shown in place of the tabs while none is open.
///
/// Lists the hosts most recently connected, newest first, so the next
/// connection is a double click away. Not a dock panel: the workspace's dock skin
/// lays it over the empty center, and it goes away as soon as a tab opens.
pub struct RecentHosts {
    store: Entity<HostStore>,
    /// The workspace's focus handle: actions dispatched on it reach the
    /// workspace handlers whatever is focused.
    target: FocusHandle,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    selected: Option<HostId>,
    /// The row a right click landed on, for the menu about to open. Blank
    /// space leaves it empty, and an empty menu does not open.
    menu_hit: Rc<Cell<Option<HostId>>>,
    _subscription: Subscription,
}

/// One row of the list: a plain snapshot taken from the store in `render`.
struct RecentRow {
    id: HostId,
    name: SharedString,
    address: String,
    group: Option<SharedString>,
    icon: Option<SharedString>,
    os: Option<HostOs>,
    protocol: ProtocolKind,
    /// The host's own address, which colours a mark without a brand.
    host_address: SharedString,
}

impl RecentHosts {
    pub fn new(store: Entity<HostStore>, target: FocusHandle, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            store,
            target,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            selected: None,
            menu_hit: Rc::new(Cell::new(None)),
            _subscription: subscription,
        }
    }

    /// A newly shown start page begins without a selected host.
    pub(super) fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if self.selected.take().is_some() {
            cx.notify();
        }
    }

    fn rows(&self, cx: &App) -> Vec<RecentRow> {
        let store = self.store.read(cx);
        store
            .recent_hosts()
            .map(|host| RecentRow {
                id: host.id,
                name: host.name.clone(),
                address: host.endpoint(),
                // The full path, so two 数据库 groups under different
                // parents do not read the same here.
                group: host
                    .group
                    .map(|id| SharedString::from(store.group_path(id))),
                icon: host.icon.clone(),
                os: host.os,
                protocol: host.kind(),
                host_address: host.address.clone(),
            })
            .collect()
    }

    fn render_header(&self, cx: &App) -> impl IntoElement {
        let target = self.target.clone();
        h_flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t!("workspace.recent.title")),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(t!("workspace.recent.hint")),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("recent-quick-connect")
                            .primary()
                            .h_9()
                            .px_3()
                            .icon(IconName::Search)
                            .label(t!("workspace.recent.find_host"))
                            .on_click({
                                let target = target.clone();
                                move |_, window, cx| {
                                    target.dispatch_action(&QuickConnect, window, cx)
                                }
                            }),
                    )
                    .child(
                        Button::new("recent-new-host")
                            .outline()
                            .h_9()
                            .px_3()
                            .icon(IconName::Plus)
                            .label(t!("workspace.recent.new_host"))
                            .on_click(move |_, window, cx| {
                                target.dispatch_action(&NewHost, window, cx)
                            }),
                    ),
            )
    }

    fn render_quick_actions(&self, cx: &App) -> impl IntoElement {
        let target = self.target.clone();
        let theme = cx.theme();
        let action_card = |id: &'static str,
                           icon: CatalogIcon,
                           label: SharedString,
                           action: Box<dyn Action>| {
            let target = target.clone();
            Button::new(id)
                .outline()
                .h_10()
                .w_full()
                .justify_start()
                .px_3()
                .gap_2()
                .bg(theme.group_box)
                .icon(icon)
                .label(label)
                .on_click(move |_, window, cx| target.dispatch_action(action.as_ref(), window, cx))
        };
        div()
            .w_full()
            .grid()
            .grid_cols(3)
            .gap_3()
            .child(action_card(
                "recent-local-terminal",
                CatalogIcon::SquareTerminal,
                t!("workspace.title_bar.local_terminal"),
                Box::new(NewLocalTerminal),
            ))
            .child(action_card(
                "recent-temporary-connection",
                CatalogIcon::Plug,
                t!("workspace.title_bar.temporary_connection"),
                Box::new(NewTemporaryConnection),
            ))
            .child(action_card(
                "recent-serial-assistant",
                CatalogIcon::CircuitBoard,
                t!("serial.assistant.title"),
                Box::new(OpenSerialAssistant),
            ))
    }

    fn render_empty(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        v_flex()
            .w_full()
            .items_center()
            .gap_3()
            .py_10()
            .px_6()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.group_box)
            .text_color(muted)
            .child(Icon::new(CatalogIcon::Server).large())
            .child(div().text_base().child(t!("workspace.recent.empty")))
    }

    fn on_connect_selected(
        &mut self,
        _: &ConnectSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.selected {
            self.target.dispatch_action(&ConnectHost(id), window, cx);
        }
    }

    /// The rows, with the host menu of the host tree. Like the tree's,
    /// the menu hangs off the list rather than off each row: capture clears
    /// the hit before a right-clicked row writes itself back, and the menu
    /// is built after both.
    fn render_list(&self, rows: Vec<RecentRow>, cx: &Context<Self>) -> impl IntoElement {
        let clear_hit = self.menu_hit.clone();
        let menu_hit = self.menu_hit.clone();
        let theme = cx.theme();
        v_flex()
            .id("recent-host-list")
            .w_full()
            .p_2()
            .gap_1()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.group_box)
            .capture_any_mouse_down(move |_, _, _| clear_hit.set(None))
            .children(rows.into_iter().map(|row| self.render_row(row, cx)))
            .context_menu({
                let store = self.store.clone();
                move |menu, _, cx| match menu_hit.get().and_then(|id| store.read(cx).host(id)) {
                    Some(host) => host_menu(menu, host),
                    None => menu,
                }
            })
    }

    fn render_row(&self, row: RecentRow, cx: &Context<Self>) -> ListItem {
        let muted = cx.theme().muted_foreground;
        let id = row.id;
        let selected = self.selected == Some(id);
        let is_ssh = row.protocol == ProtocolKind::Ssh;
        let target = self.target.clone();
        ListItem::new(("recent-host", id.0))
            .w_full()
            .px_3()
            .py_2p5()
            .rounded(cx.theme().radius)
            .confirmed(selected)
            .when(selected, |item| {
                item.bg(crate::app::selected_row_color(cx.theme()))
            })
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_3()
                            .child(
                                HostMark::new(
                                    ("recent-host-os", id.0),
                                    row.name.clone(),
                                    row.host_address.clone(),
                                    row.os,
                                )
                                .icon(row.icon.clone())
                                .protocol(row.protocol),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_base()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .truncate()
                                                    .child(row.name),
                                            )
                                            .child(
                                                Tag::secondary()
                                                    .rounded_full()
                                                    .xsmall()
                                                    .child(row.protocol.label()),
                                            )
                                            .when_some(row.group, |row, group| {
                                                row.child(
                                                    div()
                                                        .text_sm()
                                                        .text_color(muted)
                                                        .truncate()
                                                        .child(group),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(muted)
                                            .truncate()
                                            .child(row.address),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1()
                            .when(is_ssh, |actions| {
                                let target = target.clone();
                                actions.child(
                                    Button::new(("recent-host-sftp", id.0))
                                        .ghost()
                                        .small()
                                        .icon(CatalogIcon::FolderTree)
                                        .tooltip(t!("host.menu.open_sftp"))
                                        .on_click(move |_, window, cx| {
                                            cx.stop_propagation();
                                            target.dispatch_action(&OpenExplorer(id), window, cx);
                                        }),
                                )
                            })
                            .child(
                                Button::new(("recent-host-edit", id.0))
                                    .ghost()
                                    .small()
                                    .icon(CatalogIcon::Pencil)
                                    .tooltip(t!("host.menu.edit_host"))
                                    .on_click({
                                        let target = target.clone();
                                        move |_, window, cx| {
                                            cx.stop_propagation();
                                            target.dispatch_action(&EditHost(id), window, cx);
                                        }
                                    }),
                            )
                            .child(
                                Button::new(("recent-host-connect", id.0))
                                    .outline()
                                    .small()
                                    .label(t!("host.menu.connect"))
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        target.dispatch_action(&ConnectHost(id), window, cx);
                                    }),
                            ),
                    ),
            )
            // A right click selects the row, as in Finder and Explorer, so
            // the menu visibly belongs to it.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, _, cx| {
                    this.menu_hit.set(Some(id));
                    this.selected = Some(id);
                    cx.notify();
                }),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.selected = Some(id);
                this.focus_handle.focus(window, cx);
                cx.notify();
                if event.click_count() == 2 {
                    this.target.dispatch_action(&ConnectHost(id), window, cx);
                }
            }))
    }
}

impl Focusable for RecentHosts {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for RecentHosts {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.rows(cx);

        let page = div()
            .id("recent-host-page")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .flex()
            .flex_col()
            .items_center()
            .p_8()
            .child(
                v_flex()
                    .w_full()
                    .max_w(rems(48.))
                    .gap_5()
                    .child(self.render_header(cx))
                    .child(self.render_quick_actions(cx))
                    .map(|page| {
                        if rows.is_empty() {
                            page.child(self.render_empty(cx))
                        } else {
                            page.child(self.render_list(rows, cx))
                        }
                    }),
            );
        // The bar goes on this, which does not scroll, rather than on the
        // page, which does: there it would scroll away with it.
        div()
            .id("recent-hosts")
            .test_support()
            .track_focus(&self.focus_handle)
            .key_context(RECENT_HOSTS_CONTEXT)
            .on_action(cx.listener(Self::on_connect_selected))
            .relative()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(page)
            .vertical_scrollbar(&self.scroll_handle)
    }
}
