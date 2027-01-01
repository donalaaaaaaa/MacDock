//! Zero-allocation virtualized list / table viewport math for 100k–1M+ rows
//! (used by MacTaskMgr process tables and MacExplorer directory views).

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VirtualViewport {
    pub total_rows: usize,
    pub row_height: f32,
    pub viewport_height: f32,
    pub scroll_y: f32,
    pub overscan_rows: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisibleRows {
    pub first: usize,
    pub end: usize,
}

impl VisibleRows {
    pub fn len(self) -> usize {
        self.end.saturating_sub(self.first)
    }

    pub fn is_empty(self) -> bool {
        self.first >= self.end
    }
}

impl VirtualViewport {
    pub fn new(total_rows: usize, row_height: f32, viewport_height: f32) -> Self {
        let safe_row_h = if row_height.is_finite() { row_height.max(1.0) } else { 1.0 };
        let safe_vp_h = if viewport_height.is_finite() {
            viewport_height.max(0.0)
        } else {
            0.0
        };
        Self {
            total_rows,
            row_height: safe_row_h,
            viewport_height: safe_vp_h,
            scroll_y: 0.0,
            overscan_rows: 2,
        }
    }

    #[inline]
    fn safe_row_height(&self) -> f32 {
        if self.row_height.is_finite() && self.row_height >= 1.0 {
            self.row_height
        } else {
            1.0
        }
    }

    #[inline]
    fn safe_viewport_height(&self) -> f32 {
        if self.viewport_height.is_finite() && self.viewport_height > 0.0 {
            self.viewport_height
        } else {
            0.0
        }
    }

    pub fn content_height(&self) -> f32 {
        self.total_rows as f32 * self.safe_row_height()
    }

    pub fn max_scroll(&self) -> f32 {
        (self.content_height() - self.safe_viewport_height()).max(0.0)
    }

    pub fn set_scroll(&mut self, y: f32) {
        let max_s = self.max_scroll();
        self.scroll_y = if y.is_finite() { y.clamp(0.0, max_s) } else { 0.0 };
    }

    pub fn scroll_by(&mut self, delta_y: f32) {
        if !delta_y.is_finite() {
            return;
        }
        let cur = if self.scroll_y.is_finite() { self.scroll_y } else { 0.0 };
        self.set_scroll(cur + delta_y);
    }

    pub fn ensure_row_visible(&mut self, row: usize) {
        if row >= self.total_rows {
            return;
        }
        let rh = self.safe_row_height();
        let vh = self.safe_viewport_height();
        let top = row as f32 * rh;
        let bottom = top + rh;
        let cur = if self.scroll_y.is_finite() { self.scroll_y } else { 0.0 };
        if top < cur {
            self.set_scroll(top);
        } else if bottom > cur + vh {
            self.set_scroll(bottom - vh);
        }
    }

    /// Compute the half-open `[first, end)` slice of rows that intersect the viewport (+ overscan).
    pub fn visible_rows(&self) -> VisibleRows {
        let vh = self.safe_viewport_height();
        if self.total_rows == 0 || vh <= 0.0 {
            return VisibleRows { first: 0, end: 0 };
        }
        let rh = self.safe_row_height();
        let raw_scroll = if self.scroll_y.is_finite() { self.scroll_y } else { 0.0 };
        let clamped_scroll = raw_scroll.clamp(0.0, self.max_scroll());
        let first_raw = (clamped_scroll / rh).floor().max(0.0) as usize;
        let last_raw = ((clamped_scroll + vh) / rh).ceil().max(0.0) as usize;
        let first = first_raw.saturating_sub(self.overscan_rows).min(self.total_rows);
        let end = last_raw.saturating_add(self.overscan_rows).min(self.total_rows);
        VisibleRows { first, end }
    }

    /// Local Y pixel coordinate (relative to viewport top) of `row`.
    pub fn row_y(&self, row: usize) -> f32 {
        let cur = if self.scroll_y.is_finite() { self.scroll_y } else { 0.0 };
        row as f32 * self.safe_row_height() - cur
    }

    /// Map a viewport-local Y coordinate in `[0, viewport_height)` to a row index.
    pub fn hit_test(&self, local_y: f32) -> Option<usize> {
        let vh = self.safe_viewport_height();
        if !local_y.is_finite() || local_y < 0.0 || local_y >= vh || self.total_rows == 0 {
            return None;
        }
        let raw_scroll = if self.scroll_y.is_finite() { self.scroll_y } else { 0.0 };
        let abs_y = local_y + raw_scroll.clamp(0.0, self.max_scroll());
        if !abs_y.is_finite() || abs_y < 0.0 {
            return None;
        }
        let idx = (abs_y / self.safe_row_height()).floor() as usize;
        (idx < self.total_rows).then_some(idx)
    }

    /// Compute scrollbar thumb `(thumb_y, thumb_h)` in viewport-local pixels, or `None` if all rows fit.
    pub fn scrollbar_thumb(&self, track_height: f32, min_thumb_h: f32) -> Option<(f32, f32)> {
        let vh = self.safe_viewport_height();
        let content = self.content_height();
        if !track_height.is_finite() || !min_thumb_h.is_finite() || content <= vh || track_height <= 0.0 {
            return None;
        }
        let ratio = (vh / content).clamp(0.0, 1.0);
        let thumb_h = (track_height * ratio).max(min_thumb_h.max(0.0).min(track_height));
        let max_s = self.max_scroll();
        let raw_scroll = if self.scroll_y.is_finite() { self.scroll_y } else { 0.0 };
        let frac = if max_s > 0.0 {
            (raw_scroll / max_s).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let thumb_y = frac * (track_height - thumb_h);
        Some((thumb_y, thumb_h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn million_row_viewport_stays_o1_and_exact() {
        let mut vp = VirtualViewport::new(1_000_000, 28.0, 560.0);
        let vis = vp.visible_rows();
        assert_eq!(vis.first, 0);
        assert_eq!(vis.end, 22); // 20 visible + 2 overscan

        vp.set_scroll(14_000_000.0); // row 500,000
        let vis2 = vp.visible_rows();
        assert_eq!(vis2.first, 499_998);
        assert_eq!(vis2.end, 500_022);
        assert_eq!(vp.hit_test(14.0), Some(500_000));
        assert_eq!(vp.hit_test(559.0), Some(500_019));

        vp.ensure_row_visible(500_050);
        assert!(vp.row_y(500_050) + vp.row_height <= vp.viewport_height + 0.01);
        assert!(vp.scrollbar_thumb(560.0, 24.0).is_some());
    }

    #[test]
    fn hit_test_excludes_the_bottom_edge_and_overscan_after_scrolling() {
        let mut vp = VirtualViewport::new(40, 28.0, 476.0);
        for first in [0, 3, 23] {
            vp.set_scroll(first as f32 * vp.row_height);
            assert_eq!(vp.hit_test(-1.0), None);
            assert_eq!(vp.hit_test(0.0), Some(first));
            assert_eq!(vp.hit_test(475.0), Some(first + 16));
            assert_eq!(vp.hit_test(476.0), None);
        }
        vp.set_scroll(14.0);
        assert_eq!(vp.hit_test(475.0), Some(17));
        assert_eq!(vp.hit_test(476.0), None);
    }

    #[test]
    fn viewport_handles_nan_zero_row_height_and_shrinking_rows() {
        let mut vp = VirtualViewport::new(100, f32::NAN, 200.0);
        vp.row_height = 0.0;
        vp.set_scroll(f32::NAN);
        assert_eq!(vp.scroll_y, 0.0);
        assert!(vp.hit_test(f32::NAN).is_none());
        assert!(vp.scrollbar_thumb(f32::NAN, 20.0).is_none());
        let vis = vp.visible_rows();
        assert!(vis.end <= 100);

        // Processes exit mid-frame -> total_rows shrinks to 0
        vp.total_rows = 0;
        vp.set_scroll(500.0);
        assert_eq!(vp.scroll_y, 0.0);
        assert!(vp.visible_rows().is_empty());
        assert!(vp.hit_test(10.0).is_none());
    }
}
