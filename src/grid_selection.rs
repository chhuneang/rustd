use crate::schema::{sanitize_tsv_cell, GlRow, GridColumn};

/// Coordinate `(row, col)` inside the virtualized grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellCoord {
    pub row: usize,
    pub col: usize,
}

/// Normalized inclusive rectangular selection range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellRange {
    pub r_min: usize,
    pub r_max: usize,
    pub c_min: usize,
    pub c_max: usize,
}

/// Tracks Excel-style single-cell and rectangular drag selection.
#[derive(Debug, Clone, Default)]
pub struct GridSelection {
    pub anchor: Option<CellCoord>,
    pub active: Option<CellCoord>,
    pub is_dragging: bool,
}

/// Instant (`0ms`) summary statistics over the cached viewport cells inside `CellRange`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SelectionStats {
    pub count: usize,
    pub numeric_count: usize,
    pub sum: f64,
    pub has_uncached: bool,
}

impl GridSelection {
    pub fn clear(&mut self) {
        self.anchor = None;
        self.active = None;
        self.is_dragging = false;
    }

    pub fn begin_selection(&mut self, cell: CellCoord, shift: bool) {
        if shift {
            if self.anchor.is_none() {
                self.anchor = Some(cell);
            }
            self.active = Some(cell);
        } else {
            self.anchor = Some(cell);
            self.active = Some(cell);
        }
        self.is_dragging = true;
    }

    pub fn extend_drag(&mut self, cell: CellCoord) {
        if self.is_dragging {
            if self.anchor.is_none() {
                self.anchor = Some(cell);
            }
            self.active = Some(cell);
        }
    }

    pub fn end_drag(&mut self) {
        self.is_dragging = false;
    }

    pub fn move_by(&mut self, dr: isize, dc: isize, total_rows: usize, total_cols: usize, shift: bool) {
        if total_rows == 0 || total_cols == 0 {
            return;
        }
        let base = self
            .active
            .or(self.anchor)
            .unwrap_or(CellCoord { row: 0, col: 0 });
        let next_r = (base.row as isize + dr).clamp(0, (total_rows - 1) as isize) as usize;
        let next_c = (base.col as isize + dc).clamp(0, (total_cols - 1) as isize) as usize;
        let next = CellCoord {
            row: next_r,
            col: next_c,
        };
        if shift {
            if self.anchor.is_none() {
                self.anchor = Some(base);
            }
            self.active = Some(next);
        } else {
            self.anchor = Some(next);
            self.active = Some(next);
        }
    }

    pub fn range(&self) -> Option<CellRange> {
        let a = self.anchor?;
        let b = self.active.unwrap_or(a);
        Some(CellRange {
            r_min: a.row.min(b.row),
            r_max: a.row.max(b.row),
            c_min: a.col.min(b.col),
            c_max: a.col.max(b.col),
        })
    }

    pub fn contains(&self, row: usize, col: usize) -> bool {
        let Some(r) = self.range() else {
            return false;
        };
        row >= r.r_min && row <= r.r_max && col >= r.c_min && col <= r.c_max
    }

    pub fn is_anchor(&self, row: usize, col: usize) -> bool {
        self.anchor == Some(CellCoord { row, col })
    }
}

/// Computes Excel-style `Count` and `Sum` immediately from the cached viewport slice.
pub fn compute_selection_stats(
    range: CellRange,
    cache_offset: usize,
    cached_rows: &[GlRow],
) -> SelectionStats {
    let mut stats = SelectionStats::default();
    for r in range.r_min..=range.r_max {
        let Some(row) = r
            .checked_sub(cache_offset)
            .and_then(|rel| cached_rows.get(rel))
        else {
            stats.has_uncached = true;
            continue;
        };
        for c in range.c_min..=range.c_max {
            let Some(&col) = GridColumn::ALL.get(c) else {
                continue;
            };
            if row.has_content(col) {
                stats.count += 1;
            }
            if let Some(val) = row.numeric_value(col) {
                stats.numeric_count += 1;
                stats.sum += val;
            }
        }
    }
    stats
}

/// Builds tab-separated text (`\t` columns, `\n` rows) preserving full raw numeric precision.
pub fn build_selection_tsv(
    range: CellRange,
    cache_offset: usize,
    cached_rows: &[GlRow],
) -> String {
    let mut lines = Vec::with_capacity(range.r_max.saturating_sub(range.r_min) + 1);
    for r in range.r_min..=range.r_max {
        let Some(row) = r
            .checked_sub(cache_offset)
            .and_then(|rel| cached_rows.get(rel))
        else {
            continue;
        };
        let mut cells = Vec::with_capacity(range.c_max.saturating_sub(range.c_min) + 1);
        for c in range.c_min..=range.c_max {
            if let Some(&col) = GridColumn::ALL.get(c) {
                cells.push(sanitize_tsv_cell(&row.cell_raw(col)));
            }
        }
        lines.push(cells.join("\t"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rows() -> Vec<GlRow> {
        vec![
            GlRow {
                row_id: 1,
                account_code: Some("101000".into()),
                debit: Some(1250.5678),
                credit: Some(0.0),
                ..Default::default()
            },
            GlRow {
                row_id: 2,
                account_code: Some("400100".into()),
                debit: Some(0.0),
                credit: Some(250.125),
                ..Default::default()
            },
        ]
    }

    #[test]
    fn rectangular_drag_and_raw_tsv_precision() {
        let rows = sample_rows();
        let mut sel = GridSelection::default();
        // Drag backwards from (row 1, col 8 Credit) to (row 0, col 7 Debit)
        sel.begin_selection(CellCoord { row: 1, col: 8 }, false);
        sel.extend_drag(CellCoord { row: 0, col: 7 });
        sel.end_drag();

        let range = sel.range().expect("range");
        assert_eq!(
            range,
            CellRange {
                r_min: 0,
                r_max: 1,
                c_min: 7,
                c_max: 8
            }
        );

        let stats = compute_selection_stats(range, 0, &rows);
        assert_eq!(stats.count, 4);
        assert_eq!(stats.numeric_count, 4);
        assert!((stats.sum - 1500.6928).abs() < 1e-9);

        let tsv = build_selection_tsv(range, 0, &rows);
        assert_eq!(tsv, "1250.5678\t0\n0\t250.125");
    }
}
