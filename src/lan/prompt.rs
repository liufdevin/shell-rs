use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::{
    WindowExt as _,
    button::Button,
    checkbox::Checkbox,
    dialog::{DialogClose, DialogFooter},
    notification::Notification,
    scroll::ScrollableElement as _,
    v_flex,
};
use gpui_kit::*;

use super::{LanCommand, LanService};
use crate::app::LanAction;
use crate::i18n::t;

pub(crate) fn show_power_help(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, |dialog, _, _| {
        let power = t!(if cfg!(windows) {
            "lan.power.help"
        } else {
            "lan.power.unsupported"
        });
        let wake = t!("lan.wake.help");
        dialog
            .title(t!("lan.power.title"))
            .w(px(620.))
            .child(
                v_flex()
                    .max_h_96()
                    .overflow_y_scrollbar()
                    .gap_3()
                    .text_sm()
                    .child(
                        div()
                            .id("lan-power-help")
                            .test_support()
                            .aria_label(power.clone())
                            .child(power),
                    )
                    .child(
                        div()
                            .id("lan-wake-help")
                            .test_support()
                            .aria_label(wake.clone())
                            .child(wake),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|button| button.label(t!("common.close")))),
            )
    });
}

pub(crate) fn show_pair_request(
    service: &Entity<LanService>,
    dispatch: &FocusHandle,
    window: &mut Window,
    cx: &mut App,
) {
    if !crate::app_lock::is_locked(cx)
        && let Some(result) = service
            .read(cx)
            .core()
            .and_then(|core| core.take_file_result())
    {
        let message = match result {
            Ok(name) => Notification::success(t!("lan.files.received", name = name)),
            Err(error) => Notification::error(super::error_text(&error)),
        };
        window.push_notification(message, cx);
    }
    if let Some(token) = service.read(cx).file_prompt {
        if !service
            .read(cx)
            .core()
            .is_some_and(|core| core.file_offers().iter().any(|offer| offer.token == token))
        {
            service.update(cx, |service, _| service.file_prompt = None);
            if window.has_active_dialog(cx) {
                window.close_dialog(cx);
            }
        }
        return;
    }
    let active = service.read(cx).prompt_active.clone();
    if let Some(active) = active
        && !service
            .read(cx)
            .pending()
            .iter()
            .any(|pending| (pending.id.clone(), pending.token) == active)
    {
        service.update(cx, |service, _| service.prompt_active = None);
        if window.has_active_dialog(cx) {
            window.close_dialog(cx);
        }
        return;
    }
    if window.has_active_dialog(cx) || crate::app_lock::is_locked(cx) {
        return;
    }
    let pending = service.read(cx).pending().into_iter().find(|pending| {
        !service
            .read(cx)
            .prompt_seen
            .contains(&(pending.id.clone(), pending.token))
    });
    let Some(pending) = pending else {
        if !service.read(cx).choosing_folder
            && let Some(offer) = service
                .read(cx)
                .core()
                .and_then(|core| core.file_offers().into_iter().next())
        {
            show_file_request(service, dispatch, offer, window, cx);
        }
        return;
    };
    crate::app::bring_forward(window, cx);
    service.update(cx, |service, _| {
        service
            .prompt_seen
            .insert((pending.id.clone(), pending.token));
        service.prompt_active = Some((pending.id.clone(), pending.token));
    });
    let block = Rc::new(Cell::new(false));
    let chosen = Rc::new(Cell::new(false));
    let form = cx.new(|_| PairChoice {
        block: block.clone(),
    });
    let target = dispatch.clone();
    let owner = service.downgrade();
    let can_execute = service.read(cx).permits_execution();
    let allows_devices = service
        .read(cx)
        .core()
        .is_some_and(|core| core.device_access_enabled());
    window.open_dialog(cx, move |dialog, _, _| {
        let id = pending.id.clone();
        let token = pending.token;
        let approve = target.clone();
        let answered = chosen.clone();
        let reject = target.clone();
        let rejected = chosen.clone();
        let blacklist = block.clone();
        let close_id = id.clone();
        let closing_owner = owner.clone();
        let accept_id = id.clone();
        let detail = t!(
            "lan.pair_request_detail",
            name = pending.name,
            ip = pending.address.ip().to_string()
        );
        let code = t!("lan.pair_code", code = pending.code);
        dialog
            .title(t!("lan.pair_request_title"))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .id("lan-pair-request-detail")
                            .role(Role::Label)
                            .aria_label(detail.clone())
                            .child(detail),
                    )
                    .child(
                        div()
                            .id("lan-pair-request-code")
                            .role(Role::Label)
                            .aria_label(code.clone())
                            .child(code),
                    )
                    .child(t!("lan.pair_permission"))
                    .child(form.clone()),
            )
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|button| button.label(t!("lan.reject"))))
                    .child(
                        Button::new("lan-accept-read")
                            .label(t!("lan.accept_read"))
                            .on_click(move |_, window, cx| {
                                answered.set(true);
                                approve.dispatch_action(
                                    &LanAction(LanCommand::Approve(
                                        accept_id.clone(),
                                        token,
                                        false,
                                    )),
                                    window,
                                    cx,
                                );
                                window.close_dialog(cx);
                            }),
                    )
                    .children(allows_devices.then(|| {
                        let approve = target.clone();
                        let id = id.clone();
                        let answered = chosen.clone();
                        Button::new("lan-accept-devices")
                            .label(t!("lan.devices.accept_control"))
                            .on_click(move |_, window, cx| {
                                answered.set(true);
                                approve.dispatch_action(
                                    &LanAction(LanCommand::ApproveDevices(id.clone(), token)),
                                    window,
                                    cx,
                                );
                                window.close_dialog(cx);
                            })
                    }))
                    .children(can_execute.then(|| {
                        let approve = target.clone();
                        let id = id.clone();
                        let answered = chosen.clone();
                        Button::new("lan-accept-exec")
                            .label(t!("lan.accept_exec"))
                            .on_click(move |_, window, cx| {
                                answered.set(true);
                                approve.dispatch_action(
                                    &LanAction(LanCommand::Approve(id.clone(), token, true)),
                                    window,
                                    cx,
                                );
                                window.close_dialog(cx);
                            })
                    })),
            )
            .on_close(move |_, window, cx| {
                let pending_exists = closing_owner.upgrade().is_some_and(|owner| {
                    let exists = owner
                        .read(cx)
                        .pending()
                        .iter()
                        .any(|pending| pending.id == close_id && pending.token == token);
                    owner.update(cx, |owner, _| owner.prompt_active = None);
                    exists
                });
                if !rejected.get() && pending_exists {
                    reject.dispatch_action(
                        &LanAction(LanCommand::Reject(close_id.clone(), token, blacklist.get())),
                        window,
                        cx,
                    );
                }
            })
    });
}

struct PairChoice {
    block: Rc<Cell<bool>>,
}
impl Render for PairChoice {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        Checkbox::new("lan-block-on-reject")
            .label(t!("lan.block_on_reject"))
            .checked(self.block.get())
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.block.set(*checked);
                cx.notify();
            }))
    }
}

fn show_file_request(
    service: &Entity<LanService>,
    dispatch: &FocusHandle,
    offer: shellrs_lan::FileOffer,
    window: &mut Window,
    cx: &mut App,
) {
    let token = offer.token;
    service.update(cx, |service, _| service.file_prompt = Some(token));
    let target = dispatch.clone();
    let owner = service.downgrade();
    let accepted = Rc::new(Cell::new(false));
    let detail = t!(
        "lan.files.detail",
        sender = offer.sender,
        ip = offer.source.to_string(),
        name = offer.name,
        size = offer.size
    );
    window.open_dialog(cx, move |dialog, _, _| {
        let approve = target.clone();
        let selected = owner.clone();
        let chosen = accepted.clone();
        let closing = accepted.clone();
        let owner = owner.clone();
        let target = target.clone();
        dialog
            .title(t!("lan.files.title"))
            .child(
                div()
                    .id("lan-file-detail")
                    .test_support()
                    .role(Role::Label)
                    .aria_label(detail.clone())
                    .child(detail.clone()),
            )
            .child(t!("lan.files.consent"))
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|button| button.label(t!("lan.reject"))))
                    .child(
                        Button::new("lan-file-accept")
                            .label(t!("lan.files.accept"))
                            .on_click(move |_, window, cx| {
                                chosen.set(true);
                                if let Some(service) = selected.upgrade() {
                                    service.update(cx, |service, _| service.file_prompt = None);
                                    approve.dispatch_action(
                                        &LanAction(LanCommand::AnswerFile(token, true)),
                                        window,
                                        cx,
                                    );
                                }
                                window.close_dialog(cx);
                            }),
                    ),
            )
            .on_close(move |_, window, cx| {
                if let Some(service) = owner.upgrade() {
                    let current = service.update(cx, |service, _| service.file_prompt.take());
                    if current == Some(token) && !closing.get() {
                        target.dispatch_action(
                            &LanAction(LanCommand::AnswerFile(token, false)),
                            window,
                            cx,
                        );
                    }
                }
            })
    });
}
