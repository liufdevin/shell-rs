//! The terminal's scrollbar: gpui-kit's, over the scrollback.
//!
//! The grid is drawn afresh each frame and scrolls by whole lines, so there
//! is no scroll handle for gpui-kit's `Scrollbar` to follow. This one gives
//! it the history in pixels: a line is a row's height, the content is the
//! scrollbar's own height plus the history, and the offset is how far the
//! view is from the oldest line.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::scroll::ScrollbarHandle;
use gpui_kit::{Bounds, Pixels, Point, Size, point, px, size};

use super::TerminalSnapshot;
use super::engine::Scrollback;

#[derive(Clone, Default)]
pub(super) struct WideScrollHandle {
    state: Rc<WideScrollState>,
}

#[derive(Default)]
struct WideScrollState {
    viewport: Cell<Bounds<Pixels>>,
    width: Cell<Pixels>,
    cell_width: Cell<Pixels>,
    left: Cell<Pixels>,
}

impl WideScrollHandle {
    pub(super) fn layout(
        &self,
        viewport: Bounds<Pixels>,
        width: Pixels,
        cell_width: Pixels,
    ) -> Pixels {
        let previous = self.state.left.get();
        let at_end = previous > Pixels::ZERO && previous == self.overflow();
        let old_cell = self.state.cell_width.replace(cell_width);
        self.state.viewport.set(viewport);
        self.state.width.set(width);
        // Keep the last column visible at the right edge. Elsewhere anchor
        // the leftmost visible column, including any fractional offset.
        let left = if at_end {
            self.overflow()
        } else if old_cell > Pixels::ZERO && old_cell != cell_width {
            (cell_width * (previous / old_cell)).min(self.overflow())
        } else {
            previous.min(self.overflow())
        };
        self.state.left.set(left);
        left
    }

    pub(super) fn set_track_bottom(&self, bottom: Pixels) {
        let mut bounds = self.state.viewport.get();
        bounds.size.height = (bottom - bounds.top()).max(Pixels::ZERO);
        self.state.viewport.set(bounds);
    }

    pub(super) fn overflow(&self) -> Pixels {
        (self.state.width.get() - self.state.viewport.get().size.width).max(Pixels::ZERO)
    }

    pub(super) fn scroll_by(&self, delta: Pixels) {
        self.set_offset(point(delta - self.state.left.get(), Pixels::ZERO));
    }

    pub(super) fn reveal(&self, cell: Bounds<Pixels>) {
        let viewport = self.state.viewport.get();
        if cell.left() < viewport.left() {
            self.scroll_by(viewport.left() - cell.left());
        } else if cell.right() > viewport.right() {
            self.scroll_by(viewport.right() - cell.right());
        }
    }
}

impl ScrollbarHandle for WideScrollHandle {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        self.state.viewport.get()
    }

    fn offset(&self) -> Point<Pixels> {
        point(-self.state.left.get(), Pixels::ZERO)
    }

    fn set_offset(&self, offset: Point<Pixels>) {
        self.state
            .left
            .set((-offset.x).clamp(Pixels::ZERO, self.overflow()));
    }

    fn content_size(&self) -> Size<Pixels> {
        let viewport = self.state.viewport.get().size;
        size(self.state.width.get().max(viewport.width), viewport.height)
    }
}

#[derive(Clone)]
pub(super) struct ScrollbackHandle {
    scrollback: Scrollback,
    history_size: usize,
    display_offset: usize,
    line_height: Pixels,
    /// Where the scrollbar lies, which the canvas under it notes before the
    /// scrollbar is laid out in the same frame.
    viewport: Rc<Cell<Bounds<Pixels>>>,
}

impl ScrollbackHandle {
    pub(super) fn new(
        scrollback: Scrollback,
        snapshot: &TerminalSnapshot,
        line_height: Pixels,
    ) -> Self {
        Self {
            scrollback,
            history_size: snapshot.history_size,
            display_offset: snapshot.display_offset,
            line_height,
            viewport: Rc::default(),
        }
    }

    pub(super) fn set_viewport(&self, bounds: Bounds<Pixels>) {
        self.viewport.set(bounds);
    }
}

impl ScrollbarHandle for ScrollbackHandle {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        self.viewport.get()
    }

    fn offset(&self) -> Point<Pixels> {
        point(
            px(0.),
            offset(self.history_size, self.display_offset, self.line_height),
        )
    }

    fn set_offset(&self, offset: Point<Pixels>) {
        self.scrollback
            .scroll_to(lines_from_top(offset.y, self.line_height));
    }

    fn content_size(&self) -> Size<Pixels> {
        let viewport = self.viewport.get().size;
        size(
            viewport.width,
            viewport.height + self.line_height * self.history_size as f32,
        )
    }
}

/// How far the view is scrolled down from the oldest line, as gpui-kit
/// counts it: zero at the top, negative below.
fn offset(history_size: usize, display_offset: usize, line_height: Pixels) -> Pixels {
    -(line_height * history_size.saturating_sub(display_offset) as f32)
}

/// The line at the top of the view for a scroll `offset`.
fn lines_from_top(offset: Pixels, line_height: Pixels) -> usize {
    (-offset / line_height).round().max(0.) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_zoom_preserves_the_left_column_or_the_right_edge() {
        let scroll = WideScrollHandle::default();
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(800.), px(400.)));
        let layout = |cell| scroll.layout(bounds, px(cell * 200.), px(cell));
        assert_eq!(layout(8.), px(0.));
        scroll.scroll_by(px(-84.));
        assert_eq!(layout(10.), px(105.));
        scroll.scroll_by(px(-2000.));
        assert_eq!(layout(12.), px(1600.));
        assert_eq!(layout(4.), px(0.));
        assert_eq!(layout(8.), px(0.));
    }

    #[test]
    fn the_offset_counts_whole_lines_from_the_oldest() {
        let line = px(17.);
        // At the bottom of 100 lines of history, 100 lines down.
        assert_eq!(offset(100, 0, line), px(-1700.));
        // At the top.
        assert_eq!(offset(100, 100, line), px(0.));
        assert_eq!(lines_from_top(offset(100, 40, line), line), 60);
        // A drag lands between lines; past the top is the top.
        assert_eq!(lines_from_top(px(-25.), line), 1);
        assert_eq!(lines_from_top(px(-26.), line), 2);
        assert_eq!(lines_from_top(px(5.), line), 0);
    }
}
