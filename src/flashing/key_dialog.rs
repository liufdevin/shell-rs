//! Dialog for inspecting and writing Allwinner eMMC Secure Storage (`szbaijie_key`)
//! across ADB, Serial, and SSH targets.
//!
//! Reading/probing requires no password; writing requires verifying the operation
//! password once per application session.

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputContentType, InputEvent, InputState},
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use zeroize::Zeroizing;

use super::key_store::{
    COMMON_PLATFORMS, KeyChannel, KeyProbeReport, KeyStatus, KeyTarget, KeyWriteSource,
    PlatformOrigin, SERIAL_BAUD_RATES, SerialHostHint, SharedKeyService, SshHostCandidate,
    TargetSpec, is_write_unlocked, mask_key_preview, verify_and_unlock_write,
};
use crate::app::CatalogIcon;
use crate::i18n::t;
use shellrs_aw::secure_storage::normalize_platform;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteMode {
    AutoFetch,
    Manual,
}

#[derive(Clone)]
enum StatusBanner {
    Info(SharedString),
    Success(SharedString),
    Error(SharedString),
}

struct KeyManagerView {
    service: SharedKeyService,
    ssh_hosts: Vec<SshHostCandidate>,
    serial_hints: Vec<SerialHostHint>,

    channel: KeyChannel,
    targets: Vec<KeyTarget>,
    selected_target_id: Option<String>,
    serial_baud: u32,
    discovering: bool,
    discover_error: Option<SharedString>,

    probing: bool,
    report: Option<KeyProbeReport>,
    reveal_full_key: bool,

    write_unlocked: bool,
    password_input: Entity<InputState>,
    password_error: Option<SharedString>,

    write_mode: WriteMode,
    platform_input: Entity<InputState>,
    platform_origin: Option<PlatformOrigin>,
    last_auto_platform: Option<String>,
    manual_key_input: Entity<InputState>,
    writing: bool,
    status: Option<StatusBanner>,

    _subscriptions: Vec<Subscription>,
}

/// Open the Allwinner device key management dialog.
pub fn open_key_manager_dialog(
    service: SharedKeyService,
    ssh_hosts: Vec<SshHostCandidate>,
    serial_hints: Vec<SerialHostHint>,
    window: &mut Window,
    cx: &mut App,
) {
    if window.has_active_dialog(cx) {
        return;
    }
    let view = cx.new(|cx| KeyManagerView::new(service, ssh_hosts, serial_hints, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title(t!("flashing.key.title"))
            .width(px(580.))
            .child(view.clone())
            .footer(
                Button::new("flashing-key-close")
                    .outline()
                    .label(t!("flashing.key.close"))
                    .on_click(|_, window, cx| {
                        window.close_dialog(cx);
                    }),
            )
    });
}

impl KeyManagerView {
    fn new(
        service: SharedKeyService,
        ssh_hosts: Vec<SshHostCandidate>,
        serial_hints: Vec<SerialHostHint>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(t!("flashing.key.password_placeholder"))
        });
        let platform_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("flashing.key.platform_placeholder"))
        });
        let manual_key_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("flashing.key.manual_placeholder"))
        });

        let pw_sub = cx.subscribe_in(&password_input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.unlock_write(window, cx);
            }
        });
        let platform_sub = cx.subscribe(&platform_input, |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                let current = input.read(cx).value().trim().to_ascii_lowercase();
                if this.last_auto_platform.as_deref() != Some(current.as_str()) {
                    this.platform_origin = None;
                }
                cx.notify();
            }
        });

        let mut this = Self {
            service,
            ssh_hosts,
            serial_hints,
            channel: KeyChannel::Adb,
            targets: Vec::new(),
            selected_target_id: None,
            serial_baud: 115_200,
            discovering: false,
            discover_error: None,
            probing: false,
            report: None,
            reveal_full_key: false,
            write_unlocked: is_write_unlocked(),
            password_input,
            password_error: None,
            write_mode: WriteMode::AutoFetch,
            platform_input,
            platform_origin: None,
            last_auto_platform: None,
            manual_key_input,
            writing: false,
            status: None,
            _subscriptions: vec![pw_sub, platform_sub],
        };
        this.refresh_targets(window, cx);
        this
    }

    fn is_busy(&self) -> bool {
        self.discovering || self.probing || self.writing
    }

    fn selected_target(&self) -> Option<KeyTarget> {
        let id = self.selected_target_id.as_deref()?;
        let mut target = self.targets.iter().find(|t| t.id == id)?.clone();
        if let TargetSpec::Serial { baud, .. } = &mut target.spec {
            *baud = self.serial_baud;
        }
        Some(target)
    }

    fn select_channel(&mut self, channel: KeyChannel, window: &mut Window, cx: &mut Context<Self>) {
        if self.channel == channel || self.is_busy() {
            return;
        }
        self.channel = channel;
        self.targets.clear();
        self.selected_target_id = None;
        self.report = None;
        self.status = None;
        self.discover_error = None;
        self.refresh_targets(window, cx);
    }

    fn refresh_targets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        self.discovering = true;
        self.discover_error = None;
        self.status = None;
        cx.notify();

        let service = self.service.clone();
        let channel = self.channel;
        let ssh_hosts = self.ssh_hosts.clone();
        let serial_hints = self.serial_hints.clone();
        let previous_id = self.selected_target_id.clone();

        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(
                    async move { service.discover(channel, &ssh_hosts, &serial_hints) },
                )
                .await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.discovering = false;
                if this.channel != channel {
                    return;
                }
                match result {
                    Ok(targets) => {
                        let next_selected = previous_id
                            .filter(|id| targets.iter().any(|t| &t.id == id))
                            .or_else(|| {
                                // Prefer an Allwinner device when multiple ADB devices exist.
                                targets
                                    .iter()
                                    .find(|t| t.allwinner_hint == Some(true))
                                    .or_else(|| targets.first())
                                    .map(|t| t.id.clone())
                            });
                        if let Some(selected_id) = &next_selected
                            && let Some(TargetSpec::Serial { baud, .. }) = targets
                                .iter()
                                .find(|t| &t.id == selected_id)
                                .map(|t| &t.spec)
                        {
                            this.serial_baud = *baud;
                        }
                        this.targets = targets;
                        this.selected_target_id = next_selected;
                        this.discover_error = None;
                    }
                    Err(error) => {
                        this.targets.clear();
                        this.selected_target_id = None;
                        this.discover_error = Some(error.into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn probe_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        let Some(target) = self.selected_target() else {
            self.status = Some(StatusBanner::Error(t!("flashing.key.no_target_selected")));
            cx.notify();
            return;
        };
        self.probing = true;
        self.reveal_full_key = false;
        self.status = Some(StatusBanner::Info(t!("flashing.key.probing")));
        cx.notify();

        let service = self.service.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.probe(&target) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.probing = false;
                match result {
                    Ok(report) => {
                        match report.suggested_platform() {
                            Some((suggested, origin)) => {
                                this.last_auto_platform = Some(suggested.clone());
                                this.platform_origin = Some(origin);
                                this.platform_input.update(cx, |input, cx| {
                                    input.set_value(suggested, window, cx);
                                });
                            }
                            None => {
                                this.last_auto_platform = None;
                                this.platform_origin = None;
                                this.platform_input.update(cx, |input, cx| {
                                    input.set_value("", window, cx);
                                });
                            }
                        }
                        this.status = None;
                        this.report = Some(report);
                    }
                    Err(error) => {
                        this.report = None;
                        this.status = Some(StatusBanner::Error(error.into()));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn unlock_write(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entered = Zeroizing::new(self.password_input.read(cx).value().to_string());
        if entered.is_empty() {
            self.password_error = Some(t!("flashing.key.password_empty"));
            cx.notify();
            return;
        }
        if verify_and_unlock_write(&entered) {
            self.write_unlocked = true;
            self.password_error = None;
            self.password_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
                input.set_masked(true, window, cx);
            });
            self.status = Some(StatusBanner::Success(t!("flashing.key.unlock_success")));
        } else {
            self.password_error = Some(t!("flashing.key.password_wrong"));
            self.password_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
                input.set_masked(true, window, cx);
            });
        }
        cx.notify();
    }

    fn write_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }
        if !self.write_unlocked || !is_write_unlocked() {
            self.write_unlocked = false;
            self.password_error = Some(t!("flashing.key.unlock_required"));
            cx.notify();
            return;
        }
        let Some(target) = self.selected_target() else {
            self.status = Some(StatusBanner::Error(t!("flashing.key.no_target_selected")));
            cx.notify();
            return;
        };
        let Some(report) = &self.report else {
            self.status = Some(StatusBanner::Error(t!("flashing.key.probe_first")));
            cx.notify();
            return;
        };
        if !report.can_write() {
            self.status = Some(StatusBanner::Error(
                report
                    .emmc_error
                    .clone()
                    .map(SharedString::from)
                    .unwrap_or_else(|| t!("flashing.key.not_writable")),
            ));
            cx.notify();
            return;
        }

        let source = match self.write_mode {
            WriteMode::AutoFetch => {
                let raw_platform = self.platform_input.read(cx).value().trim().to_owned();
                let Some(normalized) = normalize_platform(&raw_platform) else {
                    self.status = Some(StatusBanner::Error(t!("flashing.key.platform_invalid")));
                    cx.notify();
                    return;
                };
                KeyWriteSource::AutoFetch {
                    platform_override: Some(normalized),
                }
            }
            WriteMode::Manual => {
                let key = self.manual_key_input.read(cx).value().trim().to_owned();
                if key.is_empty() {
                    self.status = Some(StatusBanner::Error(t!("flashing.key.manual_empty")));
                    cx.notify();
                    return;
                }
                KeyWriteSource::Manual(key)
            }
        };

        self.writing = true;
        self.status = Some(StatusBanner::Info(t!("flashing.key.writing")));
        cx.notify();

        let service = self.service.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.write(&target, &source) })
                .await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.writing = false;
                match result {
                    Ok(done) => {
                        this.report = Some(done.report);
                        this.status = Some(StatusBanner::Success(t!(
                            "flashing.key.write_success",
                            len = done.written_key.len()
                        )));
                    }
                    Err(error) => {
                        this.status = Some(StatusBanner::Error(error.into()));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn channel_button(
        &self,
        id: &'static str,
        channel: KeyChannel,
        label: SharedString,
        icon: CatalogIcon,
        cx: &mut Context<Self>,
    ) -> Button {
        let active = self.channel == channel;
        let btn = Button::new(id)
            .small()
            .icon(icon)
            .label(label)
            .disabled(self.is_busy())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_channel(channel, window, cx);
            }));
        if active { btn.primary() } else { btn.outline() }
    }

    fn render_target_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();
        let selected_id = self.selected_target_id.clone();

        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(self.channel_button(
                                "flashing-key-channel-adb",
                                KeyChannel::Adb,
                                t!("flashing.key.channel_adb"),
                                CatalogIcon::Smartphone,
                                cx,
                            ))
                            .child(self.channel_button(
                                "flashing-key-channel-serial",
                                KeyChannel::Serial,
                                t!("flashing.key.channel_serial"),
                                CatalogIcon::Terminal,
                                cx,
                            ))
                            .child(self.channel_button(
                                "flashing-key-channel-ssh",
                                KeyChannel::Ssh,
                                t!("flashing.key.channel_ssh"),
                                CatalogIcon::Server,
                                cx,
                            )),
                    )
                    .child(
                        Button::new("flashing-key-refresh")
                            .small()
                            .outline()
                            .icon(CatalogIcon::RefreshCw)
                            .label(t!("flashing.key.refresh"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_targets(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().group_box)
                    .p_1p5()
                    .max_h(px(148.))
                    .overflow_y_scrollbar()
                    .child(if self.discovering {
                        div()
                            .px_2()
                            .py_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t!("flashing.key.discovering"))
                            .into_any_element()
                    } else if let Some(error) = &self.discover_error {
                        div()
                            .px_2()
                            .py_2()
                            .text_xs()
                            .text_color(cx.theme().danger)
                            .child(error.clone())
                            .into_any_element()
                    } else if self.targets.is_empty() {
                        div()
                            .px_2()
                            .py_2()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(match self.channel {
                                KeyChannel::Adb => t!("flashing.key.empty_adb"),
                                KeyChannel::Serial => t!("flashing.key.empty_serial"),
                                KeyChannel::Ssh => t!("flashing.key.empty_ssh"),
                            })
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_1()
                            .children(self.targets.iter().map(|target| {
                                let is_selected =
                                    selected_id.as_deref() == Some(target.id.as_str());
                                let target_id = target.id.clone();
                                let serial_default_baud = match target.spec {
                                    TargetSpec::Serial { baud, .. } => Some(baud),
                                    _ => None,
                                };
                                let badge = match target.allwinner_hint {
                                    Some(true) => Some((
                                        t!("flashing.key.badge_allwinner"),
                                        cx.theme().success,
                                    )),
                                    Some(false) => Some((
                                        t!("flashing.key.badge_non_allwinner"),
                                        cx.theme().warning,
                                    )),
                                    None => None,
                                };
                                h_flex()
                                    .id(SharedString::from(format!(
                                        "flashing-key-target-{}",
                                        target.id
                                    )))
                                    .test_support()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .px_2()
                                    .py_1p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(if is_selected {
                                        cx.theme().primary
                                    } else {
                                        cx.theme().transparent
                                    })
                                    .bg(if is_selected {
                                        cx.theme().accent
                                    } else {
                                        cx.theme().transparent
                                    })
                                    .when(!busy, |row| {
                                        row.on_click(cx.listener(move |this, _, _, cx| {
                                            if this.selected_target_id.as_deref()
                                                != Some(target_id.as_str())
                                            {
                                                this.selected_target_id = Some(target_id.clone());
                                                if let Some(baud) = serial_default_baud {
                                                    this.serial_baud = baud;
                                                }
                                                this.report = None;
                                                this.status = None;
                                                cx.notify();
                                            }
                                        }))
                                    })
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_medium()
                                                    .truncate()
                                                    .text_color(cx.theme().foreground)
                                                    .child(target.label.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .truncate()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(target.detail.clone()),
                                            ),
                                    )
                                    .when_some(badge, |row, (label, color)| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .border_1()
                                                .border_color(color)
                                                .text_xs()
                                                .text_color(color)
                                                .child(label),
                                        )
                                    })
                            }))
                            .into_any_element()
                    }),
            )
            .when(self.channel == KeyChannel::Serial, |section| {
                section.child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .flex_wrap()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(t!("flashing.key.baud_label")),
                        )
                        .children(SERIAL_BAUD_RATES.iter().map(|&baud| {
                            let active = self.serial_baud == baud;
                            let btn = Button::new(("flashing-key-baud", baud as usize))
                                .xsmall()
                                .label(baud.to_string())
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.serial_baud = baud;
                                    cx.notify();
                                }));
                            if active { btn.primary() } else { btn.outline() }
                        })),
                )
            })
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t!("flashing.key.read_no_auth_hint")),
                    )
                    .child(
                        Button::new("flashing-key-probe")
                            .small()
                            .primary()
                            .icon(CatalogIcon::FileSearch)
                            .label(if self.probing {
                                t!("flashing.key.probing_short")
                            } else {
                                t!("flashing.key.probe")
                            })
                            .disabled(busy || self.selected_target_id.is_none())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.probe_selected(window, cx);
                            })),
                    ),
            )
    }

    fn render_report_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(report) = &self.report else {
            return div()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().group_box)
                .px_3()
                .py_2p5()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(t!("flashing.key.probe_empty_hint"))
                .into_any_element();
        };

        let (icon, headline, accent) = if !report.is_allwinner {
            (
                CatalogIcon::ShieldAlert,
                t!("flashing.key.result_non_allwinner"),
                cx.theme().danger,
            )
        } else {
            match &report.key_status {
                KeyStatus::Present {
                    write_protected: true,
                    ..
                } => (
                    CatalogIcon::ShieldCheck,
                    t!("flashing.key.result_present_protected"),
                    cx.theme().success,
                ),
                KeyStatus::Present { .. } => (
                    CatalogIcon::ShieldCheck,
                    t!("flashing.key.result_present"),
                    cx.theme().success,
                ),
                KeyStatus::Invalid { .. } => (
                    CatalogIcon::CircleAlert,
                    t!("flashing.key.result_invalid"),
                    cx.theme().warning,
                ),
                KeyStatus::Absent => (
                    CatalogIcon::CircleAlert,
                    t!("flashing.key.result_absent"),
                    cx.theme().warning,
                ),
                KeyStatus::Unavailable(_) => (
                    CatalogIcon::CircleAlert,
                    t!("flashing.key.result_unavailable"),
                    cx.theme().danger,
                ),
            }
        };

        let platform_text = match (
            report.sys_info.platform_raw.as_deref(),
            report.sys_info.platform_normalized.as_deref(),
        ) {
            (Some(raw), Some(norm)) if !raw.eq_ignore_ascii_case(norm) => format!("{raw} ({norm})"),
            (Some(raw), _) => raw.to_owned(),
            (None, _) => report
                .board_platform
                .clone()
                .or_else(|| report.hardware.clone())
                .unwrap_or_else(|| "—".into()),
        };

        let emmc_text = match (&report.emmc_device, report.emmc_layout_ok) {
            (Some(dev), true) => format!("{dev}（6 MiB 布局安全）"),
            (Some(dev), false) => format!("{dev}（布局冲突）"),
            (None, _) => "未检测到 eMMC".into(),
        };

        let key_detail = match &report.key_status {
            KeyStatus::Present {
                key,
                slot_index,
                write_protected,
            } => {
                let display = if self.reveal_full_key {
                    key.clone()
                } else {
                    mask_key_preview(key)
                };
                let copy_value = key.clone();
                Some(
                    v_flex()
                        .gap_1()
                        .pt_1p5()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .child(
                            h_flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(if *write_protected {
                                            format!("szbaijie_key（槽位 #{slot_index} · 写保护）")
                                        } else {
                                            format!("szbaijie_key（槽位 #{slot_index}）")
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(
                                            Button::new("flashing-key-reveal")
                                                .xsmall()
                                                .ghost()
                                                .icon(if self.reveal_full_key {
                                                    CatalogIcon::EyeOff
                                                } else {
                                                    CatalogIcon::Eye
                                                })
                                                .label(if self.reveal_full_key {
                                                    t!("flashing.key.hide_key")
                                                } else {
                                                    t!("flashing.key.show_key")
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.reveal_full_key = !this.reveal_full_key;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("flashing-key-copy")
                                                .xsmall()
                                                .ghost()
                                                .icon(CatalogIcon::ClipboardCopy)
                                                .label(t!("flashing.key.copy_key"))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            copy_value.clone(),
                                                        ),
                                                    );
                                                    this.status = Some(StatusBanner::Info(t!(
                                                        "flashing.key.copied"
                                                    )));
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("flashing-key-value")
                                .test_support()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_xs()
                                .text_color(cx.theme().foreground)
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(cx.theme().background)
                                .border_1()
                                .border_color(cx.theme().border)
                                .child(display),
                        )
                        .into_any_element(),
                )
            }
            KeyStatus::Invalid {
                value,
                slot_index,
                write_protected,
            } => Some(
                v_flex()
                    .gap_1()
                    .pt_1p5()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .id("flashing-key-invalid")
                            .test_support()
                            .text_xs()
                            .text_color(cx.theme().warning)
                            .child(if *write_protected {
                                t!(
                                    "flashing.key.invalid_protected_detail",
                                    slot = slot_index,
                                    value = value
                                )
                            } else {
                                t!(
                                    "flashing.key.invalid_detail",
                                    slot = slot_index,
                                    value = value
                                )
                            }),
                    )
                    .into_any_element(),
            ),
            KeyStatus::Unavailable(reason) => Some(
                div()
                    .text_xs()
                    .text_color(cx.theme().danger)
                    .child(reason.clone())
                    .into_any_element(),
            ),
            KeyStatus::Absent => None,
        };

        v_flex()
            .id("flashing-key-report")
            .test_support()
            .gap_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().group_box)
            .p_3()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(Icon::new(icon).small().text_color(accent))
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(accent)
                                    .child(headline),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(if report.is_allwinner {
                                t!("flashing.key.badge_allwinner")
                            } else {
                                t!("flashing.key.badge_non_allwinner")
                            }),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(meta_row(
                        t!("flashing.key.meta_platform"),
                        platform_text,
                        cx,
                    ))
                    .child(meta_row(t!("flashing.key.meta_emmc"), emmc_text, cx))
                    .when_some(report.sys_info.chipid.clone(), |col, chipid| {
                        col.child(meta_row(t!("flashing.key.meta_chipid"), chipid, cx))
                    })
                    .when_some(report.sys_info.uid.clone(), |col, uid| {
                        col.child(meta_row(t!("flashing.key.meta_uid"), uid, cx))
                    })
                    .when(!report.existing_items.is_empty(), |col| {
                        col.child(meta_row(
                            t!("flashing.key.meta_items"),
                            report.existing_items.join(", "),
                            cx,
                        ))
                    })
                    .when_some(report.emmc_error.clone(), |col, err| {
                        col.child(div().text_xs().text_color(cx.theme().danger).child(err))
                    }),
            )
            .when_some(key_detail, |card, detail| card.child(detail))
            .into_any_element()
    }

    fn render_write_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.is_busy();
        let can_write = self.report.as_ref().is_some_and(KeyProbeReport::can_write);
        let raw_platform = self.platform_input.read(cx).value();
        let resolved_platform = normalize_platform(raw_platform.trim());
        let has_uid = self
            .report
            .as_ref()
            .is_some_and(|report| report.sys_info.uid.is_some());
        let auto_ready =
            self.write_mode != WriteMode::AutoFetch || (resolved_platform.is_some() && has_uid);
        let write_ready = can_write && auto_ready;
        let already_present = self.report.as_ref().is_some_and(|r| {
            matches!(
                r.key_status,
                KeyStatus::Present {
                    write_protected: false,
                    ..
                }
            )
        });

        v_flex()
            .gap_2()
            .pt_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(if self.write_unlocked {
                                    CatalogIcon::ShieldCheck
                                } else {
                                    CatalogIcon::Lock
                                })
                                .small()
                                .text_color(
                                    if self.write_unlocked {
                                        cx.theme().success
                                    } else {
                                        cx.theme().muted_foreground
                                    },
                                ),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .text_color(cx.theme().foreground)
                                    .child(t!("flashing.key.write_section")),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if self.write_unlocked {
                                cx.theme().success
                            } else {
                                cx.theme().muted_foreground
                            })
                            .child(if self.write_unlocked {
                                t!("flashing.key.state_unlocked")
                            } else {
                                t!("flashing.key.state_locked")
                            }),
                    ),
            )
            .child(if !self.write_unlocked {
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(t!("flashing.key.password_hint")),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.password_input)
                                        .id("flashing-key-password")
                                        .small()
                                        .mask_toggle()
                                        .content_type(InputContentType::Password)
                                        .disabled(busy),
                                ),
                            )
                            .child(
                                Button::new("flashing-key-unlock")
                                    .small()
                                    .primary()
                                    .icon(CatalogIcon::KeyRound)
                                    .label(t!("flashing.key.unlock"))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.unlock_write(window, cx);
                                    })),
                            ),
                    )
                    .when_some(self.password_error.clone(), |col, error| {
                        col.child(
                            div()
                                .id("flashing-key-password-error")
                                .test_support()
                                .text_xs()
                                .text_color(cx.theme().danger)
                                .child(error),
                        )
                    })
                    .into_any_element()
            } else {
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child({
                                let btn = Button::new("flashing-key-mode-auto")
                                    .xsmall()
                                    .label(t!("flashing.key.mode_auto"))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.write_mode = WriteMode::AutoFetch;
                                        cx.notify();
                                    }));
                                if self.write_mode == WriteMode::AutoFetch {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                }
                            })
                            .child({
                                let btn = Button::new("flashing-key-mode-manual")
                                    .xsmall()
                                    .label(t!("flashing.key.mode_manual"))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.write_mode = WriteMode::Manual;
                                        cx.notify();
                                    }));
                                if self.write_mode == WriteMode::Manual {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                }
                            }),
                    )
                    .child(match self.write_mode {
                        WriteMode::AutoFetch => {
                            let origin_badge = match self.platform_origin {
                                Some(PlatformOrigin::SysInfo) => (
                                    t!("flashing.key.platform_origin_sysinfo"),
                                    cx.theme().success,
                                ),
                                Some(PlatformOrigin::ModelHint) => {
                                    (t!("flashing.key.platform_origin_model"), cx.theme().warning)
                                }
                                None if resolved_platform.is_some() => (
                                    t!("flashing.key.platform_origin_custom"),
                                    cx.theme().muted_foreground,
                                ),
                                None => (
                                    t!("flashing.key.platform_origin_missing"),
                                    cx.theme().danger,
                                ),
                            };
                            let uid_preview = self
                                .report
                                .as_ref()
                                .and_then(|r| r.sys_info.uid.as_deref())
                                .unwrap_or("—");
                            v_flex()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(t!("flashing.key.auto_hint")),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .flex_wrap()
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap_1p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_medium()
                                                        .text_color(cx.theme().foreground)
                                                        .child(t!("flashing.key.platform_label")),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(origin_badge.1)
                                                        .child(origin_badge.0),
                                                ),
                                        )
                                        .child(h_flex().items_center().gap_1().children(
                                            COMMON_PLATFORMS.iter().map(|&preset| {
                                                let active =
                                                    resolved_platform.as_deref() == Some(preset);
                                                let btn = Button::new(SharedString::from(format!(
                                                    "flashing-key-preset-{preset}"
                                                )))
                                                .xsmall()
                                                .label(preset)
                                                .disabled(busy)
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.platform_origin = None;
                                                        this.last_auto_platform = None;
                                                        this.platform_input.update(
                                                            cx,
                                                            |input, cx| {
                                                                input.set_value(preset, window, cx);
                                                            },
                                                        );
                                                        cx.notify();
                                                    },
                                                ));
                                                if active { btn.primary() } else { btn.outline() }
                                            }),
                                        )),
                                )
                                .child(
                                    Input::new(&self.platform_input)
                                        .id("flashing-key-platform")
                                        .small()
                                        .disabled(busy),
                                )
                                .child(
                                    div()
                                        .id("flashing-key-request-preview")
                                        .test_support()
                                        .font_family(cx.theme().mono_font_family.clone())
                                        .text_xs()
                                        .text_color(if resolved_platform.is_some() && has_uid {
                                            cx.theme().muted_foreground
                                        } else {
                                            cx.theme().warning
                                        })
                                        .child(match resolved_platform.as_deref() {
                                            Some(platform) if has_uid => t!(
                                                "flashing.key.request_preview",
                                                platform = platform,
                                                uid = uid_preview
                                            ),
                                            Some(_) => t!("flashing.key.uid_missing"),
                                            None => t!("flashing.key.platform_invalid"),
                                        }),
                                )
                                .into_any_element()
                        }
                        WriteMode::Manual => v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t!("flashing.key.manual_hint")),
                            )
                            .child(
                                Input::new(&self.manual_key_input)
                                    .id("flashing-key-manual")
                                    .small()
                                    .disabled(busy),
                            )
                            .into_any_element(),
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if already_present {
                                        cx.theme().warning
                                    } else {
                                        cx.theme().muted_foreground
                                    })
                                    .child(if self.report.is_none() {
                                        t!("flashing.key.probe_first")
                                    } else if !can_write {
                                        t!("flashing.key.not_writable")
                                    } else if !auto_ready {
                                        t!("flashing.key.platform_required")
                                    } else if already_present {
                                        t!("flashing.key.overwrite_warning")
                                    } else {
                                        t!("flashing.key.ready_to_write")
                                    }),
                            )
                            .child(
                                Button::new("flashing-key-write")
                                    .small()
                                    .primary()
                                    .icon(CatalogIcon::KeyRound)
                                    .label(if self.writing {
                                        t!("flashing.key.writing_short")
                                    } else if already_present {
                                        t!("flashing.key.overwrite_action")
                                    } else {
                                        t!("flashing.key.write_action")
                                    })
                                    .disabled(busy || !write_ready)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.write_selected(window, cx);
                                    })),
                            ),
                    )
                    .into_any_element()
            })
    }
}

fn meta_row(label: SharedString, value: String, cx: &App) -> impl IntoElement {
    h_flex()
        .items_start()
        .gap_2()
        .child(
            div()
                .w(px(64.))
                .flex_shrink_0()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(cx.theme().mono_font_family.clone())
                .text_xs()
                .text_color(cx.theme().foreground)
                .truncate()
                .child(value),
        )
}

impl Render for KeyManagerView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_3()
            .max_h(px(540.))
            .overflow_y_scrollbar()
            .child(self.render_target_section(cx))
            .child(self.render_report_section(cx))
            .child(self.render_write_section(cx))
            .when_some(self.status.clone(), |body, status| {
                let (text, color) = match status {
                    StatusBanner::Info(msg) => (msg, cx.theme().muted_foreground),
                    StatusBanner::Success(msg) => (msg, cx.theme().success),
                    StatusBanner::Error(msg) => (msg, cx.theme().danger),
                };
                body.child(
                    div()
                        .id("flashing-key-status")
                        .test_support()
                        .rounded_sm()
                        .border_1()
                        .border_color(color)
                        .px_2p5()
                        .py_1p5()
                        .text_xs()
                        .text_color(color)
                        .child(text),
                )
            })
    }
}
