use anyhow::{bail, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;
use walkdir::WalkDir;

use crate::schema::{map_header, CanonicalCol, ColumnKind};
use crate::xlsx_stream::{
    index_to_excel_col, scan_workbook_preview, CellType, DateSystem, MergedRegion, ParsedRow,
    SheetPreviewData, WorkbookPreviewData,
};

pub const DEFAULT_PREVIEW_ROWS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HeaderConfidence {
    High,
    Medium,
    HeaderlessSuggested,
    EmptySheet,
}

impl HeaderConfidence {
    pub fn label(self) -> &'static str {
        match self {
            Self::High => "Auto (High)",
            Self::Medium => "Auto (Medium)",
            Self::HeaderlessSuggested => "No Header Row",
            Self::EmptySheet => "Empty Sheet",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum OptionalRoleSource {
    AutoSuggested,
    Profile,
    Manual,
    #[default]
    None,
}

/// User-confirmable header selection for a single worksheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeaderSelection {
    pub has_header_row: bool,
    pub header_start_row: Option<u64>,
    pub header_end_row: Option<u64>,
    pub data_start_row: u64,
    pub confidence: HeaderConfidence,
    pub reason: String,
}

/// Detected column metadata in exact original worksheet column order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedColumn {
    pub col_pos: usize,
    pub excel_letter: String,
    pub internal_id: String,
    pub original_header: Option<String>,
    pub display_header: String,
    pub multi_header_parts: Vec<String>,
    pub is_blank_header: bool,
    pub is_duplicate_header: bool,
    pub duplicate_occurrence: usize,
    pub sample_values: Vec<String>,
    pub inferred_kind: ColumnKind,
    pub optional_gl_role: Option<CanonicalCol>,
    pub optional_role_source: OptionalRoleSource,
}

/// Complete per-sheet import plan (never drops columns, never renames original headers).
#[derive(Debug, Clone)]
pub struct SheetImportPlan {
    pub workbook_path: PathBuf,
    pub workbook_name: String,
    pub date_system: DateSystem,
    pub sheet_index: usize,
    pub sheet_name: String,
    pub sheet_state: String,
    pub declared_dimension: Option<String>,
    pub declared_rows: Option<u64>,
    pub declared_cols: Option<usize>,
    pub preview_rows: Vec<ParsedRow>,
    pub merged_cells: Vec<MergedRegion>,
    pub max_col_seen_in_preview: usize,
    pub header_selection: HeaderSelection,
    pub columns: Vec<DetectedColumn>,
    pub header_signature: String,
    pub unsupported_features: Vec<String>,
    pub error: Option<String>,
}

impl SheetImportPlan {
    /// Updates header row settings and rebuilds `columns` + `header_signature` deterministically.
    pub fn set_header_selection(
        &mut self,
        has_header_row: bool,
        start_row: Option<u64>,
        end_row: Option<u64>,
        reason: String,
    ) {
        let prev_roles: HashMap<usize, (Option<CanonicalCol>, OptionalRoleSource)> = self
            .columns
            .iter()
            .map(|c| (c.col_pos, (c.optional_gl_role, c.optional_role_source)))
            .collect();

        let sel = if has_header_row {
            let s = start_row.unwrap_or(1).max(1);
            let e = end_row.unwrap_or(s).max(s);
            HeaderSelection {
                has_header_row: true,
                header_start_row: Some(s),
                header_end_row: Some(e),
                data_start_row: e + 1,
                confidence: HeaderConfidence::High,
                reason,
            }
        } else {
            HeaderSelection {
                has_header_row: false,
                header_start_row: None,
                header_end_row: None,
                data_start_row: 1,
                confidence: HeaderConfidence::HeaderlessSuggested,
                reason,
            }
        };

        let mut cols = build_columns_for_selection(
            &self.preview_rows,
            &self.merged_cells,
            self.declared_cols,
            self.max_col_seen_in_preview,
            &sel,
        );
        for c in &mut cols {
            if let Some(&(role, src)) = prev_roles.get(&c.col_pos) {
                if src == OptionalRoleSource::Manual || src == OptionalRoleSource::Profile {
                    c.optional_gl_role = role;
                    c.optional_role_source = src;
                }
            }
        }
        self.header_signature = compute_header_signature(sel.has_header_row, &cols);
        self.header_selection = sel;
        self.columns = cols;
    }
}

/// Group of 2+ worksheets sharing the exact ordered header sequence (including blanks & duplicates).
#[derive(Debug, Clone)]
pub struct PreviewSchemaGroup {
    pub group_id: usize,
    pub group_name: String,
    pub header_signature: String,
    pub column_count: usize,
    pub sheet_keys: Vec<(String, String)>,
    pub columns: Vec<DetectedColumn>,
}

/// Result of Step 2 (fast non-destructive folder structure scan).
#[derive(Debug, Clone)]
pub struct FolderScanResult {
    pub input_dir: PathBuf,
    pub scan_rows: usize,
    pub total_workbooks: usize,
    pub total_worksheets: usize,
    pub estimated_total_rows: Option<u64>,
    pub sheets: Vec<SheetImportPlan>,
    pub schema_groups: Vec<PreviewSchemaGroup>,
    pub elapsed_secs: f64,
}

/// Discovers supported Excel workbooks recursively, skipping temporary lock files (`~$*`).
pub fn discover_excel_files(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        bail!("Input folder does not exist: {}", dir.display());
    }
    let mut files: Vec<PathBuf> = WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .filter(|p| {
            let ext_ok = p
                .extension()
                .and_then(|s| s.to_str())
                .map(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "xlsx" | "xlsm" | "xls" | "xlsb" | "ods"
                    )
                })
                .unwrap_or(false);
            let is_temp = p
                .file_name()
                .and_then(|s| s.to_str())
                .map(|name| name.starts_with("~$"))
                .unwrap_or(false);
            ext_ok && !is_temp
        })
        .collect();
    files.sort();
    Ok(files)
}

/// Scans all workbooks and sheets in `input_dir` using bounded parallelism (`max_workers`).
pub fn scan_folder_structures<F>(
    input_dir: &Path,
    preview_rows: usize,
    max_workers: usize,
    cancel: &AtomicBool,
    mut on_workbook_done: F,
) -> Result<FolderScanResult>
where
    F: FnMut(usize, usize, &str) + Send,
{
    let t0 = Instant::now();
    let files = discover_excel_files(input_dir)?;
    if files.is_empty() {
        bail!(
            "No Excel files (.xlsx/.xlsm/.xls/.xlsb/.ods) found in {}",
            input_dir.display()
        );
    }

    let total_workbooks = files.len();
    let workers = max_workers.clamp(1, 6).min(total_workbooks);
    let pool = if workers > 1 {
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .ok()
    } else {
        None
    };

    let done_counter = AtomicUsize::new(0);
    let previews: Vec<WorkbookPreviewData> = match pool {
        None => {
            let mut out = Vec::with_capacity(files.len());
            for p in &files {
                if cancel.load(Ordering::Relaxed) {
                    bail!("Workbook scan cancelled by user");
                }
                let prev = scan_workbook_preview(p, preview_rows);
                let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                on_workbook_done(done, total_workbooks, &prev.workbook_name);
                out.push(prev);
            }
            out
        }
        Some(pool) => {
            // Bounded parallel scan with channel progress if needed
            let (tx, rx) = std::sync::mpsc::channel::<String>();
            let out = std::thread::scope(|s| {
                let worker_handle = s.spawn(|| {
                    let res: Vec<WorkbookPreviewData> = pool.install(|| {
                        files
                            .par_iter()
                            .map(|p| {
                                if cancel.load(Ordering::Relaxed) {
                                    return WorkbookPreviewData {
                                        workbook_path: p.clone(),
                                        workbook_name: p
                                            .file_name()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or("unknown.xlsx")
                                            .to_string(),
                                        date_system: DateSystem::Date1900,
                                        sheets: Vec::new(),
                                        unsupported_features: Vec::new(),
                                        error: Some("Scan cancelled by user".to_string()),
                                    };
                                }
                                let prev = scan_workbook_preview(p, preview_rows);
                                let _ = tx.send(prev.workbook_name.clone());
                                prev
                            })
                            .collect()
                    });
                    drop(tx);
                    res
                });
                while let Ok(wb_name) = rx.recv() {
                    let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    on_workbook_done(done, total_workbooks, &wb_name);
                }
                worker_handle
                    .join()
                    .map_err(|_| anyhow::anyhow!("Workbook scan worker thread panicked"))
            })?;
            if cancel.load(Ordering::Relaxed) {
                bail!("Workbook scan cancelled by user");
            }
            out
        }
    };

    let mut sheets = Vec::new();
    for wb in previews {
        if let Some(err) = wb.error {
            sheets.push(SheetImportPlan {
                workbook_path: wb.workbook_path,
                workbook_name: wb.workbook_name,
                date_system: wb.date_system,
                sheet_index: 0,
                sheet_name: "(workbook)".to_string(),
                sheet_state: "visible".to_string(),
                declared_dimension: None,
                declared_rows: None,
                declared_cols: None,
                preview_rows: Vec::new(),
                merged_cells: Vec::new(),
                max_col_seen_in_preview: 0,
                header_selection: HeaderSelection {
                    has_header_row: false,
                    header_start_row: None,
                    header_end_row: None,
                    data_start_row: 1,
                    confidence: HeaderConfidence::EmptySheet,
                    reason: format!("Workbook open error: {err}"),
                },
                columns: Vec::new(),
                header_signature: compute_header_signature(false, &[]),
                unsupported_features: wb.unsupported_features,
                error: Some(err),
            });
            continue;
        }
        for sh in wb.sheets {
            sheets.push(build_sheet_import_plan(
                &wb.workbook_path,
                &wb.workbook_name,
                wb.date_system,
                sh,
            ));
        }
    }

    let total_worksheets = sheets.len();
    let estimated_total_rows = if sheets
        .iter()
        .all(|s| s.error.is_none() && s.declared_rows.is_some())
    {
        Some(sheets.iter().filter_map(|s| s.declared_rows).sum())
    } else {
        None
    };

    let schema_groups = compute_schema_groups(&sheets);

    Ok(FolderScanResult {
        input_dir: input_dir.to_path_buf(),
        scan_rows: preview_rows,
        total_workbooks,
        total_worksheets,
        estimated_total_rows,
        sheets,
        schema_groups,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}

/// Builds a `SheetImportPlan` from preview rows using purely structural header detection.
pub fn build_sheet_import_plan(
    workbook_path: &Path,
    workbook_name: &str,
    date_system: DateSystem,
    preview: SheetPreviewData,
) -> SheetImportPlan {
    if let Some(err) = preview.error {
        return SheetImportPlan {
            workbook_path: workbook_path.to_path_buf(),
            workbook_name: workbook_name.to_string(),
            date_system,
            sheet_index: preview.sheet_index,
            sheet_name: preview.sheet_name,
            sheet_state: preview.sheet_state,
            declared_dimension: preview.declared_dimension,
            declared_rows: preview.declared_rows,
            declared_cols: preview.declared_cols,
            preview_rows: preview.top_rows,
            merged_cells: preview.merged_cells,
            max_col_seen_in_preview: preview.max_col_seen_in_preview,
            header_selection: HeaderSelection {
                has_header_row: false,
                header_start_row: None,
                header_end_row: None,
                data_start_row: 1,
                confidence: HeaderConfidence::EmptySheet,
                reason: format!("Sheet read error: {err}"),
            },
            columns: Vec::new(),
            header_signature: compute_header_signature(false, &[]),
            unsupported_features: preview.unsupported_features,
            error: Some(err),
        };
    }

    let selection = suggest_header_selection(
        &preview.top_rows,
        &preview.merged_cells,
        preview.max_col_seen_in_preview,
    );
    let columns = build_columns_for_selection(
        &preview.top_rows,
        &preview.merged_cells,
        preview.declared_cols,
        preview.max_col_seen_in_preview,
        &selection,
    );
    let header_signature = compute_header_signature(selection.has_header_row, &columns);

    SheetImportPlan {
        workbook_path: workbook_path.to_path_buf(),
        workbook_name: workbook_name.to_string(),
        date_system,
        sheet_index: preview.sheet_index,
        sheet_name: preview.sheet_name,
        sheet_state: preview.sheet_state,
        declared_dimension: preview.declared_dimension,
        declared_rows: preview.declared_rows,
        declared_cols: preview.declared_cols,
        preview_rows: preview.top_rows,
        merged_cells: preview.merged_cells,
        max_col_seen_in_preview: preview.max_col_seen_in_preview,
        header_selection: selection,
        columns,
        header_signature,
        unsupported_features: preview.unsupported_features,
        error: None,
    }
}

/// Structurally detects the most likely header row(s) without relying on any predefined GL column names.
pub fn suggest_header_selection(
    top_rows: &[ParsedRow],
    merged_cells: &[MergedRegion],
    max_col_seen: usize,
) -> HeaderSelection {
    let populated: Vec<(usize, &ParsedRow)> = top_rows
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.is_blank && r.cells.iter().any(|c| c.value.is_some()))
        .collect();

    if populated.is_empty() {
        return HeaderSelection {
            has_header_row: false,
            header_start_row: None,
            header_end_row: None,
            data_start_row: 1,
            confidence: HeaderConfidence::EmptySheet,
            reason: "Worksheet contains no populated cells in scanned range".to_string(),
        };
    }

    let table_width = max_col_seen.max(1);

    if populated.len() == 1 {
        let (_, only_row) = populated[0];
        let non_empty = only_row.cells.iter().filter(|c| c.value.is_some()).count();
        let all_non_numeric_strings = only_row.cells.iter().all(|c| {
            c.value.is_none()
                || (c.cell_type == CellType::String
                    && !looks_like_data_literal(c.value.as_deref().unwrap_or("")))
        });
        if all_non_numeric_strings && non_empty >= 1 {
            return HeaderSelection {
                has_header_row: true,
                header_start_row: Some(only_row.excel_row),
                header_end_row: Some(only_row.excel_row),
                data_start_row: only_row.excel_row + 1,
                confidence: HeaderConfidence::Medium,
                reason: format!("Single text row found at Excel row {}", only_row.excel_row),
            };
        }
        return HeaderSelection {
            has_header_row: false,
            header_start_row: None,
            header_end_row: None,
            data_start_row: 1,
            confidence: HeaderConfidence::HeaderlessSuggested,
            reason: "Single row contains numeric/date data; suggesting headerless import"
                .to_string(),
        };
    }

    let mut best_pop_idx = 0usize;
    let mut best_score = i64::MIN;
    let mut best_contrast_cols = 0usize;
    let mut best_non_string_cnt = 0usize;
    let mut best_string_cnt = 0usize;

    for (pop_idx, (_, cand_row)) in populated.iter().enumerate() {
        let mut non_empty = 0usize;
        let mut string_cnt = 0usize;
        let mut non_string_cnt = 0usize;
        let mut data_literal_strings = 0usize;
        let mut long_text_cnt = 0usize;
        let mut unique_labels = HashSet::<String>::new();

        for c in &cand_row.cells {
            let Some(val) = c.value.as_deref() else {
                continue;
            };
            non_empty += 1;
            match c.cell_type {
                CellType::String => {
                    string_cnt += 1;
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        unique_labels.insert(trimmed.to_string());
                    }
                    if trimmed.chars().count() > 80 {
                        long_text_cnt += 1;
                    }
                    if looks_like_data_literal(trimmed) {
                        data_literal_strings += 1;
                    }
                }
                CellType::Empty => {}
                _ => non_string_cnt += 1,
            }
        }

        // Check wide horizontal merge covering this candidate row (typical title banner)
        let has_wide_merge = merged_cells.iter().any(|m| {
            m.start_row <= cand_row.excel_row
                && cand_row.excel_row <= m.end_row
                && (m.end_col - m.start_col + 1) >= 3
                && (m.end_col - m.start_col + 1) * 2 >= table_width
        });

        let mut score: i64 = 0;
        score += (non_empty as i64) * 5;
        score += (unique_labels.len() as i64) * 6;
        score -= (non_string_cnt as i64) * 30;
        score -= (data_literal_strings as i64) * 18;
        score -= (long_text_cnt as i64) * 20;

        if non_empty == 1 && table_width >= 2 {
            score -= 80;
        }
        if has_wide_merge && non_empty <= 2 {
            score -= 65;
        }

        // Compare against up to 10 populated rows strictly below this candidate
        let below = &populated[(pop_idx + 1).min(populated.len())..];
        let sample_below = &below[..below.len().min(10)];
        let mut contrast_cols = 0usize;
        if !sample_below.is_empty() {
            for c in &cand_row.cells {
                if c.value.is_none() || c.cell_type != CellType::String {
                    continue;
                }
                let hdr_trimmed = c.value.as_deref().unwrap_or("").trim();
                let hdr_is_literal = looks_like_data_literal(hdr_trimmed);
                let mut below_non_empty = 0usize;
                let mut below_typed_or_literal = 0usize;
                let mut below_diff_values = 0usize;

                for (_, dr) in sample_below {
                    if let Some(dc) = dr.cells.iter().find(|dc| dc.col_pos == c.col_pos) {
                        if let Some(dv) = dc.value.as_deref() {
                            below_non_empty += 1;
                            if dc.cell_type != CellType::String
                                || looks_like_data_literal(dv.trim())
                            {
                                below_typed_or_literal += 1;
                            }
                            if dv.trim() != hdr_trimmed {
                                below_diff_values += 1;
                            }
                        }
                    }
                }

                if !hdr_is_literal
                    && below_non_empty > 0
                    && below_typed_or_literal * 2 >= below_non_empty
                {
                    contrast_cols += 1;
                    score += 15;
                } else if !hdr_is_literal
                    && below_non_empty > 0
                    && below_diff_values == below_non_empty
                {
                    score += 4;
                }
            }
        } else {
            // Last row in preview has no data rows below it; penalize so actual header above wins.
            score -= 25;
        }

        // Mild tie-breaker preferring earlier rows when scores are otherwise tied
        score -= cand_row.excel_row as i64;

        if score > best_score {
            best_score = score;
            best_pop_idx = pop_idx;
            best_contrast_cols = contrast_cols;
            best_non_string_cnt = non_string_cnt;
            best_string_cnt = string_cnt;
        }
    }

    let (_, best_row) = populated[best_pop_idx];

    // Headerless check: if the best row has numeric/date cells dominating or looks identical to data rows below
    let (_, first_row) = populated[0];
    if best_non_string_cnt > 0 && best_string_cnt <= best_non_string_cnt {
        return HeaderSelection {
            has_header_row: false,
            header_start_row: None,
            header_end_row: None,
            data_start_row: 1,
            confidence: HeaderConfidence::HeaderlessSuggested,
            reason: format!(
                "Row {} contains numeric/date values with no label header row",
                first_row.excel_row
            ),
        };
    }

    // Also check if best_row is row 1 (or first populated) with NO type contrast AND contains data-like literals
    let first_non_empty = best_row.cells.iter().filter(|c| c.value.is_some()).count();
    let first_has_data_literals = best_row.cells.iter().any(|c| {
        c.cell_type != CellType::String
            || c.value
                .as_deref()
                .is_some_and(|v| looks_like_data_literal(v.trim()))
    });
    let first_all_data_literals = first_non_empty > 0
        && best_row.cells.iter().all(|c| {
            c.value.is_none()
                || c.cell_type != CellType::String
                || c.value
                    .as_deref()
                    .is_some_and(|v| looks_like_data_literal(v.trim()))
        });
    if best_pop_idx == 0
        && best_contrast_cols == 0
        && ((first_has_data_literals && best_non_string_cnt > 0) || first_all_data_literals)
    {
        return HeaderSelection {
            has_header_row: false,
            header_start_row: None,
            header_end_row: None,
            data_start_row: 1,
            confidence: HeaderConfidence::HeaderlessSuggested,
            reason: "Top rows share data types without a distinct header row".to_string(),
        };
    }

    // Check for multi-row merged group header immediately above `best_row`
    let mut header_start_row = best_row.excel_row;
    let header_end_row = best_row.excel_row;
    if best_row.excel_row > 1 {
        let prev_excel_row = best_row.excel_row - 1;
        if let Some(prev_row) = top_rows
            .iter()
            .find(|r| r.excel_row == prev_excel_row && !r.is_blank)
        {
            let prev_non_empty = prev_row.cells.iter().filter(|c| c.value.is_some()).count();
            let prev_all_strings = prev_row
                .cells
                .iter()
                .all(|c| c.value.is_none() || c.cell_type == CellType::String);
            let prev_has_group_merge = merged_cells.iter().any(|m| {
                m.start_row == prev_excel_row
                    && m.end_col > m.start_col
                    && (m.end_col - m.start_col + 1) < table_width
            });
            let prev_is_single_title_banner = prev_non_empty == 1
                && (!prev_has_group_merge
                    || merged_cells.iter().any(|m| {
                        m.start_row == prev_excel_row
                            && m.start_col == 0
                            && (m.end_col - m.start_col + 1) * 2 > table_width
                    }));
            if prev_all_strings && prev_has_group_merge && !prev_is_single_title_banner {
                header_start_row = prev_excel_row;
            }
        }
    }

    let confidence = if best_contrast_cols > 0 || best_score >= 25 {
        HeaderConfidence::High
    } else {
        HeaderConfidence::Medium
    };

    let reason = if header_start_row < header_end_row {
        format!("Detected multi-row header at Excel rows {header_start_row}-{header_end_row}")
    } else {
        format!("Detected header row at Excel row {header_end_row} (structural score {best_score})")
    };

    HeaderSelection {
        has_header_row: true,
        header_start_row: Some(header_start_row),
        header_end_row: Some(header_end_row),
        data_start_row: header_end_row + 1,
        confidence,
        reason,
    }
}

/// Checks if a string looks like a numeric amount, date, or account-like numeric code (not a column header label).
fn looks_like_data_literal(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('#') {
        return true;
    }
    // Pure integer/decimal/currency-formatted number
    let stripped = trimmed
        .trim_start_matches(['$', '€', '£', '¥', '-', '+', '('])
        .trim_end_matches([')', '-', '%']);
    if !stripped.is_empty()
        && stripped
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b',' || b == b'.')
        && stripped.bytes().any(|b| b.is_ascii_digit())
    {
        return true;
    }
    // ISO date pattern YYYY-MM-DD or MM/DD/YYYY
    if trimmed.len() >= 8
        && trimmed.len() <= 19
        && trimmed.bytes().filter(|&b| b == b'-' || b == b'/').count() == 2
        && trimmed.bytes().filter(|b| b.is_ascii_digit()).count() >= 6
    {
        return true;
    }
    false
}

/// Builds the exact ordered column definitions (`col_0001..col_NNNN`) for a sheet's header selection.
pub fn build_columns_for_selection(
    top_rows: &[ParsedRow],
    merged_cells: &[MergedRegion],
    declared_cols: Option<usize>,
    max_col_seen: usize,
    selection: &HeaderSelection,
) -> Vec<DetectedColumn> {
    let capped_declared = declared_cols.filter(|&c| c <= 256).unwrap_or(0);
    let mut table_width = max_col_seen.max(capped_declared);
    if selection.has_header_row {
        if let (Some(sr), Some(er)) = (selection.header_start_row, selection.header_end_row) {
            for m in merged_cells {
                if m.start_row <= er && m.end_row >= sr && m.end_col < 256 {
                    table_width = table_width.max(m.end_col + 1);
                }
            }
        }
    }
    if table_width == 0 {
        return Vec::new();
    }

    let row_map: HashMap<u64, &ParsedRow> = top_rows.iter().map(|r| (r.excel_row, r)).collect();

    let cell_value_at = |r: u64, c: usize| -> Option<String> {
        row_map
            .get(&r)
            .and_then(|pr| pr.cells.iter().find(|cell| cell.col_pos == c))
            .and_then(|cell| cell.value.clone())
    };

    let data_rows: Vec<&ParsedRow> = top_rows
        .iter()
        .filter(|r| r.excel_row >= selection.data_start_row && !r.is_blank)
        .collect();

    // First pass: extract raw exact header strings per column position
    let mut raw_headers: Vec<(Option<String>, Vec<String>)> = Vec::with_capacity(table_width);
    let mut name_totals: HashMap<String, usize> = HashMap::new();

    for col_pos in 0..table_width {
        if !selection.has_header_row {
            raw_headers.push((None, Vec::new()));
            continue;
        }
        let sr = selection.header_start_row.unwrap_or(1);
        let er = selection.header_end_row.unwrap_or(sr);
        let mut parts: Vec<String> = Vec::new();
        let mut seen_merge_origins: Vec<(u64, usize)> = Vec::new();

        for r in sr..=er {
            let direct = cell_value_at(r, col_pos);
            let resolved = if direct.as_deref().is_some_and(|s| !s.is_empty()) {
                direct
            } else if let Some(m) = merged_cells.iter().find(|m| {
                m.start_row <= r && r <= m.end_row && m.start_col <= col_pos && col_pos <= m.end_col
            }) {
                // Avoid repeating the same vertical/2D merged cell across consecutive header rows
                let origin = (m.start_row, m.start_col);
                if (m.start_row >= sr && origin.0 < r && origin.1 == col_pos)
                    || seen_merge_origins.contains(&origin)
                {
                    None
                } else {
                    seen_merge_origins.push(origin);
                    cell_value_at(m.start_row, m.start_col)
                }
            } else {
                None
            };
            if let Some(txt) = resolved {
                if !txt.trim().is_empty() || !txt.is_empty() {
                    parts.push(txt);
                }
            }
        }

        let original_header = if parts.is_empty() {
            None
        } else if parts.len() == 1 {
            Some(parts[0].clone())
        } else {
            Some(parts.join(" / "))
        };

        if let Some(h) = &original_header {
            if !h.is_empty() {
                *name_totals.entry(h.clone()).or_insert(0) += 1;
            }
        }
        raw_headers.push((original_header, parts));
    }

    // Second pass: assign stable internal IDs `col_0001..col_NNNN`, duplicate tracking, samples, and inferred kinds
    let mut seen_counts: HashMap<String, usize> = HashMap::new();
    let mut columns = Vec::with_capacity(table_width);

    for (col_pos, (original_header, multi_parts)) in raw_headers.into_iter().enumerate() {
        let excel_letter = index_to_excel_col(col_pos);
        let internal_id = format!("col_{:04}", col_pos + 1);
        let is_blank_header = original_header.as_deref().is_none_or(|s| s.is_empty());

        let (is_duplicate_header, duplicate_occurrence) = if let Some(h) = &original_header {
            if h.is_empty() {
                (false, 0)
            } else {
                let total = name_totals.get(h).copied().unwrap_or(1);
                let occ = seen_counts.entry(h.clone()).or_insert(0);
                *occ += 1;
                (total > 1, if total > 1 { *occ } else { 0 })
            }
        } else {
            (false, 0)
        };

        let display_header = if !selection.has_header_row {
            excel_letter.clone()
        } else if let Some(h) = &original_header {
            if h.is_empty() {
                "[Blank]".to_string()
            } else {
                h.clone()
            }
        } else {
            "[Blank]".to_string()
        };

        // Sample up to 3 distinct non-empty values & infer dominant kind from preview data rows
        let mut samples = Vec::new();
        let mut num_cnt = 0usize;
        let mut date_cnt = 0usize;
        let mut bool_cnt = 0usize;
        let mut text_cnt = 0usize;
        let mut total_cnt = 0usize;

        for dr in &data_rows {
            if let Some(cell) = dr.cells.iter().find(|c| c.col_pos == col_pos) {
                if let Some(v) = &cell.value {
                    total_cnt += 1;
                    match cell.cell_type {
                        CellType::Number => num_cnt += 1,
                        CellType::Date => date_cnt += 1,
                        CellType::Bool => bool_cnt += 1,
                        CellType::String | CellType::Error => text_cnt += 1,
                        CellType::Empty => {}
                    }
                    if samples.len() < 3 && !samples.contains(v) {
                        samples.push(v.clone());
                    }
                }
            }
        }

        let inferred_kind = if total_cnt == 0 {
            ColumnKind::Empty
        } else if num_cnt == total_cnt {
            ColumnKind::Number
        } else if date_cnt == total_cnt {
            ColumnKind::Date
        } else if bool_cnt == total_cnt {
            ColumnKind::Boolean
        } else if text_cnt == total_cnt {
            ColumnKind::Text
        } else if num_cnt * 10 >= total_cnt * 8 {
            ColumnKind::Number
        } else if date_cnt * 10 >= total_cnt * 8 {
            ColumnKind::Date
        } else {
            ColumnKind::Mixed
        };

        // Optional GL role hint ONLY (never mandatory, never renames original_header)
        let optional_gl_role = original_header.as_deref().and_then(map_header);
        let optional_role_source = if optional_gl_role.is_some() {
            OptionalRoleSource::AutoSuggested
        } else {
            OptionalRoleSource::None
        };

        columns.push(DetectedColumn {
            col_pos,
            excel_letter,
            internal_id,
            original_header,
            display_header,
            multi_header_parts: multi_parts,
            is_blank_header,
            is_duplicate_header,
            duplicate_occurrence,
            sample_values: samples,
            inferred_kind,
            optional_gl_role,
            optional_role_source,
        });
    }

    columns
}

/// Computes an exact ordered header signature including blanks (`null`) and duplicate positions.
pub fn compute_header_signature(has_header_row: bool, cols: &[DetectedColumn]) -> String {
    #[derive(Serialize)]
    struct Sig<'a> {
        has_header_row: bool,
        headers: Vec<Option<&'a str>>,
    }
    let sig = Sig {
        has_header_row,
        headers: cols
            .iter()
            .map(|c| {
                if c.is_blank_header {
                    None
                } else {
                    c.original_header.as_deref()
                }
            })
            .collect(),
    };
    serde_json::to_string(&sig).unwrap_or_else(|_| "{}".to_string())
}

/// Finds groups of 2+ worksheets that share an identical ordered header sequence (excluding headerless/empty sheets).
pub fn compute_schema_groups(sheets: &[SheetImportPlan]) -> Vec<PreviewSchemaGroup> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<&SheetImportPlan>> = HashMap::new();

    for s in sheets {
        if s.error.is_some() || !s.header_selection.has_header_row || s.columns.is_empty() {
            continue;
        }
        let sig = &s.header_signature;
        if !grouped.contains_key(sig) {
            order.push(sig.clone());
        }
        grouped.entry(sig.clone()).or_default().push(s);
    }

    let mut groups = Vec::new();
    for sig in order {
        let Some(members) = grouped.get(&sig) else {
            continue;
        };
        if members.len() < 2 {
            continue;
        }
        let first = members[0];
        let group_id = groups.len() + 1;
        let preview_cols: String = first
            .columns
            .iter()
            .take(3)
            .map(|c| c.display_header.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if first.columns.len() > 3 { ", ..." } else { "" };
        let group_name = format!(
            "Schema #{group_id} ({} sheets, {} cols: {preview_cols}{suffix})",
            members.len(),
            first.columns.len()
        );
        groups.push(PreviewSchemaGroup {
            group_id,
            group_name,
            header_signature: sig,
            column_count: first.columns.len(),
            sheet_keys: members
                .iter()
                .map(|m| (m.workbook_name.clone(), m.sheet_name.clone()))
                .collect(),
            columns: first.columns.clone(),
        });
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xlsx_stream::ParsedCell;

    fn mk_row(excel_row: u64, vals: Vec<(usize, &str, CellType)>) -> ParsedRow {
        let cells = vals
            .into_iter()
            .map(|(col_pos, v, ct)| ParsedCell {
                col_pos,
                value: Some(v.to_string()),
                cell_type: ct,
                formula: None,
                style_idx: None,
            })
            .collect::<Vec<_>>();
        let is_blank = cells.is_empty();
        ParsedRow {
            excel_row,
            cells,
            is_blank,
        }
    }

    #[test]
    fn detects_headers_below_banners_and_preserves_blank_and_duplicate_headers() {
        let rows = vec![
            mk_row(1, vec![(0, "CLIENT AUDIT EXTRACT", CellType::String)]),
            ParsedRow {
                excel_row: 2,
                cells: vec![],
                is_blank: true,
            },
            mk_row(
                3,
                vec![
                    (0, "TRN_DT", CellType::String),
                    // col 1 intentionally blank!
                    (2, "AMOUNT", CellType::String),
                    (3, "AMOUNT", CellType::String),
                ],
            ),
            mk_row(
                4,
                vec![
                    (0, "2025-01-15", CellType::Date),
                    (1, "Note", CellType::String),
                    (2, "100.50", CellType::Number),
                    (3, "0.00", CellType::Number),
                ],
            ),
        ];

        let sel = suggest_header_selection(&rows, &[], 4);
        assert!(sel.has_header_row);
        assert_eq!(sel.header_start_row, Some(3));
        assert_eq!(sel.header_end_row, Some(3));
        assert_eq!(sel.data_start_row, 4);

        let cols = build_columns_for_selection(&rows, &[], Some(4), 4, &sel);
        assert_eq!(cols.len(), 4);
        assert_eq!(cols[0].internal_id, "col_0001");
        assert_eq!(cols[0].original_header.as_deref(), Some("TRN_DT"));
        assert_eq!(cols[1].internal_id, "col_0002");
        assert!(cols[1].is_blank_header);
        assert_eq!(cols[1].display_header, "[Blank]");
        assert_eq!(cols[2].internal_id, "col_0003");
        assert_eq!(cols[2].display_header, "AMOUNT");
        assert!(cols[2].is_duplicate_header);
        assert_eq!(cols[2].duplicate_occurrence, 1);
        assert_eq!(cols[3].internal_id, "col_0004");
        assert_eq!(cols[3].display_header, "AMOUNT");
        assert!(cols[3].is_duplicate_header);
        assert_eq!(cols[3].duplicate_occurrence, 2);
    }

    #[test]
    fn detects_headerless_sheet_and_multi_row_merged_headers() {
        let headerless = vec![
            mk_row(
                1,
                vec![
                    (0, "2025-01-01", CellType::Date),
                    (1, "101000", CellType::Number),
                    (2, "500.25", CellType::Number),
                ],
            ),
            mk_row(
                2,
                vec![
                    (0, "2025-01-02", CellType::Date),
                    (1, "400100", CellType::Number),
                    (2, "250.00", CellType::Number),
                ],
            ),
        ];
        let sel = suggest_header_selection(&headerless, &[], 3);
        assert!(!sel.has_header_row);
        assert_eq!(sel.confidence, HeaderConfidence::HeaderlessSuggested);
        let cols = build_columns_for_selection(&headerless, &[], Some(3), 3, &sel);
        assert_eq!(cols[0].display_header, "A");
        assert_eq!(cols[1].display_header, "B");
        assert_eq!(cols[2].display_header, "C");

        // Multi-row merged header
        let multi_rows = vec![
            mk_row(2, vec![(2, "Local Currency", CellType::String)]),
            mk_row(
                3,
                vec![
                    (0, "TRN_DT", CellType::String),
                    (1, "AC_NO", CellType::String),
                    (2, "DR", CellType::String),
                    (3, "CR", CellType::String),
                ],
            ),
            mk_row(
                4,
                vec![
                    (0, "2025-01-01", CellType::Date),
                    (1, "00100", CellType::String),
                    (2, "100.00", CellType::Number),
                    (3, "0.00", CellType::Number),
                ],
            ),
        ];
        let merges = vec![MergedRegion {
            start_row: 2,
            start_col: 2,
            end_row: 2,
            end_col: 3,
            ref_str: "C2:D2".to_string(),
        }];
        let msel = suggest_header_selection(&multi_rows, &merges, 4);
        assert!(msel.has_header_row);
        assert_eq!(msel.header_start_row, Some(2));
        assert_eq!(msel.header_end_row, Some(3));
        let mcols = build_columns_for_selection(&multi_rows, &merges, Some(4), 4, &msel);
        assert_eq!(mcols[0].display_header, "TRN_DT");
        assert_eq!(mcols[2].display_header, "Local Currency / DR");
        assert_eq!(mcols[3].display_header, "Local Currency / CR");
    }

    #[test]
    fn detects_all_string_data_literals_as_headerless_and_resolves_vertical_header_merges() {
        let string_data = vec![
            mk_row(
                1,
                vec![
                    (0, "2025-01-01", CellType::String),
                    (1, "00100", CellType::String),
                    (2, "$500.25", CellType::String),
                ],
            ),
            mk_row(
                2,
                vec![
                    (0, "2025-01-02", CellType::String),
                    (1, "00200", CellType::String),
                    (2, "$250.00", CellType::String),
                ],
            ),
        ];
        let sel = suggest_header_selection(&string_data, &[], 3);
        assert!(!sel.has_header_row);
        assert_eq!(sel.confidence, HeaderConfidence::HeaderlessSuggested);

        // Vertical merge A2:A3 inside a 2-row header (rows 2..=3) should not duplicate "Account"
        let vert_rows = vec![
            mk_row(2, vec![(0, "Account", CellType::String), (1, "Amounts", CellType::String)]),
            mk_row(3, vec![(1, "DR", CellType::String), (2, "CR", CellType::String)]),
        ];
        let vert_merges = vec![
            MergedRegion {
                start_row: 2,
                start_col: 0,
                end_row: 3,
                end_col: 0,
                ref_str: "A2:A3".to_string(),
            },
            MergedRegion {
                start_row: 2,
                start_col: 1,
                end_row: 2,
                end_col: 2,
                ref_str: "B2:C2".to_string(),
            },
        ];
        let vsel = HeaderSelection {
            has_header_row: true,
            header_start_row: Some(2),
            header_end_row: Some(3),
            data_start_row: 4,
            confidence: HeaderConfidence::High,
            reason: "test".into(),
        };
        let vcols = build_columns_for_selection(&vert_rows, &vert_merges, Some(3), 3, &vsel);
        assert_eq!(vcols[0].display_header, "Account");
        assert_eq!(vcols[1].display_header, "Amounts / DR");
        assert_eq!(vcols[2].display_header, "Amounts / CR");
    }
}
