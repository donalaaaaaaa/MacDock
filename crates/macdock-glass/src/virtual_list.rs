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
        Self {
            total_rows,
            row_height: row_height.max(1.0),
            viewport_height: viewport_height.max(0.0),
            scroll_y: 0.0,
            overscan_rows: 2,
        }
    }

    pub fn content_height(&self) -> f32 {
        self.total_rows as f32 * self.row_height
    }

    pub fn max_scroll(&self) -> f32 {
        (self.content_height() - self.viewport_height).max(0.0)
    }

    pub fn set_scroll(&mut self, y: f32) {
        self.scroll_y = y.clamp(0.0, self.max_scroll());
    }

    pub fn scroll_by(&mut self, delta_y: f32) {
        self.set_scroll(self.scroll_y + delta_y);
    }

    pub fn ensure_row_visible(&mut self, row: usize) {
        if row >= self.total_rows {
            return;
        }
        let top = row as f32 * self.row_height;
        let bottom = top + self.row_height;
        if top < self.scroll_y {
            self.set_scroll(top);
        } else if bottom > self.scroll_y + self.viewport_height {
            self.set_scroll(bottom - self.viewport_height);
        }
    }

    /// Compute the half-open `[first, end)` slice of rows that intersect the viewport (+ overscan).
    pub fn visible_rows(&self) -> VisibleRows {
        if self.total_rows == 0 || self.viewport_height <= 0.0 {
            return VisibleRows { first: 0, end: 0 };
        }
        let clamped_scroll = self.scroll_y.clamp(0.0, self.max_scroll());
        let first_raw = (clamped_scroll / self.row_height).floor().max(0.0) as usize;
        let last_raw = ((clamped_scroll + self.viewport_height) / self.row_height)
            .ceil()
            .max(0.0) as usize;
        let first = first_raw.saturating_sub(self.overscan_rows).min(self.total_rows);
        let end = last_raw.saturating_add(self.overscan_rows).min(self.total_rows);
        VisibleRows { first, end }
    }

    /// Local Y pixel coordinate (relative to viewport top) of `row`.
    pub fn row_y(&self, row: usize) -> f32 {
        row as f32 * self.row_height - self.scroll_y
    }

    /// Map a viewport-local Y coordinate to a row index, if within bounds.
    pub fn hit_test(&self, local_y: f32) -> Option<usize> {
        if local_y < 0.0 || local_y > self.viewport_height || self.total_rows == 0 {
            return None;
        }
        let abs_y = local_y + self.scroll_y.clamp(0.0, self.max_scroll());
        if abs_y < 0.0 {
            return None;
        }
        let idx = (abs_y / self.row_height).floor() as usize;
        (idx < self.total_rows).then_some(idx)
    }

    /// Compute scrollbar thumb `(thumb_y, thumb_h)` in viewport-local pixels, or `None` if all rows fit.
    pub fn scrollbar_thumb(&self, track_height: f32, min_thumb_h: f32) -> Option<(f32, f32)> {
        let content = self.content_height();
        if content <= self.viewport_height || track_height <= 0.0 {
            return None;
        }
        let ratio = (self.viewport_height / content).clamp(0.0, 1.0);
        let thumb_h = (track_height * ratio).max(min_thumb_h.min(track_height));
        let max_s = self.max_scroll();
        let frac = if max_s > 0.0 {
            (self.scroll_y / max_s).clamp(0.0, 1.0)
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
}
