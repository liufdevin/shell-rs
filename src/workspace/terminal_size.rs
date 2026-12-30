//! Terminal zoom and keeping a terminal's layout while the host sidebar hides.
//!
//! Hiding the sidebar widens the center. A plain reflow would send a resize
//! to every running program and make vi, htop and similar screens redraw
//! just because the user wanted a quieter window. Previously measured terminals keep
//! the columns they had; the extra width is terminal background. A real
//! window resize clears the hold, so the terminal still adapts when the user
//! changes the window size.

use gpui_kit::*;

use super::Workspace;
use crate::app::ZoomTerminalAt;
use crate::terminal::TerminalView;

/// The wheel listener may still hold the view while dispatching. Keep the
/// original target even if the user changes focus before the update runs.
pub(super) fn on_zoom_terminal(action: &ZoomTerminalAt, window: &mut Window, cx: &mut App) {
    let ZoomTerminalAt { target, direction } = action.clone();
    window.defer(cx, move |window, cx| {
        let _ = target.update(cx, |view, cx| view.zoom(direction, window, cx));
    });
}

impl Workspace {
    fn terminal_views(&self, cx: &App) -> Vec<Entity<TerminalView>> {
        self.terminals
            .values()
            .map(|panel| panel.read(cx).terminal().clone())
            .chain(
                self.local_terminals
                    .values()
                    .map(|panel| panel.read(cx).terminal().clone()),
            )
            .collect()
    }

    pub(super) fn hold_terminal_columns(&self, window: &Window, cx: &mut Context<Self>) {
        // Background tabs keep a live PTY too. Their next paint must use
        // the grid they had before hiding this window's sidebar.
        for terminal in self.terminal_views(cx) {
            terminal.update(cx, |view, cx| view.hold_columns(window, cx));
        }
    }

    pub(super) fn release_terminal_columns(&self, cx: &mut Context<Self>) {
        for terminal in self.terminal_views(cx) {
            terminal.update(cx, |view, cx| view.release_columns(cx));
        }
    }
}
