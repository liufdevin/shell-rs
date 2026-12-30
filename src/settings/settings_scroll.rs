//! `Settings` owns a virtual list which only lives while its tab is visible.
//! Keep the top group and its offset on the panel, across list lifetimes.

use gpui_kit::component::ElementExt as _;
use gpui_kit::*;
use std::cell::Cell;
use std::rc::Rc;

#[derive(Clone, Copy)]
struct Anchor {
    page: usize,
    group: usize,
    offset: Pixels,
}

#[derive(Default)]
pub(super) struct SettingsScroll {
    saved: Cell<Option<Anchor>>,
    restoring: Cell<Option<Anchor>>,
    next_group: Cell<usize>,
    requested: Cell<bool>,
}

impl SettingsScroll {
    pub(super) fn begin_frame(&self, window: &mut Window, cx: &mut App) {
        // Stop if the last frame made no progress (for example, if a
        // settings search removed the target group during restoration).
        if !self.requested.replace(false) {
            self.restoring.set(None);
        }
        // This key expires with the component's own keyed list state. A dock
        // focus change alone (e.g. in split view) does not rebuild the list.
        window.use_keyed_state("settings-scroll", cx, |_, _| {
            self.restoring.set(self.saved.get());
            self.next_group.set(0);
        });
    }

    pub(super) fn marker(self: &Rc<Self>, page: usize, group: usize) -> impl IntoElement + use<> {
        let scroll = self.clone();
        div()
            .h_0()
            // Cancel the gap that GroupBox normally gives its footer.
            .mt(rems(-0.5))
            .on_prepaint(move |bounds, window, _| {
                scroll.observe(page, group, bounds, window);
            })
    }

    fn observe(&self, page: usize, group: usize, bounds: Bounds<Pixels>, window: &mut Window) {
        let viewport = window.content_mask().bounds;
        // List lays out each group as a root at its own element offset.
        let offset = viewport.top() - window.element_offset().y;
        let Some(target) = self.restoring.get() else {
            if offset >= Pixels::ZERO {
                self.saved.set(Some(Anchor {
                    page,
                    group,
                    offset,
                }));
            }
            return;
        };
        if self.requested.get() {
            return;
        }
        if page != target.page || group > target.group {
            self.restoring.set(None);
            return;
        }
        let delta = if group == target.group {
            self.restoring.set(None);
            target.offset - offset
        } else {
            // A group far down the page may not have been laid out yet.
            // Reveal each preceding group's footer at most once. List can
            // honor one autoscroll request per frame and clamps at the end.
            if group < self.next_group.get() {
                return;
            }
            self.next_group.set(group + 1);
            bounds.top() - viewport.top()
        };
        if !delta.is_zero() {
            self.requested.set(true);
            let mut destination = viewport;
            destination.origin.y += delta;
            window.request_autoscroll(destination);
            // Let the settings sidebar catch up with the new scroll position.
            window.request_animation_frame();
        }
    }
}
