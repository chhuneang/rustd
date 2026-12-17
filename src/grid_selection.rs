use crate::schema::{sanitize_tsv_cell, DynamicColumn, GridRow};

/// Coordinate `(row, col)` inside the virtualized grid (`col` is index inside active visible/displayed columns).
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
    pub is_row_drag: bool,
}

/// Instant summary statistics over selected cells (`Count`, `Numeric Count`, `Sum`).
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
        self.is_row_drag = false;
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
        self.is_row_drag = false;
    }

    pub fn begin_row_selection(&mut self, row: usize, total_cols: usize, shift: bool) {
        if total_cols == 0 {
            return;
        }
        let anchor_row = if shift {
            self.anchor.map(|a| a.row).unwrap_or(row)
        } else {
            row
        };
        self.anchor = Some(CellCoord {
            row: anchor_row,
            col: 0,
        });
        self.active = Some(CellCoord {
            row,
            col: total_cols - 1,
        });
        self.is_dragging = true;
        self.is_row_drag = true;
    }

    pub fn extend_row_drag(&mut self, row: usize, total_cols: usize) {
        if self.is_dragging && self.is_row_drag && total_cols > 0 {
            self.active = Some(CellCoord {
                row,
                col: total_cols - 1,
            });
        }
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
        self.is_row_drag = false;
    }

    pub fn move_by(
        &mut self,
        dr: isize,
        dc: isize,
        total_rows: usize,
        total_cols: usize,
        shift: bool,
    ) {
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

    pub fn move_to(
        &mut self,
        row: usize,
        col: usize,
        total_rows: usize,
        total_cols: usize,
        shift: bool,
    ) {
        if total_rows == 0 || total_cols == 0 {
            return;
        }
        let next = CellCoord {
            row: row.min(total_rows - 1),
            col: col.min(total_cols - 1),
        };
        if shift {
            if self.anchor.is_none() {
                self.anchor = Some(self.active.unwrap_or(CellCoord { row: 0, col: 0 }));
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
/// `col_slice_start` is the 0-based column index corresponding to `row.values[0]`.
pub fn compute_selection_stats(
    range: CellRange,
    cache_offset: usize,
    cached_rows: &[GridRow],
    col_slice_start: usize,
    cols: &[DynamicColumn],
) -> SelectionStats {
    let mut stats = SelectionStats::default();
    if cols.is_empty() {
        return stats;
    }
    if cached_rows.is_empty() {
        stats.has_uncached = true;
        return stats;
    }
    let cache_end = cache_offset + cached_rows.len();
    if range.r_min < cache_offset || range.r_max >= cache_end {
        stats.has_uncached = true;
    }
    if range.c_min < col_slice_start {
        stats.has_uncached = true;
    }

    let r_lo = range.r_min.max(cache_offset);
    let r_hi = range.r_max.min(cache_end - 1);
    if r_lo > r_hi {
        return stats;
    }
    let c_lo = range.c_min.max(col_slice_start);
    let c_hi = range.c_max.min(cols.len() - 1);

    for r in r_lo..=r_hi {
        let row = &cached_rows[r - cache_offset];
        let max_cached_col = col_slice_start + row.values.len();
        if c_hi >= max_cached_col {
            stats.has_uncached = true;
        }
        if c_lo > c_hi || c_lo >= max_cached_col {
            continue;
        }
        let row_c_hi = c_hi.min(max_cached_col - 1);
        for (offset, col_meta) in cols[c_lo..=row_c_hi].iter().enumerate() {
            let val_idx = (c_lo + offset) - col_slice_start;
            if row.has_content(val_idx) {
                stats.count += 1;
            }
            if let Some(val) = row.numeric_value(val_idx, col_meta.col_pos) {
                stats.numeric_count += 1;
                stats.sum += val;
            }
        }
    }
    stats
}

/// Builds tab-separated text (`\t` columns, `\n` rows) preserving full raw numeric precision & leading zeros.
pub fn build_selection_tsv(
    range: CellRange,
    cache_offset: usize,
    cached_rows: &[GridRow],
    col_slice_start: usize,
) -> String {
    if cached_rows.is_empty() {
        return String::new();
    }
    let cache_end = cache_offset + cached_rows.len();
    let r_lo = range.r_min.max(cache_offset);
    let r_hi = range.r_max.min(cache_end - 1);
    if r_lo > r_hi {
        return String::new();
    }
    let mut lines = Vec::with_capacity(r_hi - r_lo + 1);
    for r in r_lo..=r_hi {
        let row = &cached_rows[r - cache_offset];
        let mut cells = Vec::with_capacity(range.c_max.saturating_sub(range.c_min) + 1);
        for c in range.c_min..=range.c_max {
            let val = c
                .checked_sub(col_slice_start)
                .and_then(|vi| row.values.get(vi))
                .and_then(|opt| opt.as_deref())
                .unwrap_or("");
            cells.push(sanitize_tsv_cell(val));
        }
        lines.push(cells.join("\t"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ColumnKind;

    #[test]
    fn rectangular_drag_and_full_precision_tsv() {
        let cols = vec![
            DynamicColumn {
                col_pos: 0,
                excel_letter: "A".into(),
                internal_id: "col_0001".into(),
                original_header: Some("AC_NO".into()),
                display_header: "AC_NO".into(),
                multi_header_parts: vec![],
                is_blank_header: false,
                is_duplicate_header: false,
                duplicate_occurrence: 0,
                inferred_kind: ColumnKind::Text,
                dominant_num_fmt: None,
                non_empty_count: 2,
                numeric_count: 0,
                optional_gl_role: None,
            },
            DynamicColumn {
                col_pos: 1,
                excel_letter: "B".into(),
                internal_id: "col_0002".into(),
                original_header: Some("AMOUNT".into()),
                display_header: "AMOUNT".into(),
                multi_header_parts: vec![],
                is_blank_header: false,
                is_duplicate_header: true,
                duplicate_occurrence: 1,
                inferred_kind: ColumnKind::Number,
                dominant_num_fmt: None,
                non_empty_count: 2,
                numeric_count: 2,
                optional_gl_role: None,
            },
            DynamicColumn {
                col_pos: 2,
                excel_letter: "C".into(),
                internal_id: "col_0003".into(),
                original_header: Some("AMOUNT".into()),
                display_header: "AMOUNT".into(),
                multi_header_parts: vec![],
                is_blank_header: false,
                is_duplicate_header: true,
                duplicate_occurrence: 2,
                inferred_kind: ColumnKind::Number,
                dominant_num_fmt: None,
                non_empty_count: 2,
                numeric_count: 2,
                optional_gl_role: None,
            },
        ];

        let rows = vec![
            GridRow {
                row_id: 1,
                excel_row: 2,
                row_kind: "data".into(),
                is_blank_row: false,
                cell_types: "snn".into(),
                source_workbook: None,
                source_sheet: None,
                values: vec![
                    Some("001000".into()),
                    Some("1250.567891234".into()),
                    Some("0".into()),
                ],
            },
            GridRow {
                row_id: 2,
                excel_row: 3,
                row_kind: "data".into(),
                is_blank_row: false,
                cell_types: "snn".into(),
                source_workbook: None,
                source_sheet: None,
                values: vec![
                    Some("004000".into()),
                    Some("0".into()),
                    Some("250.125".into()),
                ],
            },
        ];

        let mut sel = GridSelection::default();
        sel.begin_selection(CellCoord { row: 1, col: 2 }, false);
        sel.extend_drag(CellCoord { row: 0, col: 0 });
        sel.end_drag();

        let range = sel.range().expect("range");
        let stats = compute_selection_stats(range, 0, &rows, 0, &cols);
        assert_eq!(stats.count, 6);
        assert_eq!(stats.numeric_count, 4);
        assert!((stats.sum - 1500.692891234).abs() < 1e-9);

        let tsv = build_selection_tsv(range, 0, &rows, 0);
        assert_eq!(tsv, "001000\t1250.567891234\t0\n004000\t0\t250.125");
    }

    #[test]
    fn row_gutter_selection_and_shift_extend() {
        let mut sel = GridSelection::default();
        sel.begin_row_selection(2, 5, false);
        assert!(sel.is_dragging);
        assert!(sel.is_row_drag);
        assert_eq!(
            sel.range(),
            Some(CellRange {
                r_min: 2,
                r_max: 2,
                c_min: 0,
                c_max: 4,
            })
        );

        sel.extend_row_drag(4, 5);
        assert_eq!(
            sel.range(),
            Some(CellRange {
                r_min: 2,
                r_max: 4,
                c_min: 0,
                c_max: 4,
            })
        );

        sel.end_drag();
        assert!(!sel.is_dragging);
        assert!(!sel.is_row_drag);

        sel.begin_row_selection(1, 5, true);
        assert_eq!(
            sel.range(),
            Some(CellRange {
                r_min: 1,
                r_max: 2,
                c_min: 0,
                c_max: 4,
            })
        );

        sel.begin_selection(CellCoord { row: 3, col: 2 }, false);
        assert!(!sel.is_row_drag);
        assert_eq!(
            sel.range(),
            Some(CellRange {
                r_min: 3,
                r_max: 3,
                c_min: 2,
                c_max: 2,
            })
        );
    }

    #[test]
    fn move_to_home_end_and_shift_extend() {
        let mut sel = GridSelection::default();
        sel.move_to(5, 4, 100, 10, false);
        assert_eq!(sel.anchor, Some(CellCoord { row: 5, col: 4 }));
        assert_eq!(sel.active, Some(CellCoord { row: 5, col: 4 }));

        // Shift+Home extends to column 0 in current row
        sel.move_to(5, 0, 100, 10, true);
        assert_eq!(
            sel.range(),
            Some(CellRange {
                r_min: 5,
                r_max: 5,
                c_min: 0,
                c_max: 4,
            })
        );

        // Ctrl+End without shift jumps to bottom-right
        sel.move_to(99, 9, 100, 10, false);
        assert_eq!(sel.anchor, Some(CellCoord { row: 99, col: 9 }));
        assert_eq!(sel.active, Some(CellCoord { row: 99, col: 9 }));

        // Empty dimensions are safe no-ops
        sel.move_to(0, 0, 0, 10, false);
        assert_eq!(sel.anchor, Some(CellCoord { row: 99, col: 9 }));
    }

    #[test]
    fn compute_stats_and_tsv_clamp_to_cached_window() {
        let cols = vec![DynamicColumn {
            col_pos: 0,
            excel_letter: "A".into(),
            internal_id: "col_0001".into(),
            original_header: Some("AMT".into()),
            display_header: "AMT".into(),
            multi_header_parts: vec![],
            is_blank_header: false,
            is_duplicate_header: false,
            duplicate_occurrence: 0,
            inferred_kind: ColumnKind::Number,
            dominant_num_fmt: None,
            non_empty_count: 2,
            numeric_count: 2,
            optional_gl_role: None,
        }];
        let rows = vec![
            GridRow {
                row_id: 11,
                excel_row: 12,
                row_kind: "data".into(),
                is_blank_row: false,
                cell_types: "n".into(),
                source_workbook: None,
                source_sheet: None,
                values: vec![Some("10.5".into())],
            },
            GridRow {
                row_id: 12,
                excel_row: 13,
                row_kind: "data".into(),
                is_blank_row: false,
                cell_types: "n".into(),
                source_workbook: None,
                source_sheet: None,
                values: vec![Some("20.25".into())],
            },
        ];

        // Range spans 10M rows across a 2-row cache window starting at row 10
        let huge_range = CellRange {
            r_min: 0,
            r_max: 10_000_000,
            c_min: 0,
            c_max: 0,
        };
        let stats = compute_selection_stats(huge_range, 10, &rows, 0, &cols);
        assert!(stats.has_uncached);
        assert_eq!(stats.count, 2);
        assert_eq!(stats.numeric_count, 2);
        assert!((stats.sum - 30.75).abs() < 1e-9);

        let tsv = build_selection_tsv(huge_range, 10, &rows, 0);
        assert_eq!(tsv, "10.5\n20.25");
    }
}
