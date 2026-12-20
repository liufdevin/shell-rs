use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputContentType, InputEvent, InputState},
    scroll::ScrollableElement as _,
    spinner::Spinner,
    switch::Switch,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{LanCommand, LanService};
use crate::app::{CatalogIcon, LanAction};
use crate::cli::Secret;
use crate::i18n::t;

pub struct LanPage {
    service: Entity<LanService>,
    password: Entity<InputState>,
    repeat: Entity<InputState>,
    address: Entity<InputState>,
    remote_password: Entity<InputState>,
    command: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LanTab {
    #[default]
    Connect,
    Share,
    Access,
    Activity,
    Settings,
}

impl LanTab {
    const ALL: [Self; 5] = [
        Self::Connect,
        Self::Share,
        Self::Access,
        Self::Activity,
        Self::Settings,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Share => "share",
            Self::Access => "access",
            Self::Activity => "activity",
            Self::Settings => "settings",
        }
    }

    fn label(self) -> SharedString {
        match self {
            Self::Connect => t!("lan.tab.connect"),
            Self::Share => t!("lan.tab.share"),
            Self::Access => t!("lan.tab.access"),
            Self::Activity => t!("lan.tab.activity"),
            Self::Settings => t!("lan.tab.settings"),
        }
    }

    fn icon(self) -> CatalogIcon {
        match self {
            Self::Connect => CatalogIcon::Laptop,
            Self::Share => CatalogIcon::Terminal,
            Self::Access => CatalogIcon::ShieldCheck,
            Self::Activity => CatalogIcon::FileText,
            Self::Settings => CatalogIcon::Settings,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    Connection,
    Firewall,
    Password,
}

impl SettingsSection {
    const ALL: [Self; 3] = [Self::Connection, Self::Firewall, Self::Password];

    fn title(self) -> SharedString {
        match self {
            Self::Connection => t!("lan.section.connection"),
            Self::Firewall => t!("lan.section.firewall"),
            Self::Password => t!("lan.section.password"),
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Connection => "lan-connection-section",
            Self::Firewall => "lan-firewall-section",
            Self::Password => "lan-password-section",
        }
    }
}

impl LanPage {
    pub fn new(service: Entity<LanService>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t!("lan.password_placeholder"))
        });
        let repeat = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t!("lan.password_repeat_placeholder"))
        });
        let remote_password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t!("lan.password_placeholder"))
        });
        let address = cx.new(|cx| InputState::new(window, cx).placeholder("192.168.1.10"));
        let command = cx.new(|cx| InputState::new(window, cx).placeholder("uname -a"));
        let mut subscriptions = vec![cx.observe(&service, |_, _, cx| cx.notify())];
        for input in [&password, &repeat, &remote_password, &address, &command] {
            subscriptions.push(cx.subscribe(input, |_, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
        }
        subscriptions.push(
            cx.subscribe_in(&address, window, |_, input, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let value = input.read(cx).value().trim().to_owned();
                    if !value.is_empty() {
                        window.dispatch_action(Box::new(LanAction(LanCommand::Inspect(value))), cx);
                    }
                }
            }),
        );
        subscriptions.push(cx.subscribe_in(
            &remote_password,
            window,
            |_, input, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let value = input.read(cx).value().trim().to_owned();
                    if !value.is_empty() {
                        window.dispatch_action(
                            Box::new(LanAction(LanCommand::PasswordPair(Secret::new(value)))),
                            cx,
                        );
                        input.update(cx, |state, cx| state.set_value("", window, cx));
                    }
                }
            },
        ));
        Self {
            service,
            password,
            repeat,
            address,
            remote_password,
            command,
            _subscriptions: subscriptions,
        }
    }
}

pub(super) fn button(
    id: impl Into<ElementId>,
    label: SharedString,
    command: LanCommand,
    disabled: bool,
) -> Button {
    Button::new(id)
        .small()
        .outline()
        .label(label)
        .disabled(disabled)
        .on_click(move |_, window, cx| {
            window.dispatch_action(Box::new(LanAction(command.clone())), cx)
        })
}

fn hint(text: SharedString, cx: &App) -> impl IntoElement + use<> {
    div()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

fn empty(text: SharedString, cx: &App) -> impl IntoElement + use<> {
    div()
        .py_1p5()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text)
}

fn device_identity(name: &str, endpoint: &str, cx: &App) -> impl IntoElement + use<> {
    v_flex()
        .gap_0p5()
        .min_w_0()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(name.to_owned()),
        )
        .child(
            div()
                .font_family(cx.theme().mono_font_family.clone())
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(endpoint.to_owned()),
        )
}

fn confirm_forget(id: String, name: String, window: &mut Window, cx: &mut App) {
    crate::shared::confirm_danger(
        t!("lan.forget_title", name = name),
        Some(t!("lan.forget_confirm")),
        t!("lan.forget"),
        Rc::new(move |window, cx| {
            window.dispatch_action(Box::new(LanAction(LanCommand::Forget(id.clone()))), cx);
        }),
        window,
        cx,
    );
}

fn card(cx: &App) -> Div {
    v_flex()
        .w_full()
        .min_w_0()
        .gap_2p5()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().group_box)
}

fn password_valid(password: &str, repeat: &str) -> bool {
    password.chars().count() >= shellrs_lan::MIN_PAIRING_PASSWORD_CHARS
        && password.len() <= 1024
        && password == repeat
}

impl LanPage {
    pub(crate) fn has_firewall(&self, cx: &App) -> bool {
        self.service.read(cx).firewall_backend.is_supported()
    }

    fn status_text(service: &LanService) -> String {
        if service.core().is_some_and(|core| core.is_waking()) {
            t!("lan.wake.waiting").to_string()
        } else if !service.available() && !service.busy && service.status.is_empty() {
            t!("lan.unavailable").to_string()
        } else {
            service.status.clone()
        }
    }

    fn discoverable_switch(&self, service: &LanService, _cx: &App) -> Switch {
        let busy = service.busy;
        let available = service.available();
        Switch::new("lan-discoverable")
            .label(t!("lan.discoverable"))
            .checked(service.core().is_some_and(|core| core.is_discoverable()))
            .disabled(busy || !available)
            .on_change(|discoverable, window, cx| {
                window.dispatch_action(
                    Box::new(LanAction(LanCommand::SetDiscoverable(*discoverable))),
                    cx,
                );
            })
    }

    fn enable_switch(&self, service: &LanService, _cx: &App) -> Switch {
        let wanted =
            service.enabled() || service.core().is_some_and(|core| core.enabled_on_start());
        let busy = service.busy;
        let available = service.available();
        Switch::new("lan-enable")
            .label(t!("lan.enable"))
            .checked(wanted)
            .disabled(busy || !available || (!wanted && !service.has_password()))
            .on_change(|enabled, window, cx| {
                let command = if *enabled {
                    LanCommand::Enable
                } else {
                    LanCommand::Disable
                };
                window.dispatch_action(Box::new(LanAction(command)), cx);
            })
    }

    fn status_line(service: &LanService, cx: &App) -> impl IntoElement + use<> {
        let status = Self::status_text(service);
        let unavailable = !service.available();
        h_flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .when(service.busy, |row| row.child(Spinner::new().xsmall()))
            .child(
                div()
                    .id("lan-status")
                    .role(Role::Status)
                    .test_support()
                    .aria_label(status.clone())
                    .text_xs()
                    .text_color(if service.busy {
                        cx.theme().foreground
                    } else if unavailable {
                        cx.theme().warning
                    } else {
                        cx.theme().muted_foreground
                    })
                    .child(status),
            )
    }

    fn password_fields(&self, busy: bool, available: bool, cx: &App) -> impl IntoElement {
        let password = self.password.read(cx).value().to_string();
        let repeat = self.repeat.read(cx).value().to_string();
        let valid = password_valid(&password, &repeat);
        let secret = Secret::new(password.clone());
        let saved = Secret::new(password);
        let clear_password = self.password.clone();
        let clear_password_saved = self.password.clone();
        let clear_repeat = self.repeat.clone();
        let clear_repeat_saved = self.repeat.clone();
        v_flex()
            .gap_2()
            .child(
                Input::new(&self.password)
                    .id("lan-password")
                    .content_type(InputContentType::Password)
                    .mask_toggle()
                    .small(),
            )
            .child(
                Input::new(&self.repeat)
                    .id("lan-password-repeat")
                    .content_type(InputContentType::Password)
                    .mask_toggle()
                    .small(),
            )
            .children((!repeat.is_empty() && !valid).then(|| {
                div()
                    .text_xs()
                    .text_color(cx.theme().danger)
                    .child(t!("lan.password_mismatch"))
            }))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("lan-setup")
                            .small()
                            .primary()
                            .label(t!("lan.setup_and_enable"))
                            .disabled(!valid || !available || busy)
                            .on_click({
                                let save = secret.clone();
                                move |_, window, cx| {
                                    window.dispatch_action(
                                        Box::new(LanAction(LanCommand::SetUp(save.clone()))),
                                        cx,
                                    );
                                    clear_password_saved
                                        .update(cx, |input, cx| input.set_value("", window, cx));
                                    clear_repeat
                                        .update(cx, |input, cx| input.set_value("", window, cx));
                                }
                            }),
                    )
                    .child(
                        Button::new("lan-save-password")
                            .small()
                            .outline()
                            .label(t!("lan.save_password"))
                            .disabled(!valid || !available || busy)
                            .on_click({
                                let save = saved.clone();
                                move |_, window, cx| {
                                    window.dispatch_action(
                                        Box::new(LanAction(LanCommand::SavePassword(save.clone()))),
                                        cx,
                                    );
                                    clear_password
                                        .update(cx, |input, cx| input.set_value("", window, cx));
                                    clear_repeat_saved
                                        .update(cx, |input, cx| input.set_value("", window, cx));
                                }
                            }),
                    ),
            )
    }

    fn connection_panel(&self, service: &LanService, cx: &App) -> AnyElement {
        let enabled = service.enabled();
        let available = service.available();
        let busy = service.busy;
        let status = Self::status_text(service);
        let show_status = !status.is_empty()
            && (busy || status != t!("lan.ready") || !available || service.waiting.is_some());
        if !service.has_password() {
            return card(cx)
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(CatalogIcon::Settings)
                                .small()
                                .text_color(cx.theme().primary),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(t!("lan.onboarding.title")),
                        ),
                )
                .child(hint(t!("lan.onboarding.help"), cx))
                .child(self.password_fields(busy, available, cx))
                .child(
                    h_flex()
                        .items_center()
                        .gap_4()
                        .flex_wrap()
                        .child(self.discoverable_switch(service, cx)),
                )
                .child(hint(t!("lan.discoverable_help"), cx))
                .child(Self::status_line(service, cx))
                .into_any_element();
        }
        if !enabled {
            return card(cx)
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .flex_wrap()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(t!("lan.disabled.title")),
                        )
                        .child(self.enable_switch(service, cx)),
                )
                .child(hint(t!("lan.disabled.help"), cx))
                .child(self.discoverable_switch(service, cx))
                .child(hint(t!("lan.discoverable_help"), cx))
                .when(show_status || !available, |panel| {
                    panel.child(Self::status_line(service, cx))
                })
                .into_any_element();
        }
        let addresses = service.addresses().to_vec();
        card(cx)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(div().size_2().rounded_full().bg(cx.theme().success))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t!("lan.enabled.title")),
                            ),
                    )
                    .child(self.enable_switch(service, cx)),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(hint(t!("lan.address_share_help"), cx))
                    .when(addresses.is_empty(), |panel| {
                        panel.child(hint(t!("lan.address_none"), cx))
                    })
                    .children(addresses.into_iter().map(|address| {
                        let copy = address;
                        Button::new(SharedString::from(format!("lan-copy-address-{address}")))
                            .xsmall()
                            .outline()
                            .icon(CatalogIcon::ClipboardCopy)
                            .label(address.to_string())
                            .tooltip(t!("lan.copy_address"))
                            .on_click(move |_, window, cx| {
                                window.dispatch_action(
                                    Box::new(LanAction(LanCommand::CopyAddress(copy))),
                                    cx,
                                );
                            })
                    })),
            )
            .child(self.discoverable_switch(service, cx))
            .when(show_status, |panel| {
                panel.child(Self::status_line(service, cx))
            })
            .when(cfg!(windows), |panel| {
                let power = t!(
                    if service.core().is_some_and(|core| core.is_sleep_inhibited()) {
                        "lan.power.active"
                    } else {
                        "lan.power.idle"
                    }
                );
                panel.child(
                    div()
                        .id("lan-power-status")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(power.clone())
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(power),
                )
            })
            .into_any_element()
    }

    fn remote_hosts(&self, service: &LanService, cx: &App) -> AnyElement {
        let enabled = service.enabled();
        let mut list = v_flex().gap_2();
        for host in &service.remote {
            let id = host.id.clone();
            list = list.child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .child(
                        Checkbox::new(SharedString::from(format!("lan-remote-host-{id}")))
                            .label(format!(
                                "{} · {}@{}:{}",
                                host.name, host.user, host.address, host.port
                            ))
                            .checked(service.host.as_deref() == Some(id.as_str()))
                            .on_click(move |_, window, cx| {
                                window.dispatch_action(
                                    Box::new(LanAction(LanCommand::SelectHost(id.clone()))),
                                    cx,
                                );
                            }),
                    )
                    .children(service.peer.as_ref().map(|peer| {
                        button(
                            SharedString::from(format!("lan-open-host-{}", host.id)),
                            t!("lan.open_ssh_terminal"),
                            LanCommand::OpenHost {
                                peer: peer.clone(),
                                host: host.id.clone(),
                            },
                            !enabled || !service.is_remote_execution_allowed(),
                        )
                    })),
            );
        }
        if !service.remote.is_empty() {
            list = list
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .items_center()
                        .child(Input::new(&self.command).id("lan-command").small())
                        .child(button(
                            "lan-execute",
                            t!("lan.execute"),
                            LanCommand::Execute(self.command.read(cx).value().to_string()),
                            !enabled
                                || !service.is_remote_execution_allowed()
                                || service.running
                                || service.host.is_none(),
                        ))
                        .child(button(
                            "lan-cancel",
                            t!("lan.cancel"),
                            LanCommand::Cancel,
                            !service.running,
                        )),
                )
                .child(
                    div()
                        .id("lan-output")
                        .test_support()
                        .aria_label(String::from_utf8_lossy(&service.output).to_string())
                        .max_h_40()
                        .overflow_y_scrollbar()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_sm()
                        .child(String::from_utf8_lossy(&service.output).to_string()),
                );
        }
        list.into_any_element()
    }

    fn paired_panel(&self, service: &LanService, cx: &App) -> AnyElement {
        let peers = service.peers();
        let enabled = service.enabled();
        let busy = service.busy;
        let mut panel = v_flex().gap_2().child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(t!("lan.paired.title")),
        );
        if peers.is_empty() {
            panel = panel.child(empty(t!("lan.empty.paired"), cx));
            return panel.into_any_element();
        }
        panel = panel.child(hint(t!("lan.files.hint"), cx));
        for device in peers {
            let id = device.id.clone();
            let pinned = service.core().is_some_and(|core| core.is_pinned(&id));
            let available = enabled && service.file_task.is_none();
            let drop_id = id.clone();
            let presence = if service.online.contains(&id) {
                t!("lan.online")
            } else if service.discovered() {
                t!("lan.offline")
            } else {
                t!("lan.unverified")
            };
            let selected_devices = service.device_peer.as_deref() == Some(id.as_str());
            let selected_hosts = service.peer.as_deref() == Some(id.as_str());
            let wake = if service.core().is_some_and(|core| core.has_wake_info(&id)) {
                Some(t!("lan.wake.badge"))
            } else {
                None
            };
            let mut entry = card(cx)
                .id(SharedString::from(format!("lan-peer-{id}")))
                .test_support()
                .when(available, |card| {
                    card.drag_over::<ExternalPaths>(|style, _, _, cx| {
                        style.border_color(cx.theme().primary).bg(cx.theme().muted)
                    })
                    .on_drop(move |paths: &ExternalPaths, window, cx| {
                        if !paths.paths().is_empty() {
                            window.dispatch_action(
                                Box::new(LanAction(LanCommand::SendFiles(
                                    drop_id.clone(),
                                    paths.paths().to_vec(),
                                ))),
                                cx,
                            );
                        }
                    })
                })
                .border_color(if selected_devices || selected_hosts {
                    cx.theme().primary.opacity(0.55)
                } else {
                    cx.theme().border
                })
                .child(
                    h_flex()
                        .justify_between()
                        .items_start()
                        .gap_3()
                        .flex_wrap()
                        .child(device_identity(
                            &device.name,
                            &device.endpoint.to_string(),
                            cx,
                        ))
                        .when(enabled, |row| {
                            row.child(
                                div()
                                    .id(SharedString::from(format!("lan-presence-{id}")))
                                    .test_support()
                                    .role(Role::Status)
                                    .aria_label(presence.clone())
                                    .text_xs()
                                    .text_color(if service.online.contains(&id) {
                                        cx.theme().success
                                    } else {
                                        cx.theme().muted_foreground
                                    })
                                    .child(presence),
                            )
                        })
                        .when_some(wake, |row, wake| {
                            row.child(
                                div()
                                    .id(SharedString::from(format!("lan-wake-badge-{id}")))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(cx.theme().success.opacity(0.12))
                                    .text_xs()
                                    .text_color(cx.theme().success)
                                    .tooltip({
                                        let tip = t!("lan.wake.tooltip");
                                        move |window, cx| {
                                            Tooltip::new(tip.clone()).build(window, cx)
                                        }
                                    })
                                    .child(wake),
                            )
                        }),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            button(
                                SharedString::from(format!("lan-peer-devices-{id}")),
                                t!("lan.devices.view"),
                                LanCommand::RefreshDevices(id.clone()),
                                !enabled || busy || service.running,
                            )
                            .when(selected_devices, |button| button.primary()),
                        )
                        .child(
                            button(
                                SharedString::from(format!("lan-hosts-{id}")),
                                t!("lan.view_hosts"),
                                LanCommand::RefreshHosts(id.clone()),
                                !enabled || busy || service.running,
                            )
                            .when(selected_hosts, |button| button.primary()),
                        )
                        .child(button(
                            SharedString::from(format!("lan-send-{id}")),
                            t!("lan.files.send"),
                            LanCommand::SendFiles(id.clone(), Vec::new()),
                            !available,
                        ))
                        .child(
                            button(
                                SharedString::from(format!("lan-pin-{id}")),
                                if pinned {
                                    t!("lan.unpin")
                                } else {
                                    t!("lan.pin")
                                },
                                LanCommand::Pin(id.clone(), !pinned),
                                busy,
                            )
                            .ghost()
                            .selected(pinned),
                        )
                        .child(
                            Button::new(SharedString::from(format!("lan-forget-{id}")))
                                .small()
                                .ghost()
                                .label(t!("lan.forget"))
                                .disabled(busy)
                                .icon(CatalogIcon::Trash)
                                .on_click({
                                    let id = id.clone();
                                    let name = device.name.clone();
                                    move |_, window, cx| {
                                        confirm_forget(id.clone(), name.clone(), window, cx);
                                    }
                                }),
                        ),
                );
            if selected_devices {
                entry = entry.child(super::device_page::remote(service, cx));
            }
            if selected_hosts {
                entry = entry.child(self.remote_hosts(service, cx));
            }
            panel = panel.child(entry);
        }
        panel.into_any_element()
    }

    fn connect_new_panel(&self, service: &LanService, cx: &App) -> AnyElement {
        let enabled = service.enabled();
        let busy = service.busy;
        let mut panel = card(cx).child(
            h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("lan.connect.title")),
                )
                .child(hint(t!("lan.connect.subtitle"), cx)),
        );
        if let Some(device) = &service.candidate {
            let waiting = service.waiting.is_some();
            let identity = t!(
                "lan.target_identity",
                address = device.endpoint.to_string(),
                identity = device.id.clone()
            );
            let remote_secret = Secret::new(self.remote_password.read(cx).value().to_string());
            let can_pair = !remote_secret.expose().is_empty() && enabled && !busy && !waiting;
            let clear = self.remote_password.clone();
            panel = panel
                .child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child(device.name.clone()),
                        )
                        .child(
                            div()
                                .id("lan-target-identity")
                                .test_support()
                                .role(Role::Label)
                                .aria_label(identity.clone())
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(identity),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t!(
                                    "lan.pair_code",
                                    code = service
                                        .core()
                                        .map(|core| device.pairing_code(core.id()))
                                        .unwrap_or_default()
                                )),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Input::new(&self.remote_password)
                                .id("lan-remote-password")
                                .content_type(InputContentType::Password)
                                .mask_toggle()
                                .small(),
                        )
                        .child(
                            Button::new("lan-password-pair")
                                .small()
                                .primary()
                                .label(t!("lan.password_pair"))
                                .disabled(!can_pair)
                                .on_click(move |_, window, cx| {
                                    window.dispatch_action(
                                        Box::new(LanAction(LanCommand::PasswordPair(
                                            remote_secret.clone(),
                                        ))),
                                        cx,
                                    );
                                    clear.update(cx, |input, cx| input.set_value("", window, cx));
                                }),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(button(
                            "lan-request-pair",
                            t!("lan.request_pair"),
                            LanCommand::RequestPair,
                            busy || !enabled || waiting,
                        ))
                        .child(
                            button(
                                "lan-back-to-computers",
                                t!("lan.back"),
                                LanCommand::BackToComputers,
                                busy,
                            )
                            .ghost(),
                        ),
                );
            return panel.into_any_element();
        }
        let mut discovered = v_flex().gap_2();
        if service.discovered() && service.devices.is_empty() {
            discovered = discovered.child(empty(t!("lan.empty.discovered"), cx));
        }
        for device in &service.devices {
            discovered = discovered.child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(device_identity(
                        &device.name,
                        &device.endpoint.to_string(),
                        cx,
                    ))
                    .child(button(
                        SharedString::from(format!("lan-connect-{}", device.id)),
                        t!("lan.connect.action"),
                        LanCommand::Inspect(device.endpoint.to_string()),
                        busy,
                    )),
            );
        }
        panel
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .child(self.address_input())
                    .child(
                        button(
                            "lan-inspect",
                            t!("lan.connect.action"),
                            LanCommand::Inspect(self.address.read(cx).value().trim().to_owned()),
                            !enabled || busy || self.address.read(cx).value().trim().is_empty(),
                        )
                        .primary(),
                    )
                    .child(button(
                        "lan-discover",
                        t!("lan.discover"),
                        LanCommand::Discover,
                        !enabled || busy || service.discovery_task.is_some(),
                    )),
            )
            .child(hint(t!("lan.connect.address_help"), cx))
            .when(service.discovery_task.is_some(), |panel| {
                panel.child(
                    h_flex()
                        .gap_2()
                        .child(Spinner::new().xsmall())
                        .child(hint(t!("lan.discovering"), cx)),
                )
            })
            .when(
                service.discovered() || !service.devices.is_empty(),
                |panel| {
                    panel
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(cx.theme().muted_foreground)
                                .child(t!("lan.discovered.title")),
                        )
                        .child(discovered)
                },
            )
            .into_any_element()
    }

    fn address_input(&self) -> Input {
        Input::new(&self.address).id("lan-address").small()
    }

    fn connect_panel(&self, service: &LanService, cx: &App) -> AnyElement {
        v_flex()
            .id("lan-connect-tab")
            .test_support()
            .gap_3()
            .child(self.connection_panel(service, cx))
            .child(self.paired_panel(service, cx))
            .child(self.connect_new_panel(service, cx))
            .into_any_element()
    }

    fn share_panel(&self, service: &LanService, cx: &App) -> AnyElement {
        let selected = service.selected_hosts();
        let shared_hosts = service.local_hosts();
        let busy = service.busy;
        let available = service.available();
        let mut view = v_flex()
            .id("lan-share-tab")
            .test_support()
            .gap_3()
            .child(super::device_page::local(service, cx));
        view = view.child(
            card(cx)
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(t!("lan.shared_hosts")),
                )
                .child(
                    Checkbox::new("lan-allow-execution")
                        .label(t!("lan.allow_execution"))
                        .checked(service.permits_execution())
                        .disabled(!available || busy)
                        .on_click(|checked, window, cx| {
                            window.dispatch_action(
                                Box::new(LanAction(LanCommand::AllowExecution(*checked))),
                                cx,
                            );
                        }),
                )
                .when(shared_hosts.is_empty(), |card| {
                    card.child(empty(t!("lan.empty.shared_hosts"), cx))
                })
                .children(shared_hosts.iter().map(|host| {
                    let id = host.id.clone();
                    Checkbox::new(SharedString::from(format!("lan-share-{id}")))
                        .label(format!(
                            "{} · {}@{}:{}",
                            host.name, host.user, host.address, host.port
                        ))
                        .checked(selected.contains(&id))
                        .disabled(busy)
                        .on_click(move |value, window, cx| {
                            window.dispatch_action(
                                Box::new(LanAction(LanCommand::ShareHost(id.clone(), *value))),
                                cx,
                            );
                        })
                })),
        );
        view.into_any_element()
    }

    fn access_panel(&self, service: &LanService, cx: &App) -> AnyElement {
        let view = v_flex()
            .id("lan-access-tab")
            .test_support()
            .gap_3()
            .child(super::device_page::permissions(service, cx))
            .child(
                card(cx)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(t!("lan.authorized_devices")),
                    )
                    .when(service.grants().is_empty(), |card| {
                        card.child(empty(t!("lan.empty.authorizations"), cx))
                    })
                    .children(service.grants().iter().map(|grant| {
                        let id = grant.id.clone();
                        let permission_id = id.clone();
                        card(cx)
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(div().text_sm().child(grant.name.clone()))
                                    .child(button(
                                        SharedString::from(format!("lan-revoke-{id}")),
                                        t!("lan.revoke"),
                                        LanCommand::Revoke(id.clone()),
                                        false,
                                    )),
                            )
                            .child(
                                Checkbox::new(SharedString::from(format!("lan-grant-exec-{id}")))
                                    .label(t!("lan.grant_execute"))
                                    .checked(grant.execute && service.permits_execution())
                                    .disabled(!service.permits_execution())
                                    .on_click(move |execute, window, cx| {
                                        window.dispatch_action(
                                            Box::new(LanAction(
                                                LanCommand::SetExecutionPermission(
                                                    permission_id.clone(),
                                                    *execute,
                                                ),
                                            )),
                                            cx,
                                        )
                                    }),
                            )
                    })),
            )
            .child(
                card(cx)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(t!("lan.blacklist")),
                    )
                    .child(hint(t!("lan.section.blacklist_help"), cx))
                    .when(service.blocked().is_empty(), |card| {
                        card.child(empty(t!("lan.empty.blacklist"), cx))
                    })
                    .children(service.blocked().iter().map(|address| {
                        h_flex()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_sm()
                                    .child(address.to_string()),
                            )
                            .child(button(
                                SharedString::from(format!("lan-unblock-{address}")),
                                t!("lan.unblock"),
                                LanCommand::Unblock(*address),
                                false,
                            ))
                    })),
            );
        view.into_any_element()
    }

    fn settings_section(
        &self,
        section: SettingsSection,
        service: &LanService,
        cx: &App,
    ) -> AnyElement {
        if section == SettingsSection::Password {
            return card(cx)
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("lan.section.password")),
                )
                .child(hint(t!("lan.password_help"), cx))
                .child(self.password_fields(service.busy, service.available(), cx))
                .into_any_element();
        }
        let view = v_flex().id(section.id()).test_support().gap_2().child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(section.title()),
        );
        if section == SettingsSection::Firewall {
            return card(cx)
                .child(view.children(super::firewall::section(service, cx)))
                .into_any_element();
        }
        let identity = service
            .core()
            .map(|core| core.id().to_owned())
            .unwrap_or_default();
        let view = view
            .child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .items_center()
                    .child(self.enable_switch(service, cx))
                    .child(self.discoverable_switch(service, cx)),
            )
            .child(hint(t!("lan.network_help"), cx))
            .child(Self::status_line(service, cx))
            .child({
                let power = t!(
                    if service.core().is_some_and(|core| core.is_sleep_inhibited()) {
                        "lan.power.active"
                    } else {
                        "lan.power.idle"
                    }
                );
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .when(cfg!(windows), |row| {
                        row.child(
                            div()
                                .id("lan-power-status")
                                .test_support()
                                .role(Role::Status)
                                .aria_label(power.clone())
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(power),
                        )
                    })
                    .child(button(
                        "lan-power-guide",
                        t!("lan.power.guide"),
                        LanCommand::ShowPowerHelp,
                        false,
                    ))
            })
            .child(
                div()
                    .id("lan-identity")
                    .role(Role::Label)
                    .aria_label(identity.clone())
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(identity),
            );
        card(cx).child(view).into_any_element()
    }

    fn settings_panel(&self, service: &LanService, cx: &App) -> AnyElement {
        v_flex()
            .id("lan-settings-tab")
            .test_support()
            .gap_4()
            .children(
                SettingsSection::ALL
                    .into_iter()
                    .filter(|section| {
                        *section != SettingsSection::Firewall || self.has_firewall(cx)
                    })
                    .map(|section| self.settings_section(section, service, cx)),
            )
            .into_any_element()
    }

    fn tab_bar(&self, current: LanTab) -> impl IntoElement {
        h_flex()
            .gap_1()
            .flex_wrap()
            .children(LanTab::ALL.into_iter().map(|tab| {
                let button = Button::new(SharedString::from(format!("lan-tab-{}", tab.key())))
                    .small()
                    .icon(tab.icon())
                    .label(tab.label())
                    .selected(tab == current)
                    .on_click(move |_, window, cx| {
                        window.dispatch_action(Box::new(LanAction(LanCommand::ShowTab(tab))), cx);
                    });
                if tab == current {
                    button.primary()
                } else {
                    button.ghost()
                }
            }))
    }

    pub(crate) fn render_settings(&self, cx: &App) -> AnyElement {
        let service = self.service.read(cx);
        let current = service.tab();
        let status = service.status.clone();
        let ready = t!("lan.ready");
        let busy = service.busy;
        let show_status = busy || (!status.is_empty() && status != ready);
        let content = match current {
            LanTab::Connect => {
                let service = self.service.read(cx);
                self.connect_panel(service, cx)
            }
            LanTab::Share => self.share_panel(service, cx),
            LanTab::Access => self.access_panel(service, cx),
            LanTab::Activity => v_flex()
                .id("lan-activity-tab")
                .test_support()
                .gap_3()
                .child(super::device_page::activity(service, cx))
                .into_any_element(),
            LanTab::Settings => self.settings_panel(service, cx),
        };
        v_flex()
            .id("lan-settings")
            .test_support()
            .gap_3()
            .child(self.tab_bar(current))
            .when(service.file_task.is_some(), |view| {
                view.child(
                    h_flex()
                        .gap_2()
                        .child(Spinner::new().xsmall())
                        .child(button(
                            "lan-files-cancel",
                            t!("lan.files.cancel"),
                            LanCommand::CancelFiles,
                            false,
                        )),
                )
            })
            .when(show_status, |view| {
                view.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .px_2p5()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(if busy {
                            cx.theme().info.opacity(0.4)
                        } else {
                            cx.theme().border
                        })
                        .when(busy, |row| row.child(Spinner::new().xsmall()))
                        .child(
                            div()
                                .id("lan-pair-status")
                                .test_support()
                                .role(Role::Status)
                                .aria_label(status.clone())
                                .text_sm()
                                .child(status),
                        ),
                )
            })
            .child(content)
            .into_any_element()
    }
}

impl Render for LanPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_settings(cx)
    }
}
