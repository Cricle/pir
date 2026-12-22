use super::*;

impl MouseRegion {
    /// Whether `(row, col)` falls inside this region. `Selector` /
    /// `Autocomplete` regions span the full width (their rows are what the
    /// click targets); the editor region is column-bounded.
    pub fn contains(&self, row: usize, col: usize) -> bool {
        match self {
            MouseRegion::Editor {
                row: top,
                height,
                col: left,
                width,
            } => row >= *top && row < top + height && col >= *left && col < left + width,
            MouseRegion::Selector { row: top, height }
            | MouseRegion::Autocomplete { row: top, height } => row >= *top && row < top + height,
        }
    }
}

impl DockMouseLayout {
    /// The regions of the last frame, in hit-test priority order (an open
    /// overlay replaces the editor block entirely; the autocomplete popup
    /// paints below the editor).
    pub fn regions(&self) -> Vec<MouseRegion> {
        let mut regions = Vec::new();
        if let Some(row) = self.overlay_row {
            if self.overlay_height > 0 {
                regions.push(MouseRegion::Selector {
                    row,
                    height: self.overlay_height,
                });
            }
            return regions;
        }
        if self.editor_height > 0 {
            regions.push(MouseRegion::Editor {
                row: self.editor_row,
                height: self.editor_height,
                col: 0,
                width: usize::MAX,
            });
        }
        if let Some(row) = self.autocomplete_row {
            if self.autocomplete_height > 0 {
                regions.push(MouseRegion::Autocomplete {
                    row,
                    height: self.autocomplete_height,
                });
            }
        }
        regions
    }

    /// Resolve a click at absolute screen `(row, col)` to the region it lands
    /// in (first match wins, matching [`DockMouseLayout::regions`] order).
    pub fn region_at(&self, row: usize, col: usize) -> Option<MouseRegion> {
        self.regions()
            .into_iter()
            .find(|region| region.contains(row, col))
    }

    /// The editor CONTENT row (0-based, the top border excluded) `row` maps
    /// to, or `None` when the click is on a border row / outside.
    pub fn editor_content_row(&self, row: usize) -> Option<usize> {
        if self.overlay_row.is_some() || self.editor_height < 3 {
            return None;
        }
        // Rows: top border at `editor_row`, content in between, bottom border
        // last.
        if row <= self.editor_row || row + 1 >= self.editor_row + self.editor_height {
            return None;
        }
        Some(row - self.editor_row - 1)
    }

    /// The overlay list row (0-based from the overlay's first painted row)
    /// `row` maps to; `None` when no overlay is painted or the click is
    /// outside it.
    pub fn overlay_row_at(&self, row: usize) -> Option<usize> {
        let overlay_row = self.overlay_row?;
        (row >= overlay_row && row < overlay_row + self.overlay_height).then_some(row - overlay_row)
    }
}
