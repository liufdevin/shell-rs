use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _, button::Button,
    checkbox::Checkbox, h_flex, scroll::ScrollableElement as _, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use shellrs_lan::{AuditAction, DeviceKind};

use super::{LanCommand, LanService, page::button};
use crate::app::LanAction;
use crate::i18n::t;

fn kind_label(kind: DeviceKind) -> SharedString {
    match kind {
        DeviceKind::Serial => t!("lan.devices.serial"),
        DeviceKind::Adb => t!("lan.devices.adb"),
    }
}

pub(super) fn local(service: &LanService, cx: &App) -> AnyElement {
    let core = service.core();
    let devices = core
        .as_ref()
        .map(|core| core.local_devices())
        .unwrap_or_default();
    let shared = core
        .as_ref()
        .map(|core| core.shared_devices())
        .unwrap_or_default();
    let enabled = core
        .as_ref()
        .is_some_and(|core| core.device_access_enabled());
    let mut section = v_flex()
        .gap_2()
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .flex_wrap()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(t!("lan.devices.local_title")),
                )
                .child(button(
                    "lan-refresh-local-devices",
                    t!("lan.devices.refresh_local"),
                    LanCommand::RefreshLocalDevices,
                    core.is_none() || service.busy,
                )),
        )
        .child(
            h_flex()
                .gap_3()
                .items_center()
                .flex_wrap()
                .child(
                    Checkbox::new("lan-device-access")
                        .label(t!("lan.devices.enable"))
                        .checked(enabled)
                        .disabled(core.is_none() || service.busy)
                        .on_click(|enabled, window, cx| {
                            window.dispatch_action(
                                Box::new(LanAction(LanCommand::EnableDeviceAccess(*enabled))),
                                cx,
                            )
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("lan.devices.enable_help")),
                ),
        );
    if devices.is_empty() {
        section = section.child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(t!("lan.devices.no_local")),
        );
    }
    for device in &devices {
        let id = device.id.clone();
        section = section.child(
            Checkbox::new(SharedString::from(format!("lan-device-share-{id}")))
                .label(format!(
                    "{} · {} · {}",
                    kind_label(device.kind),
                    device.name,
                    device.address
                ))
                .tooltip(device.detail.clone())
                .checked(shared.contains(&id))
                .disabled(service.busy)
                .on_click(move |shared, window, cx| {
                    window.dispatch_action(
                        Box::new(LanAction(LanCommand::ShareDevice(id.clone(), *shared))),
                        cx,
                    )
                }),
        );
    }
    if core.is_some() {
        for stale in shared
            .iter()
            .filter(|id| !devices.iter().any(|device| &device.id == *id))
        {
            section = section.child(button(
                SharedString::from(format!("lan-device-stale-{stale}")),
                t!("lan.devices.remove_missing", device = stale.clone()),
                LanCommand::ShareDevice(stale.clone(), false),
                false,
            ));
        }
    }
    section.into_any_element()
}

pub(super) fn permissions(service: &LanService, cx: &App) -> AnyElement {
    let core = service.core();
    let devices = core
        .as_ref()
        .map(|core| core.local_devices())
        .unwrap_or_default();
    let shared = core
        .as_ref()
        .map(|core| core.shared_devices())
        .unwrap_or_default();
    let mut section = v_flex().gap_2();
    let grants = service.grants();
    let selected = service
        .permission_peer
        .as_ref()
        .filter(|peer| grants.iter().any(|grant| &grant.id == *peer))
        .or_else(|| grants.first().map(|grant| &grant.id));
    section = section.child(
        div()
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .child(t!("lan.devices.permissions")),
    );
    if grants.is_empty() {
        return section
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("lan.empty.authorizations")),
            )
            .into_any_element();
    }
    let mut choices = h_flex().gap_2().flex_wrap();
    for grant in &grants {
        let peer = grant.id.clone();
        choices = choices.child(
            Button::new(SharedString::from(format!("lan-device-peer-{peer}")))
                .small()
                .outline()
                .label(grant.name.clone())
                .selected(selected == Some(&peer))
                .on_click(move |_, window, cx| {
                    window.dispatch_action(
                        Box::new(LanAction(LanCommand::ManageDevicePermissions(peer.clone()))),
                        cx,
                    )
                }),
        );
    }
    section = section.child(choices);
    if let (Some(core), Some(peer)) = (&core, selected) {
        let allowed = core.device_permissions(peer);
        section = section.child(
            h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .flex_wrap()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("lan.devices.granted_count", count = allowed.len())),
                )
                .child(button(
                    SharedString::from(format!("lan-device-revoke-{peer}")),
                    t!("lan.devices.revoke_control"),
                    LanCommand::RevokeDevices(peer.clone()),
                    allowed.is_empty(),
                )),
        );
        if devices.iter().all(|device| !shared.contains(&device.id)) {
            section = section.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("lan.empty.shared_devices")),
            );
        }
        for device in devices.iter().filter(|device| shared.contains(&device.id)) {
            let (peer, id) = (peer.clone(), device.id.clone());
            section = section.child(
                Checkbox::new(SharedString::from(format!("lan-device-grant-{peer}-{id}")))
                    .label(format!(
                        "{} · {} · {}",
                        kind_label(device.kind),
                        device.name,
                        device.address
                    ))
                    .checked(allowed.contains(&id))
                    .on_click(move |allowed, window, cx| {
                        window.dispatch_action(
                            Box::new(LanAction(LanCommand::GrantDevice {
                                peer: peer.clone(),
                                device: id.clone(),
                                allowed: *allowed,
                            })),
                            cx,
                        )
                    }),
            );
        }
    }
    section
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(t!("lan.devices.permission_help_short")),
        )
        .into_any_element()
}

pub(super) fn remote(service: &LanService, cx: &App) -> AnyElement {
    let mut section = v_flex().gap_2().child(
        div()
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .child(t!("lan.devices.remote_title")),
    );
    if let Some(peer) = &service.device_peer {
        if service.remote_devices.is_empty() {
            section = section.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("lan.devices.no_remote")),
            );
        }
        for device in &service.remote_devices {
            section = section.child(
                v_flex()
                    .gap_2()
                    .p_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().background)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(device.name.clone()),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(cx.theme().muted)
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(kind_label(device.kind)),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{} · {}", device.address, device.detail)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(button(
                                SharedString::from(format!("lan-open-device-{}", device.id)),
                                t!("lan.devices.open"),
                                LanCommand::OpenDevice {
                                    peer: peer.clone(),
                                    device: device.id.clone(),
                                },
                                !service.enabled() || service.busy,
                            ))
                            .when(device.kind == DeviceKind::Adb, |row| {
                                row.child(button(
                                    SharedString::from(format!("lan-adb-tools-{}", device.id)),
                                    t!("lan.devices.adb_tools"),
                                    LanCommand::ManageAdb {
                                        peer: peer.clone(),
                                        device: device.id.clone(),
                                    },
                                    !service.enabled() || service.busy,
                                ))
                                .child(button(
                                    SharedString::from(format!("lan-adb-files-{}", device.id)),
                                    t!("lan.devices.adb_files"),
                                    LanCommand::AdbFiles {
                                        peer: peer.clone(),
                                        device: device.id.clone(),
                                    },
                                    !service.enabled() || service.busy,
                                ))
                            }),
                    ),
            );
        }
    } else {
        section = section.child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(t!("lan.devices.select_peer")),
        );
    }
    section.into_any_element()
}

pub(super) fn activity(service: &LanService, cx: &App) -> AnyElement {
    let mut section = v_flex().gap_2().child(
        div()
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .child(t!("lan.devices.active")),
    );
    if let Some(core) = service.core() {
        let active_devices = core.active_devices();
        if active_devices.is_empty() {
            section = section.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("lan.empty.active")),
            );
        }
        for active in active_devices {
            section = section.child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .justify_between()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .px_2p5()
                    .py_1p5()
                    .child(div().text_xs().child(format!(
                        "{} · {} · {}",
                        active.peer, active.source, active.device
                    )))
                    .child(button(
                        SharedString::from(format!("lan-device-disconnect-{}", active.id)),
                        t!("lan.devices.disconnect"),
                        LanCommand::DisconnectDevice(active.id),
                        false,
                    )),
            );
        }
        section = section
            .child(
                div()
                    .pt_2()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(t!("lan.devices.audit")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("lan.devices.audit_help_short")),
            );
        let mut entries = v_flex().id("lan-device-audit").role(Role::List).gap_1p5();
        let grants = service.grants();
        let audit = core.audit();
        if audit.is_empty() {
            entries = entries.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("lan.empty.audit")),
            );
        }
        for entry in audit.into_iter().rev().take(50) {
            let action = match entry.action {
                AuditAction::SharingChanged => t!("lan.devices.audit_sharing"),
                AuditAction::PermissionChanged => t!("lan.devices.audit_permission"),
                AuditAction::Open => t!("lan.devices.audit_open"),
                AuditAction::Denied => t!("lan.devices.audit_denied"),
                AuditAction::Closed => t!("lan.devices.audit_closed"),
                AuditAction::Break => t!("lan.devices.audit_break"),
                AuditAction::Revoked => t!("lan.devices.audit_revoked"),
            };
            let time = chrono::DateTime::from_timestamp(entry.timestamp as i64, 0)
                .map(|time| {
                    time.with_timezone(&chrono::Local)
                        .format("%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_default();
            let peer = grants
                .iter()
                .find(|grant| grant.id == entry.peer)
                .map(|grant| grant.name.clone())
                .unwrap_or(entry.peer);
            let text = t!(
                "lan.devices.audit_line",
                time = time,
                action = action,
                peer = peer,
                device = if entry.device_name.is_empty() {
                    entry.device
                } else {
                    format!("{} ({})", entry.device_name, entry.device)
                },
                source = entry
                    .source
                    .map(|source| source.to_string())
                    .unwrap_or_default(),
                incoming = entry.bytes_in,
                outgoing = entry.bytes_out,
                outcome = entry.outcome
            );
            entries = entries.child(
                div()
                    .id(SharedString::from(format!(
                        "lan-device-audit-{}",
                        entry.sequence
                    )))
                    .role(Role::ListItem)
                    .aria_label(text.clone())
                    .text_xs()
                    .child(text),
            );
        }
        section = section.child(div().max_h_64().overflow_y_scrollbar().child(entries));
    }
    section.into_any_element()
}
