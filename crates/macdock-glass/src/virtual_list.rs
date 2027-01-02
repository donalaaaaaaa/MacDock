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

    fn content_height(&self) -> f32 {
        let h = (self.total_rows as f64) * (self.safe_row_height() as f64);
        if h.is_finite() {
            h.clamp(0.0, f32::MAX as f64) as f32
        } else {
            f32::MAX
        }
    }

    pub fn max_scroll(&self) -> f32 {
        ((self.content_height() as f64) - (self.safe_viewport_height() as f64))
            .clamp(0.0, f32::MAX as f64) as f32
    }

    #[inline]
    fn clamped_scroll(&self) -> f32 {
        if self.scroll_y.is_finite() {
            self.scroll_y.clamp(0.0, self.max_scroll())
        } else {
            0.0
        }
    }

    pub fn set_scroll(&mut self, y: f32) {
        let max_s = self.max_scroll();
        self.scroll_y = if y.is_finite() { y.clamp(0.0, max_s) } else { 0.0 };
    }

    pub fn scroll_by(&mut self, delta_y: f32) {
        if !delta_y.is_finite() {
            return;
        }
        let next = (self.clamped_scroll() as f64) + (delta_y as f64);
        self.set_scroll(next.clamp(0.0, f32::MAX as f64) as f32);
    }

    pub fn ensure_row_visible(&mut self, row: usize) {
        if row >= self.total_rows {
            return;
        }
        let rh = self.safe_row_height() as f64;
        let vh = self.safe_viewport_height() as f64;
        let top = (row as f64) * rh;
        let bottom = top + rh;
        let cur = self.clamped_scroll() as f64;
        if top < cur {
            self.set_scroll(top.clamp(0.0, f32::MAX as f64) as f32);
        } else if bottom > cur + vh {
            self.set_scroll((bottom - vh).clamp(0.0, f32::MAX as f64) as f32);
        }
    }

    /// Compute the half-open `[first, end)` slice of rows that intersect the viewport (+ overscan).
    pub fn visible_rows(&self) -> VisibleRows {
        let vh = self.safe_viewport_height() as f64;
        if self.total_rows == 0 || vh <= 0.0 {
            return VisibleRows { first: 0, end: 0 };
        }
        let rh = self.safe_row_height() as f64;
        let clamped_scroll = self.clamped_scroll() as f64;
        let first_raw = (clamped_scroll / rh).floor().clamp(0.0, self.total_rows as f64) as usize;
        let last_raw = ((clamped_scroll + vh) / rh).ceil().clamp(0.0, self.total_rows as f64) as usize;
        let end = last_raw.saturating_add(self.overscan_rows).min(self.total_rows);
        let first = first_raw.saturating_sub(self.overscan_rows).min(end);
        VisibleRows { first, end }
    }

    /// Local Y pixel coordinate (relative to viewport top) of `row`.
    pub fn row_y(&self, row: usize) -> f32 {
        let cur = self.clamped_scroll() as f64;
        ((row as f64) * (self.safe_row_height() as f64) - cur).clamp(-(f32::MAX as f64), f32::MAX as f64) as f32
    }

    /// Map a viewport-local Y coordinate in `[0, viewport_height)` to a row index.
    pub fn hit_test(&self, local_y: f32) -> Option<usize> {
        let vh = self.safe_viewport_height();
        if !local_y.is_finite() || local_y < 0.0 || local_y >= vh || self.total_rows == 0 {
            return None;
        }
        let abs_y = (local_y as f64) + (self.clamped_scroll() as f64);
        if !abs_y.is_finite() || abs_y < 0.0 {
            return None;
        }
        let idx = (abs_y / (self.safe_row_height() as f64)).floor();
        if !idx.is_finite() || idx < 0.0 || idx >= self.total_rows as f64 {
            return None;
        }
        let idx = idx as usize;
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
        let thumb_h = (track_height * ratio).max(min_thumb_h.clamp(0.0, track_height));
        let max_s = self.max_scroll();
        let cur = self.clamped_scroll();
        let frac = if max_s > 0.0 {
            (cur / max_s).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let thumb_y = (frac * (track_height - thumb_h).max(0.0)).max(0.0);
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

    #[test]
    fn viewport_handles_negative_scroll_infinity_and_usize_overflow_bounds() {
        let mut vp = VirtualViewport::new(usize::MAX, 1e30, 500.0);
        vp.overscan_rows = usize::MAX;
        assert!(vp.max_scroll().is_finite());
        let vis = vp.visible_rows();
        assert!(vis.first <= vis.end && vis.end <= vp.total_rows);

        // Negative and non-finite direct scroll_y mutations are clamped cleanly
        let mut vp2 = VirtualViewport::new(50, -10.0, 100.0);
        vp2.scroll_y = -250.0;
        assert_eq!(vp2.row_y(0), 0.0);
        assert_eq!(vp2.hit_test(0.0), Some(0));
        vp2.scroll_by(f32::INFINITY);
        assert_eq!(vp2.scroll_y, -250.0); // non-finite delta is ignored
        vp2.scroll_by(10.0);
        assert!(vp2.scroll_y.is_finite() && vp2.scroll_y >= 0.0);

        vp2.scroll_y = f32::NEG_INFINITY;
        vp2.ensure_row_visible(0);
        assert_eq!(vp2.visible_rows().first, 0);
        let thumb = vp2.scrollbar_thumb(100.0, 200.0);
        assert!(thumb.is_none() || thumb.is_some_and(|(y, h)| y.is_finite() && y >= 0.0 && h <= 100.0));

        // Zero / negative / infinite viewport_height
        let vp3 = VirtualViewport::new(100, 24.0, f32::INFINITY);
        assert!(vp3.visible_rows().is_empty());
        assert_eq!(vp3.hit_test(10.0), None);
    }
}
