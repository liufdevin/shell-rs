//! The quit guard: ⌘Q (and on Windows and Linux the window's close button)
//! asks first while any tab is open, the start page being all there is
//! otherwise (退出前确认, issue #152), and always when an editor has
//! changes not saved yet.

use std::rc::Rc;

use gpui_kit::component::{WindowExt as _, dock::DockPlacement};
use gpui_kit::*;

use crate::i18n::t;
use crate::shared::confirm_danger;

use super::editors::describe_files;
use super::workspace_view::Workspace;

impl Workspace {
    fn finish_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        crate::app::hide_before_quit(window, cx);
        self.after_window_hidden(cx)
    }

    fn finish_quit_from_dialog(&mut self, window: AnyWindowHandle, cx: &mut Context<Self>) -> bool {
        let _ = window.update(cx, |_, window, cx| {
            crate::app::hide_before_quit(window, cx);
        });
        self.after_window_hidden(cx)
    }

    fn after_window_hidden(&mut self, cx: &mut Context<Self>) -> bool {
        let held = self.sync_before_quit(cx);
        if !held {
            cx.quit();
        }
        held
    }

    /// Hold the quit back (true) and ask, while tabs are open or changes
    /// would be lost; then, with something not synced yet, hold it back
    /// for a last round.
    pub(super) fn ask_before_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let unsaved = self.all_unsaved_files(cx);
        if self.rk_flashing_needs_confirmation(cx) {
            crate::app::bring_forward(window, cx);
            if !window.has_active_dialog(cx) {
                let this = cx.weak_entity();
                let quit_window = window.window_handle();
                let description = if unsaved.is_empty() {
                    t!("rk_flashing.interruption")
                } else {
                    t!("rk_flashing.quit_unsaved", files = describe_files(&unsaved))
                };
                confirm_danger(
                    t!("rk_flashing.stop_title"),
                    Some(description),
                    t!("flashing.quit"),
                    Rc::new(move |_, cx| {
                        if this
                            .update(cx, |this, cx| this.finish_quit_from_dialog(quit_window, cx))
                            .is_err()
                        {
                            cx.quit();
                        }
                    }),
                    window,
                    cx,
                );
            }
            return true;
        }
        if self.flashing_needs_confirmation(cx) {
            crate::app::bring_forward(window, cx);
            let description = if unsaved.is_empty() {
                t!("flashing.interruption")
            } else {
                t!("flashing.quit_unsaved", files = describe_files(&unsaved))
            };
            if !window.has_active_dialog(cx) {
                let this = cx.weak_entity();
                let quit_window = window.window_handle();
                confirm_danger(
                    t!("flashing.stop_title"),
                    Some(description),
                    t!("flashing.quit"),
                    Rc::new(move |_, cx| {
                        if this
                            .update(cx, |this, cx| this.finish_quit_from_dialog(quit_window, cx))
                            .is_err()
                        {
                            cx.quit();
                        }
                    }),
                    window,
                    cx,
                );
            }
            return true;
        }
        let tabs_open = !self.dock_area.read(cx).is_empty(DockPlacement::Center, cx)
            || !self.detached_windows.is_empty();
        let confirm = self.settings().read(cx).settings().window.confirm_quit;
        if unsaved.is_empty() && !(confirm && tabs_open) {
            return self.finish_quit(window, cx);
        }
        // A hidden window (closed on macOS) would ask where nobody sees it.
        crate::app::bring_forward(window, cx);
        if window.has_active_dialog(cx) {
            return true;
        }
        let (note, verb) = if unsaved.is_empty() {
            (t!("workspace.quit_note"), t!("workspace.quit"))
        } else {
            (
                t!("workspace.unsaved.quit", files = describe_files(&unsaved)),
                t!("workspace.unsaved.discard_and_quit"),
            )
        };
        let this = cx.weak_entity();
        let quit_window = window.window_handle();
        confirm_danger(
            t!("workspace.unsaved.quit_title"),
            Some(note),
            verb,
            // As without asking: a last round of sync, then quit.
            Rc::new(move |_, cx| {
                if this
                    .update(cx, |this, cx| this.finish_quit_from_dialog(quit_window, cx))
                    .is_err()
                {
                    cx.quit();
                }
            }),
            window,
            cx,
        );
        true
    }
}
