use std::rc::Rc;

use gpui_kit::component::{
    WindowExt as _,
    dock::{DockPlacement, panel_handle},
};
use gpui_kit::*;

use super::{Workspace, front::follow_focus};
use crate::{
    app::{CenterTab, CloseRkFlashing, OpenRkFlashing, RkFlashingAction},
    i18n::t,
    rk_flashing::{RkFlashingCommand, RkFlashingPanel, RkFlashingPanelEvent},
    shared::confirm_danger,
};

impl Workspace {
    pub(super) fn on_open_rk_flashing(
        &mut self,
        _: &OpenRkFlashing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !cfg!(windows)
            || !self.settings().read(cx).settings().rk_flashing_enabled
            || window.has_active_dialog(cx)
        {
            return;
        }
        if let Some(panel) = self.rk_flashing_tab.clone() {
            self.activate_tab(panel.read(cx).tab_group(), panel.entity_id(), window, cx);
            panel.update(cx, |panel, cx| panel.show(window, cx));
            return;
        }
        let panel = cx
            .new(|cx| RkFlashingPanel::new(self.focus_handle.clone(), self.settings().clone(), cx));
        self._subscriptions.push(cx.subscribe_in(
            &panel,
            window,
            |workspace, _, event: &RkFlashingPanelEvent, window, cx| {
                match event {
                    RkFlashingPanelEvent::Activated => {
                        workspace.set_active_tab(Some(CenterTab::RkFlashing), window, cx);
                    }
                    RkFlashingPanelEvent::Closed => {
                        workspace.rk_flashing_tab = None;
                        if workspace.active_tab == Some(CenterTab::RkFlashing) {
                            workspace.set_active_tab(None, window, cx);
                        }
                    }
                }
                cx.notify();
            },
        ));
        self._subscriptions.push(follow_focus(
            CenterTab::RkFlashing,
            &panel.read(cx).focus_handle(cx),
            window,
            cx,
        ));
        self.rk_flashing_tab = Some(panel.clone());
        self.dock_area.update(cx, |area, cx| {
            area.add_panel_view(panel_handle(panel), DockPlacement::Center, None, window, cx);
        });
    }

    pub(super) fn rk_flashing_needs_confirmation(&self, cx: &mut App) -> bool {
        self.rk_flashing_tab
            .as_ref()
            .is_some_and(|panel| panel.update(cx, |panel, cx| panel.needs_confirmation(cx)))
    }

    pub(super) fn on_rk_flashing_action(
        &mut self,
        action: &RkFlashingAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.rk_flashing_tab.clone() else {
            return;
        };
        let command = action.0.clone();
        if command == RkFlashingCommand::Stop && self.rk_flashing_needs_confirmation(cx) {
            if !window.has_active_dialog(cx) {
                confirm_danger(
                    t!("rk_flashing.stop_title"),
                    Some(t!("rk_flashing.interruption")),
                    t!("rk_flashing.stop"),
                    Rc::new(move |_, cx| {
                        panel.update(cx, |panel, cx| panel.command(RkFlashingCommand::Stop, cx));
                    }),
                    window,
                    cx,
                );
            }
            return;
        }
        panel.update(cx, |panel, cx| panel.command(command, cx));
    }

    pub(super) fn on_close_rk_flashing(
        &mut self,
        _: &CloseRkFlashing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.rk_flashing_tab.clone() else {
            return;
        };
        if self.rk_flashing_needs_confirmation(cx) {
            if !window.has_active_dialog(cx) {
                let workspace = cx.weak_entity();
                confirm_danger(
                    t!("rk_flashing.stop_title"),
                    Some(t!("rk_flashing.interruption")),
                    t!("common.close"),
                    Rc::new(move |window, cx| {
                        let _ = workspace.update(cx, |workspace, cx| {
                            workspace.remove_tab_panel(panel.clone(), window, cx);
                        });
                    }),
                    window,
                    cx,
                );
            }
        } else {
            self.remove_tab_panel(panel, window, cx);
        }
    }
}
