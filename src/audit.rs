use anyhow::{Context, Result};
use duckdb::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use crate::ingest::format_file_size;
use crate::schema::format_count;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValidationStatus {
    Pass,
    Warning,
    Fail,
}

impl ValidationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warning => "WARNING",
            Self::Fail => "FAIL",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        if s.eq_ignore_ascii_case("PASS") {
            Self::Pass
        } else if s.eq_ignore_ascii_case("WARNING") {
            Self::Warning
        } else {
            Self::Fail
        }
    }
}

/// Sample cell recorded during streaming ingest for source-to-import reconciliation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CellSampleCheck {
    pub excel_row: u64,
    pub col_pos: usize,
    pub expected_value: Option<String>,
    pub expected_type_char: char,
    pub expected_formula: Option<String>,
}

/// Source metrics gathered while streaming a worksheet into storage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SheetReconcileInput {
    pub sheet_id: i64,
    pub workbook_name: String,
    #[serde(default)]
    pub workbook_path: Option<PathBuf>,
    pub sheet_name: String,
    pub sheet_index: usize,
    pub raw_table_name: String,
    pub declared_dimension: Option<String>,
    pub observed_dimension: Option<String>,
    pub original_row_count: u64,
    pub data_row_count: u64,
    pub original_col_count: usize,
    pub original_non_empty_cells: u64,
    pub original_string_cells: u64,
    pub original_number_cells: u64,
    pub original_date_cells: u64,
    pub original_bool_cells: u64,
    pub original_error_cells: u64,
    pub original_formula_cells: u64,
    pub col_internal_ids: Vec<String>,
    pub sample_checks: Vec<CellSampleCheck>,
    pub unsupported_features: Vec<String>,
    pub conversion_warnings: Vec<String>,
    pub import_error: Option<String>,
    pub reused_cached_shard: bool,
}

/// Independent audit reconciliation record persisted in `_rustd_audit_sheets` and displayed in UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SheetAuditRecord {
    pub sheet_id: i64,
    pub workbook_name: String,
    #[serde(default)]
    pub workbook_path: Option<PathBuf>,
    pub sheet_name: String,
    pub sheet_index: usize,
    pub declared_dimension: Option<String>,
    pub observed_dimension: Option<String>,
    pub original_row_count: u64,
    pub imported_row_count: u64,
    pub data_row_count: u64,
    pub original_col_count: usize,
    pub imported_col_count: usize,
    pub original_non_empty_cells: u64,
    pub imported_non_empty_cells: u64,
    pub original_formula_cells: u64,
    pub imported_formula_cells: u64,
    pub error_cell_count: u64,
    pub cells_verified: usize,
    pub mismatches: Vec<String>,
    pub unsupported_features: Vec<String>,
    pub conversion_warnings: Vec<String>,
    pub import_error: Option<String>,
    pub reused_cached_shard: bool,
    pub validation_status: ValidationStatus,
}

/// Summary of an optional combined view emitted in the final audit report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditSchemaGroupSummary {
    pub group_id: i64,
    pub group_name: String,
    pub view_name: String,
    pub sheet_count: usize,
    pub column_count: usize,
}

/// Complete audit report produced after every import run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportAuditReport {
    pub overall_status: ValidationStatus,
    pub cancelled: bool,
    pub fatal_error: Option<String>,
    pub total_workbooks: usize,
    pub total_sheets: usize,
    pub passed_sheets: usize,
    pub warning_sheets: usize,
    pub failed_sheets: usize,
    pub total_rows: u64,
    pub total_data_rows: u64,
    pub total_non_empty_cells: u64,
    pub total_formula_cells: u64,
    pub total_error_cells: u64,
    pub reused_shards: usize,
    pub elapsed_secs: f64,
    pub rows_per_sec: f64,
    pub peak_rss_bytes: Option<u64>,
    pub output_path: PathBuf,
    pub output_bytes: u64,
    pub output_format: String,
    pub sharded_parquet_dir: Option<PathBuf>,
    pub log_path: PathBuf,
    pub sheets: Vec<SheetAuditRecord>,
    pub schema_groups: Vec<AuditSchemaGroupSummary>,
}

impl ImportAuditReport {
    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        out.push_str("=== RUSTD LOSSLESS IMPORT & AUDIT RECONCILIATION REPORT ===\n");
        out.push_str(&format!(
            "Overall Status: {} | Cancelled: {} | Workbooks: {} | Sheets: {} (PASS={}, WARN={}, FAIL={})\n",
            self.overall_status.as_str(),
            self.cancelled,
            self.total_workbooks,
            self.total_sheets,
            self.passed_sheets,
            self.warning_sheets,
            self.failed_sheets
        ));
        out.push_str(&format!(
            "Total Rows (Raw): {} | Data Rows: {} | Populated Cells: {} | Formulas: {} | Excel Error Cells: {}\n",
            format_count(self.total_rows as i64),
            format_count(self.total_data_rows as i64),
            format_count(self.total_non_empty_cells as i64),
            format_count(self.total_formula_cells as i64),
            format_count(self.total_error_cells as i64),
        ));
        let rss_str = self
            .peak_rss_bytes
            .map(format_file_size)
            .unwrap_or_else(|| "N/A".to_string());
        out.push_str(&format!(
            "Elapsed: {:.2}s | Throughput: {:.0} rows/s | Peak RSS: {} | Reused Shards: {}\n",
            self.elapsed_secs, self.rows_per_sec, rss_str, self.reused_shards
        ));
        out.push_str(&format!(
            "Output ({}): {} ({})\nLog: {}\n",
            self.output_format,
            self.output_path.display(),
            format_file_size(self.output_bytes),
            self.log_path.display()
        ));
        if let Some(err) = &self.fatal_error {
            out.push_str(&format!("FATAL ERROR: {err}\n"));
        }
        if !self.schema_groups.is_empty() {
            out.push_str("\nOptional Combined Matching Schema Views:\n");
            for g in &self.schema_groups {
                out.push_str(&format!(
                    "  - {} -> {} ({} sheets, {} cols)\n",
                    g.group_name, g.view_name, g.sheet_count, g.column_count
                ));
            }
        }
        out.push_str("\nPer-Worksheet Reconciliation:\n");
        for s in &self.sheets {
            let dim = s
                .observed_dimension
                .as_deref()
                .or(s.declared_dimension.as_deref())
                .unwrap_or("-");
            let cache_tag = if s.reused_cached_shard {
                " [RESUMED]"
            } else {
                ""
            };
            out.push_str(&format!(
                "  - [{}] {} :: {}{} | dim {} | rows {}/{} | cols {}/{} | cells {}/{} | formulas {}/{} | verified {}\n",
                s.validation_status.as_str(),
                s.workbook_name,
                s.sheet_name,
                cache_tag,
                dim,
                format_count(s.imported_row_count as i64),
                format_count(s.original_row_count as i64),
                s.imported_col_count,
                s.original_col_count,
                format_count(s.imported_non_empty_cells as i64),
                format_count(s.original_non_empty_cells as i64),
                s.imported_formula_cells,
                s.original_formula_cells,
                s.cells_verified,
            ));
            if !s.unsupported_features.is_empty() {
                out.push_str(&format!(
                    "      Unsupported features: {}\n",
                    s.unsupported_features.join(", ")
                ));
            }
            if !s.conversion_warnings.is_empty() {
                out.push_str(&format!(
                    "      Warnings: {}\n",
                    s.conversion_warnings.join("; ")
                ));
            }
            if let Some(err) = &s.import_error {
                out.push_str(&format!("      Import error: {err}\n"));
            }
            for m in &s.mismatches {
                out.push_str(&format!("      MISMATCH: {m}\n"));
            }
        }
        out
    }

    pub fn to_json_pretty(&self) -> Result<String> {
        serde_json::to_string_pretty(self).context("serializing audit report JSON")
    }
}

/// Independently reconciles a single imported worksheet inside DuckDB against source counters and samples.
pub fn reconcile_sheet(conn: &Connection, input: &SheetReconcileInput) -> Result<SheetAuditRecord> {
    if let Some(err) = &input.import_error {
        return Ok(SheetAuditRecord {
            sheet_id: input.sheet_id,
            workbook_name: input.workbook_name.clone(),
            workbook_path: input.workbook_path.clone(),
            sheet_name: input.sheet_name.clone(),
            sheet_index: input.sheet_index,
            declared_dimension: input.declared_dimension.clone(),
            observed_dimension: input.observed_dimension.clone(),
            original_row_count: input.original_row_count,
            imported_row_count: 0,
            data_row_count: input.data_row_count,
            original_col_count: input.original_col_count,
            imported_col_count: 0,
            original_non_empty_cells: input.original_non_empty_cells,
            imported_non_empty_cells: 0,
            original_formula_cells: input.original_formula_cells,
            imported_formula_cells: 0,
            error_cell_count: input.original_error_cells,
            cells_verified: 0,
            mismatches: vec![format!("Import failed: {err}")],
            unsupported_features: input.unsupported_features.clone(),
            conversion_warnings: input.conversion_warnings.clone(),
            import_error: Some(err.clone()),
            reused_cached_shard: input.reused_cached_shard,
            validation_status: ValidationStatus::Fail,
        });
    }

    let mut mismatches = Vec::new();
    let table_ident = format!("\"{}\"", input.raw_table_name.replace('"', "\"\""));

    // 1. Imported row count
    let imported_row_count: u64 = match conn.query_row(
        &format!("SELECT COUNT(*)::BIGINT FROM {table_ident}"),
        [],
        |r| r.get::<_, i64>(0),
    ) {
        Ok(cnt) => cnt.max(0) as u64,
        Err(e) => {
            mismatches.push(format!("Failed to count rows in {table_ident}: {e}"));
            0
        }
    };
    if imported_row_count != input.original_row_count {
        mismatches.push(format!(
            "Row count mismatch: source={} vs imported={}",
            input.original_row_count, imported_row_count
        ));
    }

    // 2. Imported column count via DESCRIBE
    let mut imported_col_names = Vec::new();
    match conn.prepare(&format!("DESCRIBE {table_ident}")) {
        Ok(mut stmt) => match stmt.query([]) {
            Ok(mut rows) => {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(col_name) = r.get::<_, String>(0) {
                        if col_name.starts_with("col_") {
                            imported_col_names.push(col_name);
                        }
                    }
                }
            }
            Err(e) => mismatches.push(format!("Failed to describe {table_ident}: {e}")),
        },
        Err(e) => mismatches.push(format!("Failed to prepare DESCRIBE {table_ident}: {e}")),
    }
    let imported_col_count = imported_col_names.len();
    if imported_col_count != input.original_col_count {
        mismatches.push(format!(
            "Column count mismatch: source={} vs imported={}",
            input.original_col_count, imported_col_count
        ));
    }

    // 3. Imported non-empty cell count (summed across all `col_XXXX` columns)
    let imported_non_empty_cells = if imported_col_names.is_empty() {
        0u64
    } else {
        let mut total = 0u64;
        for chunk in imported_col_names.chunks(80) {
            let expr = chunk
                .iter()
                .map(|c| {
                    let esc = c.replace('"', "\"\"");
                    format!("CASE WHEN \"{esc}\" IS NOT NULL THEN 1 ELSE 0 END")
                })
                .collect::<Vec<_>>()
                .join(" + ");
            let sql = format!("SELECT COALESCE(SUM({expr}), 0)::BIGINT FROM {table_ident}");
            match conn.query_row(&sql, [], |r| r.get::<_, i64>(0)) {
                Ok(part) => total += part.max(0) as u64,
                Err(e) => mismatches.push(format!(
                    "Failed to count non-empty cells in {table_ident}: {e}"
                )),
            }
        }
        total
    };
    if imported_non_empty_cells != input.original_non_empty_cells {
        mismatches.push(format!(
            "Non-empty cell count mismatch: source={} vs imported={}",
            input.original_non_empty_cells, imported_non_empty_cells
        ));
    }

    // 4. Per-type counts from `_cell_types`
    if imported_row_count > 0 {
        let type_sql = format!(
            "SELECT \
               COALESCE(SUM(length(_cell_types) - length(replace(lower(_cell_types), 's', ''))), 0)::BIGINT, \
               COALESCE(SUM(length(_cell_types) - length(replace(lower(_cell_types), 'n', ''))), 0)::BIGINT, \
               COALESCE(SUM(length(_cell_types) - length(replace(lower(_cell_types), 'd', ''))), 0)::BIGINT, \
               COALESCE(SUM(length(_cell_types) - length(replace(lower(_cell_types), 'b', ''))), 0)::BIGINT, \
               COALESCE(SUM(length(_cell_types) - length(replace(lower(_cell_types), 'e', ''))), 0)::BIGINT \
             FROM {table_ident}"
        );
        match conn.query_row(&type_sql, [], |r| {
            Ok((
                r.get::<_, i64>(0)?.max(0) as u64,
                r.get::<_, i64>(1)?.max(0) as u64,
                r.get::<_, i64>(2)?.max(0) as u64,
                r.get::<_, i64>(3)?.max(0) as u64,
                r.get::<_, i64>(4)?.max(0) as u64,
            ))
        }) {
            Ok((s_cnt, n_cnt, d_cnt, b_cnt, e_cnt)) => {
                if s_cnt != input.original_string_cells {
                    mismatches.push(format!(
                        "String cell count mismatch: source={} vs imported={}",
                        input.original_string_cells, s_cnt
                    ));
                }
                if n_cnt != input.original_number_cells {
                    mismatches.push(format!(
                        "Number cell count mismatch: source={} vs imported={}",
                        input.original_number_cells, n_cnt
                    ));
                }
                if d_cnt != input.original_date_cells {
                    mismatches.push(format!(
                        "Date cell count mismatch: source={} vs imported={}",
                        input.original_date_cells, d_cnt
                    ));
                }
                if b_cnt != input.original_bool_cells {
                    mismatches.push(format!(
                        "Boolean cell count mismatch: source={} vs imported={}",
                        input.original_bool_cells, b_cnt
                    ));
                }
                if e_cnt != input.original_error_cells {
                    mismatches.push(format!(
                        "Excel error cell count mismatch: source={} vs imported={}",
                        input.original_error_cells, e_cnt
                    ));
                }
            }
            Err(e) => mismatches.push(format!("Failed to reconcile _cell_types in {table_ident}: {e}")),
        }
    }

    // 5. Formula count reconciliation
    let imported_formula_cells: u64 = match conn.query_row(
        "SELECT COUNT(*)::BIGINT FROM _rustd_formulas WHERE sheet_id = ?",
        params![input.sheet_id],
        |r| r.get::<_, i64>(0),
    ) {
        Ok(cnt) => cnt.max(0) as u64,
        Err(e) => {
            mismatches.push(format!("Failed to count formulas for sheet {}: {e}", input.sheet_id));
            0
        }
    };
    if imported_formula_cells != input.original_formula_cells {
        mismatches.push(format!(
            "Formula count mismatch: source={} vs imported={}",
            input.original_formula_cells, imported_formula_cells
        ));
    }

    // 6. Spot-check (or 100% check) exact cell value, type code, and formula expression recovery
    let cells_verified = verify_sample_cells(conn, &table_ident, input, &mut mismatches)?;

    let validation_status = if !mismatches.is_empty() {
        ValidationStatus::Fail
    } else if !input.unsupported_features.is_empty() || !input.conversion_warnings.is_empty() {
        ValidationStatus::Warning
    } else {
        ValidationStatus::Pass
    };

    Ok(SheetAuditRecord {
        sheet_id: input.sheet_id,
        workbook_name: input.workbook_name.clone(),
        workbook_path: input.workbook_path.clone(),
        sheet_name: input.sheet_name.clone(),
        sheet_index: input.sheet_index,
        declared_dimension: input.declared_dimension.clone(),
        observed_dimension: input.observed_dimension.clone(),
        original_row_count: input.original_row_count,
        imported_row_count,
        data_row_count: input.data_row_count,
        original_col_count: input.original_col_count,
        imported_col_count,
        original_non_empty_cells: input.original_non_empty_cells,
        imported_non_empty_cells,
        original_formula_cells: input.original_formula_cells,
        imported_formula_cells,
        error_cell_count: input.original_error_cells,
        cells_verified,
        mismatches,
        unsupported_features: input.unsupported_features.clone(),
        conversion_warnings: input.conversion_warnings.clone(),
        import_error: None,
        reused_cached_shard: input.reused_cached_shard,
        validation_status,
    })
}

fn verify_sample_cells(
    conn: &Connection,
    table_ident: &str,
    input: &SheetReconcileInput,
    mismatches: &mut Vec<String>,
) -> Result<usize> {
    if input.sample_checks.is_empty() || input.col_internal_ids.is_empty() {
        return Ok(0);
    }

    // Group sample checks by `excel_row` and fetch only needed rows & columns.
    let mut by_row: HashMap<u64, Vec<&CellSampleCheck>> = HashMap::new();
    let mut needed_cols_set = BTreeSet::<usize>::new();
    for chk in &input.sample_checks {
        by_row.entry(chk.excel_row).or_default().push(chk);
        if chk.col_pos < input.col_internal_ids.len() {
            needed_cols_set.insert(chk.col_pos);
        } else {
            mismatches.push(format!(
                "Sample check row {} col {} exceeds imported column count {}",
                chk.excel_row,
                chk.col_pos,
                input.col_internal_ids.len()
            ));
        }
    }

    if needed_cols_set.is_empty() {
        return Ok(0);
    }

    let needed_cols: Vec<usize> = needed_cols_set.into_iter().collect();
    let col_pos_to_select_idx: HashMap<usize, usize> = needed_cols
        .iter()
        .enumerate()
        .map(|(i, &cp)| (cp, i + 2))
        .collect();
    let select_cols_sql = needed_cols
        .iter()
        .map(|&cp| {
            let esc = input.col_internal_ids[cp].replace('"', "\"\"");
            format!("\"{esc}\"")
        })
        .collect::<Vec<_>>()
        .join(", ");

    // Load formulas for this sheet into map if any sample expects a formula
    let mut formula_map: HashMap<(u64, usize), String> = HashMap::new();
    if input
        .sample_checks
        .iter()
        .any(|c| c.expected_formula.is_some())
    {
        let mut fstmt = conn.prepare(
            "SELECT excel_row, col_pos, formula_expr FROM _rustd_formulas WHERE sheet_id = ?",
        )?;
        let mut frows = fstmt.query(params![input.sheet_id])?;
        while let Some(r) = frows.next()? {
            let er: i64 = r.get(0)?;
            let cp: i64 = r.get(1)?;
            let expr: String = r.get(2)?;
            if er >= 1 && cp >= 0 {
                formula_map.insert((er as u64, cp as usize), expr);
            }
        }
    }

    let unique_rows: Vec<u64> = by_row.keys().copied().collect();
    let mut verified = 0usize;

    for row_chunk in unique_rows.chunks(200) {
        let in_list = row_chunk
            .iter()
            .map(|r| r.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT _excel_row, _cell_types, {select_cols_sql} FROM {table_ident} WHERE _excel_row IN ({in_list})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows_iter = stmt.query([])?;
        let mut seen_in_chunk = HashMap::<u64, (String, Vec<Option<String>>)>::new();
        while let Some(r) = rows_iter.next()? {
            let er = r.get::<_, i64>(0)? as u64;
            let ctypes: String = r.get(1)?;
            let mut vals = Vec::with_capacity(needed_cols.len());
            for i in 0..needed_cols.len() {
                vals.push(r.get::<_, Option<String>>(i + 2)?);
            }
            seen_in_chunk.insert(er, (ctypes, vals));
        }

        for &er in row_chunk {
            let Some(checks) = by_row.get(&er) else {
                continue;
            };
            let Some((ctypes, vals)) = seen_in_chunk.get(&er) else {
                mismatches.push(format!("Sample row {er} missing in {table_ident}"));
                continue;
            };
            for chk in checks {
                let Some(&val_offset) = col_pos_to_select_idx.get(&chk.col_pos) else {
                    continue;
                };
                let actual_val = vals[val_offset - 2].as_deref();
                let expected_val = chk.expected_value.as_deref();
                if actual_val != expected_val {
                    if mismatches.len() < 25 {
                        mismatches.push(format!(
                            "Value mismatch at row {} col {}: expected {:?}, got {:?}",
                            er,
                            chk.col_pos + 1,
                            expected_val,
                            actual_val
                        ));
                    }
                    continue;
                }
                let actual_type = ctypes
                    .as_bytes()
                    .get(chk.col_pos)
                    .map(|&b| b as char)
                    .unwrap_or('.');
                if actual_type != chk.expected_type_char {
                    if mismatches.len() < 25 {
                        mismatches.push(format!(
                            "Cell type mismatch at row {} col {}: expected '{}', got '{}'",
                            er,
                            chk.col_pos + 1,
                            chk.expected_type_char,
                            actual_type
                        ));
                    }
                    continue;
                }
                if let Some(exp_f) = &chk.expected_formula {
                    let act_f = formula_map.get(&(er, chk.col_pos));
                    if act_f != Some(exp_f) {
                        if mismatches.len() < 25 {
                            mismatches.push(format!(
                                "Formula mismatch at row {} col {}: expected {:?}, got {:?}",
                                er,
                                chk.col_pos + 1,
                                exp_f,
                                act_f
                            ));
                        }
                        continue;
                    }
                }
                verified += 1;
            }
        }
    }

    Ok(verified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconcile_sheet_fails_loudly_when_target_table_is_missing() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE _rustd_formulas (sheet_id BIGINT, excel_row BIGINT, col_pos BIGINT, formula_expr VARCHAR, formula_kind VARCHAR, cached_value VARCHAR, cached_type VARCHAR);",
        )
        .unwrap();
        let input = SheetReconcileInput {
            sheet_id: 1,
            workbook_name: "wb.xlsx".into(),
            workbook_path: None,
            sheet_name: "Empty".into(),
            sheet_index: 0,
            raw_table_name: "missing_raw_sheet".into(),
            declared_dimension: None,
            observed_dimension: None,
            original_row_count: 0,
            data_row_count: 0,
            original_col_count: 0,
            original_non_empty_cells: 0,
            original_string_cells: 0,
            original_number_cells: 0,
            original_date_cells: 0,
            original_bool_cells: 0,
            original_error_cells: 0,
            original_formula_cells: 0,
            col_internal_ids: Vec::new(),
            sample_checks: Vec::new(),
            unsupported_features: Vec::new(),
            conversion_warnings: Vec::new(),
            import_error: None,
            reused_cached_shard: false,
        };
        let rec = reconcile_sheet(&conn, &input).unwrap();
        assert_eq!(rec.validation_status, ValidationStatus::Fail);
        assert!(!rec.mismatches.is_empty());
    }
}
