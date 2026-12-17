use anyhow::{bail, Context, Result};
use duckdb::{params, types::Value as DuckValue, Connection, ToSql};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::audit::{
    AuditSchemaGroupSummary, ImportAuditReport, SheetAuditRecord, ValidationStatus,
};
use crate::grid_selection::{CellRange, SelectionStats};
use crate::ingest::{
    create_optional_gl_view_if_mapped, default_sharded_dir_for, derive_log_path,
    duckdb_path_literal, ensure_parquet_extension_ready,
};
use crate::schema::{
    ActiveDatasetTarget, CanonicalCol, CellInspectorInfo, ColumnKind, DatasetCatalog,
    DynamicColumn, GridRow, SchemaGroupEntry, SheetCatalogEntry, WorkbookCatalogEntry,
};
use crate::xlsx_stream::{index_to_excel_col, CellType};

/// Excel-style per-column filter keyed by stable `internal_id` (`col_0001`, etc.).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnFilter {
    pub text_contains: String,
    pub selected_values: Option<Vec<String>>,
    pub include_blanks: bool,
    pub min_val: String,
    pub max_val: String,
    pub non_zero_only: bool,
    /// Optional filter on `_cell_types` character (`'s'`, `'n'`, `'d'`, `'b'`, `'e'`).
    pub cell_type_filter: Option<char>,
}

impl ColumnFilter {
    pub fn is_empty(&self) -> bool {
        self.text_contains.trim().is_empty()
            && self.selected_values.is_none()
            && self.min_val.trim().is_empty()
            && self.max_val.trim().is_empty()
            && !self.non_zero_only
            && self.cell_type_filter.is_none()
    }

    pub fn summary_badge(&self) -> String {
        let mut parts = Vec::new();
        if !self.text_contains.trim().is_empty() {
            parts.push(format!("~{}", self.text_contains.trim()));
        }
        if let Some(vals) = &self.selected_values {
            let total = vals.len() + usize::from(self.include_blanks);
            if total == 1 {
                if self.include_blanks && vals.is_empty() {
                    parts.push("(Blanks)".to_string());
                } else if let Some(v) = vals.first() {
                    parts.push(v.clone());
                }
            } else {
                parts.push(format!("{total} values"));
            }
        }
        if !self.min_val.trim().is_empty() {
            parts.push(format!(">={}", self.min_val.trim()));
        }
        if !self.max_val.trim().is_empty() {
            parts.push(format!("<={}", self.max_val.trim()));
        }
        if self.non_zero_only {
            parts.push("!=0".to_string());
        }
        if let Some(ct) = self.cell_type_filter {
            parts.push(format!("type:{ct}"));
        }
        parts.join(", ")
    }
}

/// Filter parameters applied to DuckDB queries in the Grid View.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GridFilter {
    pub quick_search: String,
    /// Empty = search all columns; non-empty = search ONLY these `internal_id` columns.
    pub search_columns: Vec<String>,
    pub columns: HashMap<String, ColumnFilter>,
}

impl GridFilter {
    pub fn is_empty(&self) -> bool {
        self.quick_search.trim().is_empty() && self.columns.values().all(ColumnFilter::is_empty)
    }

    pub fn has_column_filter(&self, col_id: &str) -> bool {
        self.columns.get(col_id).is_some_and(|cf| !cf.is_empty())
    }

    pub fn clear_column(&mut self, col_id: &str) {
        self.columns.remove(col_id);
    }

    pub fn without_column(&self, col_id: &str) -> Self {
        let mut cloned = self.clone();
        cloned.columns.remove(col_id);
        cloned
    }
}

/// Active sort column (`internal_id` or `_excel_row` / `_row_id`) and direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortSpec {
    pub col_id: String,
    pub ascending: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManualTotalsRequest {
    pub sum_cols: Vec<String>,
    pub net_pair: Option<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct ColumnSumStat {
    pub col_id: String,
    pub sum: f64,
    pub numeric_count: i64,
    pub non_empty_count: i64,
    pub skipped_non_numeric: i64,
}

#[derive(Debug, Clone)]
pub struct NetTotalStat {
    pub col_a: String,
    pub col_b: String,
    pub sum_a: f64,
    pub sum_b: f64,
    pub net: f64,
    pub skipped_a: i64,
    pub skipped_b: i64,
}

#[derive(Debug, Clone, Default)]
pub struct SummaryStats {
    pub row_count: i64,
    pub column_sums: Vec<ColumnSumStat>,
    pub net_total: Option<NetTotalStat>,
}

#[derive(Debug, Clone)]
pub struct SummaryResult {
    pub stats: SummaryStats,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone)]
pub struct SliceResult {
    pub col_slice_start: usize,
    pub rows: Vec<GridRow>,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone)]
pub struct DistinctValueItem {
    pub value: Option<String>,
    pub count: i64,
}

#[derive(Debug, Clone)]
pub struct SqlAnalysisResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub truncated: bool,
    pub elapsed_ms: f64,
}

/// Opens a `.duckdb` or `.parquet` file and loads its dynamic `DatasetCatalog`.
pub fn open_dataset_connection(path: &Path) -> Result<(Connection, DatasetCatalog)> {
    if !path.is_file() {
        bail!("Dataset file not found: {}", path.display());
    }
    let is_parquet = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("parquet"));

    if is_parquet {
        ensure_parquet_extension_ready()?;
        let conn = Connection::open_in_memory().context("opening in-memory DuckDB for Parquet")?;
        let escaped = duckdb_path_literal(path);
        conn.execute_batch(&format!(
            "CREATE VIEW external_parquet AS SELECT * FROM read_parquet('{escaped}', union_by_name=true);"
        ))
        .with_context(|| format!("mounting Parquet file {}", path.display()))?;
        let catalog = synthesize_external_catalog(&conn, vec!["external_parquet".to_string()])?;
        return Ok((conn, catalog));
    }

    let conn = Connection::open(path)
        .with_context(|| format!("opening DuckDB database {}", path.display()))?;

    let has_v3_catalog: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = 'main' AND table_name IN ('_rustd_meta', '_rustd_sheets', '_rustd_columns')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        >= 3;

    if has_v3_catalog {
        let catalog = load_v3_catalog(&conn)?;
        if catalog.output_format == "sharded_parquet" {
            ensure_parquet_extension_ready()?;
        }
        Ok((conn, catalog))
    } else {
        let mut table_names = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT table_name FROM information_schema.tables WHERE table_schema = 'main' ORDER BY table_name",
        )?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            table_names.push(r.get::<_, String>(0)?);
        }
        if table_names.is_empty() {
            bail!(
                "DuckDB file {} contains no readable tables or views",
                path.display()
            );
        }
        let catalog = synthesize_external_catalog(&conn, table_names)?;
        Ok((conn, catalog))
    }
}

fn load_v3_catalog(conn: &Connection) -> Result<DatasetCatalog> {
    let mut meta = HashMap::<String, String>::new();
    {
        let mut stmt = conn.prepare("SELECT key, value FROM _rustd_meta")?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            let k: String = r.get(0)?;
            let v: Option<String> = r.get(1)?;
            if let Some(val) = v {
                meta.insert(k, val);
            }
        }
    }

    let mut workbooks = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT workbook_id, filename, file_path, file_size, date_system, sheet_count FROM _rustd_workbooks ORDER BY workbook_id",
        )?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            workbooks.push(WorkbookCatalogEntry {
                workbook_id: r.get(0)?,
                filename: r.get(1)?,
                file_path: r.get(2)?,
                file_size: r.get::<_, i64>(3)?.max(0) as u64,
                date_system: r.get(4)?,
                sheet_count: r.get::<_, i64>(5)?.max(0) as usize,
            });
        }
    }

    let mut cols_by_sheet: HashMap<i64, Vec<DynamicColumn>> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT sheet_id, col_pos, excel_letter, internal_id, original_header, display_header, \
                    multi_header_json, is_blank_header, is_duplicate_header, duplicate_occurrence, \
                    inferred_kind, dominant_num_fmt, non_empty_count, numeric_count, optional_gl_role \
             FROM _rustd_columns ORDER BY sheet_id, col_pos",
        )?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            let sid: i64 = r.get(0)?;
            let multi_json: String = r.get(6)?;
            let multi_header_parts: Vec<String> =
                serde_json::from_str(&multi_json).unwrap_or_default();
            let inferred_str: String = r.get(10)?;
            let role_opt: Option<String> = r.get(14)?;
            cols_by_sheet.entry(sid).or_default().push(DynamicColumn {
                col_pos: r.get::<_, i64>(1)?.max(0) as usize,
                excel_letter: r.get(2)?,
                internal_id: r.get(3)?,
                original_header: r.get(4)?,
                display_header: r.get(5)?,
                multi_header_parts,
                is_blank_header: r.get(7)?,
                is_duplicate_header: r.get(8)?,
                duplicate_occurrence: r.get::<_, i64>(9)?.max(0) as usize,
                inferred_kind: ColumnKind::from_storage_str(&inferred_str),
                dominant_num_fmt: r.get(11)?,
                non_empty_count: r.get::<_, i64>(12)?.max(0) as u64,
                numeric_count: r.get::<_, i64>(13)?.max(0) as u64,
                optional_gl_role: role_opt.as_deref().and_then(CanonicalCol::from_sql_name),
            });
        }
    }

    let mut sheets = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT sheet_id, workbook_id, workbook_name, sheet_name, sheet_index, sheet_state, \
                    has_header_row, header_start_row, header_end_row, data_start_row, \
                    raw_table_name, data_view_name, gl_view_name, parquet_glob, declared_dimension, \
                    observed_rows, data_rows, column_count, non_empty_cell_count, validation_status, \
                    unsupported_features_json, header_signature, import_error \
             FROM _rustd_sheets ORDER BY sheet_id",
        )?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            let sheet_id: i64 = r.get(0)?;
            let unsup_json: String = r.get(20)?;
            let unsupported_features: Vec<String> =
                serde_json::from_str(&unsup_json).unwrap_or_default();
            let columns = cols_by_sheet.remove(&sheet_id).unwrap_or_default();
            sheets.push(SheetCatalogEntry {
                sheet_id,
                workbook_id: r.get(1)?,
                workbook_name: r.get(2)?,
                sheet_name: r.get(3)?,
                sheet_index: r.get::<_, i64>(4)?.max(0) as usize,
                sheet_state: r.get(5)?,
                has_header_row: r.get(6)?,
                header_start_row: r.get::<_, Option<i64>>(7)?.map(|v| v.max(1) as u64),
                header_end_row: r.get::<_, Option<i64>>(8)?.map(|v| v.max(1) as u64),
                data_start_row: r.get::<_, i64>(9)?.max(1) as u64,
                raw_table_name: r.get(10)?,
                data_view_name: r.get(11)?,
                gl_view_name: r.get(12)?,
                parquet_glob: r.get(13)?,
                declared_dimension: r.get(14)?,
                observed_rows: r.get::<_, i64>(15)?.max(0) as u64,
                data_rows: r.get::<_, i64>(16)?.max(0) as u64,
                column_count: r.get::<_, i64>(17)?.max(0) as usize,
                non_empty_cell_count: r.get::<_, i64>(18)?.max(0) as u64,
                validation_status: r.get(19)?,
                unsupported_features,
                header_signature: r.get(21)?,
                import_error: r.get(22)?,
                columns,
            });
        }
    }

    let mut schema_groups = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT group_id, group_name, header_signature, sheet_ids_json, sheet_count, column_count, view_name \
             FROM _rustd_schema_groups ORDER BY group_id",
        )?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            let group_id: i64 = r.get(0)?;
            let ids_json: String = r.get(3)?;
            let sheet_ids: Vec<i64> = serde_json::from_str(&ids_json).unwrap_or_default();
            let first_cols = sheet_ids
                .first()
                .and_then(|sid| sheets.iter().find(|s| s.sheet_id == *sid))
                .map(|s| s.columns.clone())
                .unwrap_or_default();
            schema_groups.push(SchemaGroupEntry {
                group_id,
                group_name: r.get(1)?,
                header_signature: r.get(2)?,
                sheet_ids,
                sheet_count: r.get::<_, i64>(4)?.max(0) as usize,
                column_count: r.get::<_, i64>(5)?.max(0) as usize,
                view_name: r.get(6)?,
                columns: first_cols,
            });
        }
    }

    Ok(DatasetCatalog {
        import_status: meta
            .get("import_status")
            .cloned()
            .unwrap_or_else(|| "UNKNOWN".to_string()),
        output_format: meta
            .get("output_format")
            .cloned()
            .unwrap_or_else(|| "duckdb".to_string()),
        is_legacy_or_external: false,
        workbooks,
        sheets,
        schema_groups,
        external_tables: Vec::new(),
    })
}

fn synthesize_external_catalog(conn: &Connection, tables: Vec<String>) -> Result<DatasetCatalog> {
    let mut sheets = Vec::new();
    for (idx, tbl) in tables.iter().enumerate() {
        let escaped = tbl.replace('"', "\"\"");
        let mut cols = Vec::new();
        let mut stmt = conn.prepare(&format!("DESCRIBE \"{escaped}\""))?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            let name: String = r.get(0)?;
            let dtype: String = r.get(1)?;
            let pos = cols.len();
            let kind = if dtype.contains("INT")
                || dtype.contains("DOUBLE")
                || dtype.contains("FLOAT")
                || dtype.contains("DECIMAL")
                || dtype.contains("REAL")
                || dtype.contains("NUMERIC")
            {
                ColumnKind::Number
            } else if dtype.contains("DATE") || dtype.contains("TIMESTAMP") {
                ColumnKind::Date
            } else if dtype.contains("BOOL") {
                ColumnKind::Boolean
            } else {
                ColumnKind::Text
            };
            cols.push(DynamicColumn {
                col_pos: pos,
                excel_letter: index_to_excel_col(pos),
                internal_id: name.clone(),
                original_header: Some(name.clone()),
                display_header: name,
                multi_header_parts: Vec::new(),
                is_blank_header: false,
                is_duplicate_header: false,
                duplicate_occurrence: 0,
                inferred_kind: kind,
                dominant_num_fmt: None,
                non_empty_count: 0,
                numeric_count: 0,
                optional_gl_role: None,
            });
        }
        let row_cnt: i64 = conn
            .query_row(
                &format!("SELECT COUNT(*)::BIGINT FROM \"{escaped}\""),
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let sheet_id = (idx as i64) + 1;
        sheets.push(SheetCatalogEntry {
            sheet_id,
            workbook_id: 1,
            workbook_name: "(External)".to_string(),
            sheet_name: tbl.clone(),
            sheet_index: idx,
            sheet_state: "visible".to_string(),
            has_header_row: true,
            header_start_row: None,
            header_end_row: None,
            data_start_row: 1,
            raw_table_name: tbl.clone(),
            data_view_name: tbl.clone(),
            gl_view_name: None,
            parquet_glob: None,
            declared_dimension: None,
            observed_rows: row_cnt.max(0) as u64,
            data_rows: row_cnt.max(0) as u64,
            column_count: cols.len(),
            non_empty_cell_count: 0,
            validation_status: "EXTERNAL".to_string(),
            unsupported_features: Vec::new(),
            header_signature: String::new(),
            import_error: None,
            columns: cols,
        });
    }

    Ok(DatasetCatalog {
        import_status: "EXTERNAL".to_string(),
        output_format: "external".to_string(),
        is_legacy_or_external: true,
        workbooks: Vec::new(),
        sheets,
        schema_groups: Vec::new(),
        external_tables: tables,
    })
}

pub fn resolve_target_relation(
    catalog: &DatasetCatalog,
    target: &ActiveDatasetTarget,
) -> Result<(String, Vec<DynamicColumn>, bool, bool)> {
    match target {
        ActiveDatasetTarget::Sheet { sheet_id, raw_mode } => {
            let s = catalog
                .find_sheet(*sheet_id)
                .ok_or_else(|| anyhow::anyhow!("Sheet id {sheet_id} not found in catalog"))?;
            let rel = if *raw_mode {
                s.raw_table_name.clone()
            } else {
                s.data_view_name.clone()
            };
            Ok((rel, s.columns.clone(), false, catalog.is_legacy_or_external))
        }
        ActiveDatasetTarget::CombinedGroup { group_id } => {
            let g = catalog
                .find_group(*group_id)
                .ok_or_else(|| anyhow::anyhow!("Combined group {group_id} not found"))?;
            Ok((
                g.view_name.clone(),
                g.columns.clone(),
                true,
                catalog.is_legacy_or_external,
            ))
        }
        ActiveDatasetTarget::ExternalTable { table_name } => {
            let s = catalog
                .sheets
                .iter()
                .find(|s| &s.raw_table_name == table_name)
                .ok_or_else(|| anyhow::anyhow!("External table '{table_name}' not found"))?;
            Ok((table_name.clone(), s.columns.clone(), false, true))
        }
    }
}

fn is_valid_special_col(
    col_id: &str,
    has_combined_meta: bool,
    is_external: bool,
    allow_row_id: bool,
) -> bool {
    if is_external {
        return false;
    }
    if col_id == "_excel_row" || (allow_row_id && col_id == "_row_id") {
        return true;
    }
    has_combined_meta && matches!(col_id, "_workbook" | "_sheet_name")
}

fn sql_literal_from_duck_value(val: &DuckValue) -> String {
    match val {
        DuckValue::Text(s) => format!("'{}'", s.replace('\'', "''")),
        DuckValue::Double(d) => {
            if !d.is_finite() {
                "NULL".to_string()
            } else if *d == 0.0 {
                "0.0".to_string()
            } else {
                d.to_string()
            }
        }
        DuckValue::BigInt(i) => i.to_string(),
        _ => "NULL".to_string(),
    }
}

enum SqlArgSink {
    Bound(Vec<DuckValue>),
    Inline,
}

impl SqlArgSink {
    fn push_arg(&mut self, val: DuckValue) -> String {
        match self {
            Self::Bound(params) => {
                params.push(val);
                "?".to_string()
            }
            Self::Inline => sql_literal_from_duck_value(&val),
        }
    }
}

fn build_where_clause(
    filter: &GridFilter,
    cols: &[DynamicColumn],
    has_combined_meta: bool,
    is_external: bool,
) -> (String, Vec<DuckValue>) {
    let mut sink = SqlArgSink::Bound(Vec::new());
    let sql = build_where_clause_with_sink(
        filter,
        cols,
        has_combined_meta,
        is_external,
        &mut sink,
    );
    let SqlArgSink::Bound(params) = sink else {
        unreachable!();
    };
    (sql, params)
}

fn build_where_clause_with_sink(
    filter: &GridFilter,
    cols: &[DynamicColumn],
    has_combined_meta: bool,
    is_external: bool,
    sink: &mut SqlArgSink,
) -> String {
    let valid_ids: HashMap<&str, &DynamicColumn> =
        cols.iter().map(|c| (c.internal_id.as_str(), c)).collect();

    let mut clauses: Vec<String> = Vec::new();

    let quick = filter.quick_search.trim();
    if !quick.is_empty() {
        let target_cols: Vec<&str> = if filter.search_columns.is_empty() {
            cols.iter().map(|c| c.internal_id.as_str()).collect()
        } else {
            filter
                .search_columns
                .iter()
                .filter_map(|id| {
                    if let Some(c) = valid_ids.get(id.as_str()) {
                        Some(c.internal_id.as_str())
                    } else if is_valid_special_col(id, has_combined_meta, is_external, false) {
                        Some(id.as_str())
                    } else {
                        None
                    }
                })
                .collect()
        };
        let mut or_parts = Vec::new();
        for cid in target_cols {
            let ident = quote_ident(cid);
            let ph = sink.push_arg(DuckValue::Text(quick.to_string()));
            or_parts.push(format!("contains(lower(CAST({ident} AS VARCHAR)), lower({ph}))"));
        }
        if has_combined_meta && !is_external && filter.search_columns.is_empty() {
            let ph1 = sink.push_arg(DuckValue::Text(quick.to_string()));
            let ph2 = sink.push_arg(DuckValue::Text(quick.to_string()));
            or_parts.push(format!("contains(lower(_workbook), lower({ph1}))"));
            or_parts.push(format!("contains(lower(_sheet_name), lower({ph2}))"));
        }
        if !or_parts.is_empty() {
            clauses.push(format!("({})", or_parts.join(" OR ")));
        }
    }

    for (col_id, cf) in &filter.columns {
        if cf.is_empty() {
            continue;
        }
        let col_meta = valid_ids.get(col_id.as_str()).copied();
        let valid_special = is_valid_special_col(col_id, has_combined_meta, is_external, false);
        if col_meta.is_none() && !valid_special {
            continue;
        }
        let sql_col = quote_ident(col_id);

        let text = cf.text_contains.trim();
        if !text.is_empty() {
            let ph = sink.push_arg(DuckValue::Text(text.to_string()));
            clauses.push(format!(
                "contains(lower(CAST({sql_col} AS VARCHAR)), lower({ph}))"
            ));
        }

        if let Some(vals) = &cf.selected_values {
            let mut sub = Vec::new();
            if !vals.is_empty() {
                let mut phs = Vec::with_capacity(vals.len());
                for v in vals {
                    phs.push(sink.push_arg(DuckValue::Text(v.clone())));
                }
                sub.push(format!("CAST({sql_col} AS VARCHAR) IN ({})", phs.join(",")));
            }
            if cf.include_blanks {
                sub.push(format!(
                    "({sql_col} IS NULL OR CAST({sql_col} AS VARCHAR) = '')"
                ));
            }
            if sub.is_empty() {
                clauses.push("1 = 0".to_string());
            } else {
                clauses.push(format!("({})", sub.join(" OR ")));
            }
        }

        let is_num = col_meta.is_some_and(|c| c.inferred_kind.is_numeric())
            || (!is_external && col_id == "_excel_row");
        let min_v = cf.min_val.trim();
        if !min_v.is_empty() {
            if is_num {
                if let Ok(num) = min_v.replace([',', '$', ' '], "").parse::<f64>() {
                    if num.is_finite() {
                        let ph = sink.push_arg(DuckValue::Double(num));
                        clauses.push(format!(
                            "(isfinite(TRY_CAST({sql_col} AS DOUBLE)) AND TRY_CAST({sql_col} AS DOUBLE) >= {ph})"
                        ));
                    }
                }
            } else {
                let ph = sink.push_arg(DuckValue::Text(min_v.to_string()));
                clauses.push(format!("CAST({sql_col} AS VARCHAR) >= {ph}"));
            }
        }

        let max_v = cf.max_val.trim();
        if !max_v.is_empty() {
            if is_num {
                if let Ok(num) = max_v.replace([',', '$', ' '], "").parse::<f64>() {
                    if num.is_finite() {
                        let ph = sink.push_arg(DuckValue::Double(num));
                        clauses.push(format!(
                            "(isfinite(TRY_CAST({sql_col} AS DOUBLE)) AND TRY_CAST({sql_col} AS DOUBLE) <= {ph})"
                        ));
                    }
                }
            } else {
                let ph = sink.push_arg(DuckValue::Text(max_v.to_string()));
                clauses.push(format!("CAST({sql_col} AS VARCHAR) <= {ph}"));
            }
        }

        if cf.non_zero_only {
            clauses.push(format!(
                "(isfinite(TRY_CAST({sql_col} AS DOUBLE)) AND TRY_CAST({sql_col} AS DOUBLE) != 0)"
            ));
        }

        if let Some(ct_ch) = cf.cell_type_filter {
            if !is_external {
                if let Some(cm) = col_meta {
                    let idx_1based = (cm.col_pos + 1) as i64;
                    let low = ct_ch.to_ascii_lowercase().to_string();
                    let ph = sink.push_arg(DuckValue::Text(low));
                    clauses.push(format!(
                        "COALESCE(NULLIF(lower(substr(_cell_types, {idx_1based}, 1)), ''), '_') = {ph}"
                    ));
                }
            }
        }
    }

    if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    }
}

fn order_by_clause(
    sort: Option<&SortSpec>,
    cols: &[DynamicColumn],
    has_combined_meta: bool,
    is_external: bool,
) -> String {
    let default_order = if is_external {
        String::new()
    } else if has_combined_meta {
        "ORDER BY _workbook ASC, _sheet_name ASC, _row_id ASC".to_string()
    } else {
        "ORDER BY _row_id ASC".to_string()
    };

    let Some(s) = sort else {
        return default_order;
    };
    let dir = if s.ascending { "ASC" } else { "DESC" };
    let col_meta = cols.iter().find(|c| c.internal_id == s.col_id);
    let valid_special = is_valid_special_col(&s.col_id, has_combined_meta, is_external, true);

    if col_meta.is_none() && !valid_special {
        return default_order;
    }

    let ident = quote_ident(&s.col_id);
    let expr = if col_meta.is_some_and(|c| c.inferred_kind == ColumnKind::Number) {
        format!(
            "CASE WHEN isfinite(TRY_CAST({ident} AS DOUBLE)) THEN TRY_CAST({ident} AS DOUBLE) END {dir} NULLS LAST, {ident} {dir} NULLS LAST"
        )
    } else {
        format!("{ident} {dir} NULLS LAST")
    };

    if is_external {
        format!("ORDER BY {expr}")
    } else if has_combined_meta {
        format!("ORDER BY {expr}, _workbook ASC, _sheet_name ASC, _row_id ASC")
    } else {
        format!("ORDER BY {expr}, _row_id ASC")
    }
}

fn quote_ident(id: &str) -> String {
    format!("\"{}\"", id.replace('"', "\"\""))
}

fn as_sql_refs(values: &[DuckValue]) -> Vec<&dyn ToSql> {
    values.iter().map(|v| v as &dyn ToSql).collect()
}

pub fn query_dataset_summary(
    conn: &Connection,
    catalog: &DatasetCatalog,
    target: &ActiveDatasetTarget,
    filter: &GridFilter,
    manual_totals: &ManualTotalsRequest,
) -> Result<SummaryResult> {
    let t0 = Instant::now();
    let (relation, cols, has_combined_meta, is_external) =
        resolve_target_relation(catalog, target)?;
    let (where_sql, params) = build_where_clause(filter, &cols, has_combined_meta, is_external);
    let rel_ident = quote_ident(&relation);

    let valid_col_ids: std::collections::HashSet<&str> =
        cols.iter().map(|c| c.internal_id.as_str()).collect();

    let mut unique_cols = Vec::<String>::new();
    let mut seen_cols = std::collections::HashSet::<String>::new();
    for cid in &manual_totals.sum_cols {
        if valid_col_ids.contains(cid.as_str()) && seen_cols.insert(cid.clone()) {
            unique_cols.push(cid.clone());
        }
    }
    let valid_net = manual_totals
        .net_pair
        .as_ref()
        .filter(|(a, b)| valid_col_ids.contains(a.as_str()) && valid_col_ids.contains(b.as_str()))
        .cloned();
    if let Some((ref a, ref b)) = valid_net {
        if seen_cols.insert(a.clone()) {
            unique_cols.push(a.clone());
        }
        if seen_cols.insert(b.clone()) {
            unique_cols.push(b.clone());
        }
    }

    let refs = as_sql_refs(&params);

    let mut select_exprs = vec!["COUNT(*)::BIGINT".to_string()];
    for cid in &unique_cols {
        let ident = quote_ident(cid);
        let cleaned = format!(
            "NULLIF(REPLACE(REPLACE(REPLACE(TRIM(CAST({ident} AS VARCHAR)), ',', ''), '$', ''), ' ', ''), '')"
        );
        let raw_try = format!("TRY_CAST({cleaned} AS DOUBLE)");
        let parsed = format!("CASE WHEN isfinite({raw_try}) THEN {raw_try} END");
        select_exprs.push(format!("COALESCE(SUM({parsed}), 0.0)::DOUBLE"));
        select_exprs.push(format!("COUNT({parsed})::BIGINT"));
        select_exprs.push(format!(
            "COUNT(NULLIF(TRIM(CAST({ident} AS VARCHAR)), ''))::BIGINT"
        ));
    }

    let sql = format!(
        "SELECT {} FROM {rel_ident} {where_sql}",
        select_exprs.join(", ")
    );
    let mut stmt = conn.prepare(&sql)?;
    let stats = stmt.query_row(refs.as_slice(), |r| {
        let row_count: i64 = r.get(0)?;
        let mut by_col = HashMap::<String, ColumnSumStat>::new();
        for (idx, cid) in unique_cols.iter().enumerate() {
            let base = 1 + idx * 3;
            let sum: f64 = r.get(base)?;
            let numeric_count: i64 = r.get(base + 1)?;
            let non_empty_count: i64 = r.get(base + 2)?;
            let skipped_non_numeric = (non_empty_count - numeric_count).max(0);
            by_col.insert(
                cid.clone(),
                ColumnSumStat {
                    col_id: cid.clone(),
                    sum,
                    numeric_count,
                    non_empty_count,
                    skipped_non_numeric,
                },
            );
        }

        let mut column_sums = Vec::new();
        for cid in &manual_totals.sum_cols {
            if let Some(st) = by_col.get(cid) {
                column_sums.push(st.clone());
            }
        }
        let net_total = valid_net.as_ref().and_then(|(a, b)| {
            let sa = by_col.get(a)?;
            let sb = by_col.get(b)?;
            Some(NetTotalStat {
                col_a: a.clone(),
                col_b: b.clone(),
                sum_a: sa.sum,
                sum_b: sb.sum,
                net: sa.sum - sb.sum,
                skipped_a: sa.skipped_non_numeric,
                skipped_b: sb.skipped_non_numeric,
            })
        });

        Ok(SummaryStats {
            row_count,
            column_sums,
            net_total,
        })
    })?;

    Ok(SummaryResult {
        stats,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Fetches ONLY the visible row window AND visible column window from DuckDB.
#[allow(clippy::too_many_arguments)]
pub fn query_dataset_slice(
    conn: &Connection,
    catalog: &DatasetCatalog,
    target: &ActiveDatasetTarget,
    col_slice_start: usize,
    col_slice_count: usize,
    filter: &GridFilter,
    sort: Option<&SortSpec>,
    offset: usize,
    limit: usize,
) -> Result<SliceResult> {
    let t0 = Instant::now();
    let (relation, cols, has_combined_meta, is_external) =
        resolve_target_relation(catalog, target)?;
    let (where_sql, mut params) = build_where_clause(filter, &cols, has_combined_meta, is_external);
    let order_sql = order_by_clause(sort, &cols, has_combined_meta, is_external);
    let rel_ident = quote_ident(&relation);

    let start_c = col_slice_start.min(cols.len());
    let end_c = start_c.saturating_add(col_slice_count).min(cols.len());
    let visible_cols = &cols[start_c..end_c];

    let mut select_parts = Vec::with_capacity(7 + visible_cols.len());
    if is_external {
        select_parts.push("0::BIGINT".to_string());
        select_parts.push("0::BIGINT".to_string());
        select_parts.push("'data'::VARCHAR".to_string());
        select_parts.push("FALSE".to_string());
        select_parts.push("''::VARCHAR".to_string());
    } else {
        select_parts.push("_row_id::BIGINT".to_string());
        select_parts.push("_excel_row::BIGINT".to_string());
        select_parts.push("_row_kind::VARCHAR".to_string());
        select_parts.push("_is_blank_row::BOOLEAN".to_string());
        select_parts.push("_cell_types::VARCHAR".to_string());
    }
    if has_combined_meta {
        select_parts.push("_workbook::VARCHAR".to_string());
        select_parts.push("_sheet_name::VARCHAR".to_string());
    } else {
        select_parts.push("NULL::VARCHAR".to_string());
        select_parts.push("NULL::VARCHAR".to_string());
    }
    for c in visible_cols {
        select_parts.push(format!("CAST({} AS VARCHAR)", quote_ident(&c.internal_id)));
    }

    let sql = format!(
        "SELECT {} FROM {rel_ident} {where_sql} {order_sql} LIMIT ? OFFSET ?",
        select_parts.join(", ")
    );
    params.push(DuckValue::BigInt(limit.min(i64::MAX as usize) as i64));
    params.push(DuckValue::BigInt(offset.min(i64::MAX as usize) as i64));

    let refs = as_sql_refs(&params);
    let mut stmt = conn.prepare(&sql).context("preparing slice query")?;
    let mut iter = stmt.query(refs.as_slice()).context("running slice query")?;
    let mut rows = Vec::with_capacity(limit.min(512));

    while let Some(r) = iter.next()? {
        let mut values = Vec::with_capacity(visible_cols.len());
        for i in 0..visible_cols.len() {
            values.push(r.get::<_, Option<String>>(7 + i)?);
        }
        rows.push(GridRow {
            row_id: r.get(0)?,
            excel_row: r.get(1)?,
            row_kind: r.get(2)?,
            is_blank_row: r.get(3)?,
            cell_types: r.get(4)?,
            source_workbook: r.get(5)?,
            source_sheet: r.get(6)?,
            values,
        });
    }

    Ok(SliceResult {
        col_slice_start: start_c,
        rows,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

pub fn query_distinct_values(
    conn: &Connection,
    catalog: &DatasetCatalog,
    target: &ActiveDatasetTarget,
    col_id: &str,
    filter: &GridFilter,
    search_text: &str,
    limit: usize,
) -> Result<Vec<DistinctValueItem>> {
    let (relation, cols, has_combined_meta, is_external) =
        resolve_target_relation(catalog, target)?;
    let valid = cols.iter().any(|c| c.internal_id == col_id)
        || is_valid_special_col(col_id, has_combined_meta, is_external, false);
    if !valid {
        bail!("Invalid column identifier '{col_id}'");
    }

    let base_filter = filter.without_column(col_id);
    let (mut where_sql, mut params) =
        build_where_clause(&base_filter, &cols, has_combined_meta, is_external);
    let sql_col = quote_ident(col_id);

    let s = search_text.trim();
    if !s.is_empty() {
        let extra = format!("contains(lower(CAST({sql_col} AS VARCHAR)), lower(?))");
        if where_sql.is_empty() {
            where_sql = format!("WHERE {extra}");
        } else {
            where_sql.push_str(&format!(" AND {extra}"));
        }
        params.push(DuckValue::Text(s.to_string()));
    }

    let rel_ident = quote_ident(&relation);
    let sql = format!(
        "SELECT NULLIF(CAST({sql_col} AS VARCHAR), '') AS v, COUNT(*)::BIGINT AS cnt \
         FROM {rel_ident} {where_sql} \
         GROUP BY 1 \
         ORDER BY cnt DESC, v ASC NULLS FIRST \
         LIMIT ?"
    );
    params.push(DuckValue::BigInt(limit as i64));

    let refs = as_sql_refs(&params);
    let mut stmt = conn.prepare(&sql)?;
    let mut iter = stmt.query(refs.as_slice())?;
    let mut out = Vec::new();
    while let Some(r) = iter.next()? {
        out.push(DistinctValueItem {
            value: r.get(0)?,
            count: r.get(1)?,
        });
    }
    Ok(out)
}

/// Computes exact `Count` and `Sum` via DuckDB for selections spanning beyond the cached slice.
pub fn query_range_stats(
    conn: &Connection,
    catalog: &DatasetCatalog,
    target: &ActiveDatasetTarget,
    filter: &GridFilter,
    sort: Option<&SortSpec>,
    range: CellRange,
) -> Result<SelectionStats> {
    if range.r_min > range.r_max || range.c_min > range.c_max {
        return Ok(SelectionStats::default());
    }
    let (relation, cols, has_combined_meta, is_external) =
        resolve_target_relation(catalog, target)?;
    let row_span = range.r_max.saturating_sub(range.r_min) + 1;
    let (where_sql, mut params) = build_where_clause(filter, &cols, has_combined_meta, is_external);
    let order_sql = order_by_clause(sort, &cols, has_combined_meta, is_external);
    let rel_ident = quote_ident(&relation);

    let mut selected_col_idents = Vec::new();
    let mut count_exprs = Vec::new();
    let mut num_count_exprs = Vec::new();
    let mut sum_exprs = Vec::new();

    if !is_external {
        selected_col_idents.push("_cell_types".to_string());
    }

    for c in range.c_min..=range.c_max {
        let Some(col) = cols.get(c) else {
            continue;
        };
        let sc = quote_ident(&col.internal_id);
        selected_col_idents.push(sc.clone());
        count_exprs.push(format!(
            "COALESCE(SUM(CASE WHEN {sc} IS NOT NULL AND CAST({sc} AS VARCHAR) != '' THEN 1 ELSE 0 END), 0)"
        ));
        if is_external {
            if col.inferred_kind == ColumnKind::Number {
                let parsed = format!(
                    "CASE WHEN isfinite(TRY_CAST({sc} AS DOUBLE)) THEN TRY_CAST({sc} AS DOUBLE) END"
                );
                num_count_exprs.push(format!("COUNT({parsed})"));
                sum_exprs.push(format!("COALESCE(SUM({parsed}), 0.0)"));
            }
        } else {
            let idx_1based = (col.col_pos + 1) as i64;
            let parsed = format!(
                "CASE WHEN lower(substr(_cell_types, {idx_1based}, 1)) = 'n' AND isfinite(TRY_CAST({sc} AS DOUBLE)) THEN TRY_CAST({sc} AS DOUBLE) END"
            );
            num_count_exprs.push(format!("COUNT({parsed})"));
            sum_exprs.push(format!("COALESCE(SUM({parsed}), 0.0)"));
        }
    }

    if count_exprs.is_empty() {
        return Ok(SelectionStats::default());
    }

    let count_sql = count_exprs.join(" + ");
    let num_count_sql = if num_count_exprs.is_empty() {
        "0".to_string()
    } else {
        num_count_exprs.join(" + ")
    };
    let sum_sql = if sum_exprs.is_empty() {
        "0.0".to_string()
    } else {
        sum_exprs.join(" + ")
    };

    let sql = format!(
        "WITH sliced AS ( \
            SELECT {} FROM {rel_ident} {where_sql} {order_sql} LIMIT ? OFFSET ? \
         ) \
         SELECT ({count_sql})::BIGINT, ({num_count_sql})::BIGINT, ({sum_sql})::DOUBLE FROM sliced",
        selected_col_idents.join(", ")
    );
    params.push(DuckValue::BigInt(row_span as i64));
    params.push(DuckValue::BigInt(range.r_min as i64));

    let refs = as_sql_refs(&params);
    let mut stmt = conn.prepare(&sql)?;
    let (count, numeric_count, sum): (i64, i64, f64) =
        stmt.query_row(refs.as_slice(), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;

    Ok(SelectionStats {
        count: count.max(0) as usize,
        numeric_count: numeric_count.max(0) as usize,
        sum,
        has_uncached: false,
    })
}

/// Fetches detailed formula/type/format metadata for the Cell Inspector bar.
pub fn query_cell_inspector(
    conn: &Connection,
    catalog: &DatasetCatalog,
    target: &ActiveDatasetTarget,
    excel_row: i64,
    col: &DynamicColumn,
    raw_value: Option<String>,
    cell_types: &str,
) -> Result<CellInspectorInfo> {
    let sheet_id_opt = match target {
        ActiveDatasetTarget::Sheet { sheet_id, .. } => Some(*sheet_id),
        _ => None,
    };

    let (ct, has_formula) = cell_types
        .as_bytes()
        .get(col.col_pos)
        .map(|&b| CellType::from_code(b as char))
        .unwrap_or((CellType::Empty, false));

    let mut formula_expr = None;
    let mut formula_kind = None;
    if !catalog.is_legacy_or_external {
        if let Some(sid) = sheet_id_opt {
            if has_formula {
                if let Ok((expr, kind)) = conn.query_row(
                    "SELECT formula_expr, formula_kind FROM _rustd_formulas WHERE sheet_id = ? AND excel_row = ? AND col_pos = ? LIMIT 1",
                    params![sid, excel_row, col.col_pos as i64],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                ) {
                    formula_expr = Some(expr);
                    formula_kind = Some(kind);
                }
            }
        }
    }

    Ok(CellInspectorInfo {
        excel_row,
        col_pos: col.col_pos,
        excel_coord: format!("{}{}", col.excel_letter, excel_row),
        internal_id: col.internal_id.clone(),
        display_header: col.display_header.clone(),
        raw_value,
        cell_type_label: ct.label().to_string(),
        formula_expr,
        formula_kind,
        number_format: col.dominant_num_fmt.clone(),
    })
}

/// Updates ONLY optional GL role metadata & recreates optional GL view (never modifies raw tables).
pub fn update_optional_gl_roles(
    conn: &Connection,
    sheet: &SheetCatalogEntry,
    roles: &[(String, Option<CanonicalCol>)],
) -> Result<()> {
    let mut updated_cols = sheet.columns.clone();
    for (internal_id, role_opt) in roles {
        conn.execute(
            "UPDATE _rustd_columns SET optional_gl_role = ? WHERE sheet_id = ? AND internal_id = ?",
            params![
                role_opt.map(|r| r.sql_name().to_string()),
                sheet.sheet_id,
                internal_id
            ],
        )?;
        if let Some(c) = updated_cols
            .iter_mut()
            .find(|c| &c.internal_id == internal_id)
        {
            c.optional_gl_role = *role_opt;
        }
    }

    let det_cols: Vec<crate::header_detect::DetectedColumn> = updated_cols
        .iter()
        .map(|c| crate::header_detect::DetectedColumn {
            col_pos: c.col_pos,
            excel_letter: c.excel_letter.clone(),
            internal_id: c.internal_id.clone(),
            original_header: c.original_header.clone(),
            display_header: c.display_header.clone(),
            multi_header_parts: c.multi_header_parts.clone(),
            is_blank_header: c.is_blank_header,
            is_duplicate_header: c.is_duplicate_header,
            duplicate_occurrence: c.duplicate_occurrence,
            sample_values: Vec::new(),
            inferred_kind: c.inferred_kind,
            optional_gl_role: c.optional_gl_role,
            optional_role_source: crate::header_detect::OptionalRoleSource::Manual,
        })
        .collect();

    let gl_view =
        create_optional_gl_view_if_mapped(conn, sheet.sheet_id, &sheet.data_view_name, &det_cols)?;
    if gl_view.is_none() {
        let old_view = format!("v_gl_analysis_sheet_{:06}", sheet.sheet_id);
        let _ = conn.execute_batch(&format!("DROP VIEW IF EXISTS {};", quote_ident(&old_view)));
    }
    conn.execute(
        "UPDATE _rustd_sheets SET gl_view_name = ? WHERE sheet_id = ?",
        params![gl_view, sheet.sheet_id],
    )?;
    Ok(())
}

/// Executes a strictly read-only SQL analysis query against DuckDB (never mutates raw data).
pub fn run_readonly_sql_analysis(
    conn: &Connection,
    sql: &str,
    max_rows: usize,
) -> Result<SqlAnalysisResult> {
    let t0 = Instant::now();
    let cleaned = validate_readonly_sql(sql)?;

    let mut stmt = conn
        .prepare(&cleaned)
        .context("preparing SQL analysis query")?;
    let mut rows_iter = stmt.query([]).context("executing SQL analysis query")?;
    let col_count = rows_iter.as_ref().map(|s| s.column_count()).unwrap_or(0);
    let mut columns = Vec::with_capacity(col_count);
    if let Some(s) = rows_iter.as_ref() {
        for i in 0..col_count {
            let name = s
                .column_name(i)
                .map(|v| v.to_string())
                .unwrap_or_else(|_| format!("col_{i}"));
            columns.push(name);
        }
    }

    let mut rows = Vec::new();
    let mut truncated = false;
    while let Some(r) = rows_iter.next()? {
        if rows.len() >= max_rows {
            truncated = true;
            break;
        }
        let mut row_vals = Vec::with_capacity(col_count);
        for i in 0..col_count {
            let v: DuckValue = r.get(i)?;
            row_vals.push(duck_value_to_opt_string(&v));
        }
        rows.push(row_vals);
    }

    Ok(SqlAnalysisResult {
        columns,
        rows,
        truncated,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

fn validate_readonly_sql(sql: &str) -> Result<String> {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        bail!("SQL query is empty");
    }
    let stripped = strip_sql_comments_and_strings(trimmed);
    let stripped_trimmed = stripped.trim().trim_end_matches(';').trim();
    if stripped_trimmed.contains(';') {
        bail!("Only a single read-only SQL statement is permitted");
    }
    let tokens: Vec<String> = stripped_trimmed
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .map(|t| t.to_ascii_uppercase())
        .collect();
    let Some(first) = tokens.first() else {
        bail!("SQL query has no recognizable command");
    };
    if !matches!(
        first.as_str(),
        "SELECT" | "WITH" | "DESCRIBE" | "SHOW" | "EXPLAIN" | "SUMMARIZE" | "FROM" | "PRAGMA"
    ) {
        bail!(
            "Only read-only queries (SELECT, WITH, DESCRIBE, SHOW, EXPLAIN, SUMMARIZE) are allowed"
        );
    }
    if first == "PRAGMA" && stripped_trimmed.contains('=') {
        bail!("Mutating PRAGMA assignments are not permitted in read-only analysis mode");
    }
    const FORBIDDEN: [&str; 26] = [
        "INSERT",
        "UPDATE",
        "DELETE",
        "DROP",
        "ALTER",
        "CREATE",
        "TRUNCATE",
        "MERGE",
        "COPY",
        "ATTACH",
        "DETACH",
        "CALL",
        "LOAD",
        "INSTALL",
        "EXPORT",
        "IMPORT",
        "SET",
        "RESET",
        "USE",
        "VACUUM",
        "CHECKPOINT",
        "PREPARE",
        "EXECUTE",
        "DEALLOCATE",
        "GRANT",
        "REVOKE",
    ];
    for tok in &tokens {
        if FORBIDDEN.contains(&tok.as_str()) {
            bail!("Forbidden SQL keyword '{tok}' in read-only analysis mode");
        }
    }
    Ok(trimmed.to_string())
}

fn match_dollar_tag(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let mut j = start + 1;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'$' {
            return Some(j + 1);
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        j += 1;
    }
    None
}

fn strip_sql_comments_and_strings(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        if bytes[i] == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(" '' ");
            continue;
        }
        if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(" _ident_ ");
            continue;
        }
        if let Some(tag_end) = match_dollar_tag(bytes, i) {
            let tag = &bytes[i..tag_end];
            i = tag_end;
            while i < bytes.len() {
                if bytes[i..].starts_with(tag) {
                    i += tag.len();
                    break;
                }
                i += 1;
            }
            out.push_str(" '' ");
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn duck_value_to_opt_string(v: &DuckValue) -> Option<String> {
    match v {
        DuckValue::Null => None,
        DuckValue::Boolean(b) => Some(if *b { "TRUE" } else { "FALSE" }.to_string()),
        DuckValue::TinyInt(i) => Some(i.to_string()),
        DuckValue::SmallInt(i) => Some(i.to_string()),
        DuckValue::Int(i) => Some(i.to_string()),
        DuckValue::BigInt(i) => Some(i.to_string()),
        DuckValue::HugeInt(i) => Some(i.to_string()),
        DuckValue::UTinyInt(i) => Some(i.to_string()),
        DuckValue::USmallInt(i) => Some(i.to_string()),
        DuckValue::UInt(i) => Some(i.to_string()),
        DuckValue::UBigInt(i) => Some(i.to_string()),
        DuckValue::Float(f) => Some(f.to_string()),
        DuckValue::Double(f) => Some(f.to_string()),
        DuckValue::Decimal(d) => Some(d.to_string()),
        DuckValue::Text(s) => Some(s.clone()),
        other => Some(format!("{other:?}")),
    }
}

/// Streams filtered & sorted query results to CSV preserving original headers & full precision.
pub fn export_dataset_csv(
    conn: &Connection,
    catalog: &DatasetCatalog,
    target: &ActiveDatasetTarget,
    filter: &GridFilter,
    sort: Option<&SortSpec>,
    path: &Path,
) -> Result<u64> {
    let (relation, cols, has_combined_meta, is_external) =
        resolve_target_relation(catalog, target)?;
    let (where_sql, params) = build_where_clause(filter, &cols, has_combined_meta, is_external);
    let order_sql = order_by_clause(sort, &cols, has_combined_meta, is_external);
    let rel_ident = quote_ident(&relation);

    if cols.is_empty() && !has_combined_meta {
        bail!("Cannot export dataset with 0 columns");
    }

    let mut select_cols = Vec::new();
    let mut headers = Vec::new();
    if has_combined_meta {
        select_cols.push("_workbook::VARCHAR".to_string());
        select_cols.push("_sheet_name::VARCHAR".to_string());
        headers.push("_workbook".to_string());
        headers.push("_sheet_name".to_string());
    }
    for c in &cols {
        select_cols.push(format!("CAST({} AS VARCHAR)", quote_ident(&c.internal_id)));
        headers.push(c.original_header.clone().unwrap_or_default());
    }

    let sql = format!(
        "SELECT {} FROM {rel_ident} {where_sql} {order_sql}",
        select_cols.join(", ")
    );
    let refs = as_sql_refs(&params);
    let mut stmt = conn.prepare(&sql)?;
    let mut iter = stmt.query(refs.as_slice())?;
    let mut wtr = csv::Writer::from_path(path).context("creating CSV writer")?;
    wtr.write_record(&headers)?;

    let mut count = 0u64;
    let total_cols = headers.len();
    let mut rec = Vec::with_capacity(total_cols);
    while let Some(r) = iter.next()? {
        rec.clear();
        for i in 0..total_cols {
            let v: Option<String> = r.get(i)?;
            rec.push(v.unwrap_or_default());
        }
        wtr.write_record(&rec)?;
        count += 1;
    }
    wtr.flush()?;
    Ok(count)
}

/// Streams filtered & sorted query results to XLSX preserving original headers, leading zeros, and full precision.
pub fn export_dataset_xlsx(
    conn: &Connection,
    catalog: &DatasetCatalog,
    target: &ActiveDatasetTarget,
    filter: &GridFilter,
    sort: Option<&SortSpec>,
    path: &Path,
) -> Result<(u64, bool)> {
    const EXCEL_MAX_DATA_ROWS: u32 = 1_048_575;

    let (relation, cols, has_combined_meta, is_external) =
        resolve_target_relation(catalog, target)?;
    let (where_sql, params) = build_where_clause(filter, &cols, has_combined_meta, is_external);
    let order_sql = order_by_clause(sort, &cols, has_combined_meta, is_external);
    let rel_ident = quote_ident(&relation);

    let mut select_cols = Vec::new();
    let mut headers = Vec::new();
    if !is_external {
        select_cols.push("_cell_types::VARCHAR".to_string());
    } else {
        select_cols.push("''::VARCHAR".to_string());
    }
    if has_combined_meta {
        select_cols.push("_workbook::VARCHAR".to_string());
        select_cols.push("_sheet_name::VARCHAR".to_string());
        headers.push("_workbook".to_string());
        headers.push("_sheet_name".to_string());
    }
    for c in &cols {
        select_cols.push(format!("CAST({} AS VARCHAR)", quote_ident(&c.internal_id)));
        headers.push(c.original_header.clone().unwrap_or_default());
    }

    let sql = format!(
        "SELECT {} FROM {rel_ident} {where_sql} {order_sql}",
        select_cols.join(", ")
    );
    let refs = as_sql_refs(&params);
    let mut stmt = conn.prepare(&sql)?;
    let mut iter = stmt.query(refs.as_slice())?;

    let mut wb = rust_xlsxwriter::Workbook::new();
    let ws = wb.add_worksheet();
    let header_fmt = rust_xlsxwriter::Format::new().set_bold();
    for (ci, h) in headers.iter().enumerate() {
        ws.write_string_with_format(0, ci as u16, h, &header_fmt)?;
    }

    let meta_offset = if has_combined_meta { 2 } else { 0 };
    let mut row_idx = 1u32;
    let mut written = 0u64;
    let mut truncated = false;

    while let Some(r) = iter.next()? {
        if written >= EXCEL_MAX_DATA_ROWS as u64 {
            truncated = true;
            break;
        }
        let ctypes: String = r.get(0)?;
        for ci in 0..headers.len() {
            let val: Option<String> = r.get(1 + ci)?;
            let Some(v) = val else {
                continue;
            };
            if ci < meta_offset {
                ws.write_string(row_idx, ci as u16, &v)?;
                continue;
            }
            let col_meta = &cols[ci - meta_offset];
            let (ct, _) = ctypes
                .as_bytes()
                .get(col_meta.col_pos)
                .map(|&b| CellType::from_code(b as char))
                .unwrap_or((CellType::String, false));

            // Write as Excel number ONLY when originally Number AND safely representable without precision loss
            if ct == CellType::Number
                && v.len() <= 15
                && !has_significant_leading_zero(&v)
            {
                if let Ok(num) = v.parse::<f64>() {
                    if num.is_finite() && !(v.starts_with('-') && num == 0.0) {
                        ws.write_number(row_idx, ci as u16, num)?;
                        continue;
                    }
                }
            }
            ws.write_string(row_idx, ci as u16, &v)?;
        }
        row_idx += 1;
        written += 1;
    }

    wb.save(path).context("saving exported .xlsx workbook")?;
    Ok((written, truncated))
}

fn has_significant_leading_zero(s: &str) -> bool {
    let unsigned = s.strip_prefix(['-', '+']).unwrap_or(s);
    unsigned.len() >= 2 && unsigned.starts_with('0') && !unsigned.starts_with("0.")
}

/// Exports filtered & sorted query results directly to ZSTD-compressed Parquet via DuckDB COPY.
pub fn export_dataset_parquet(
    conn: &Connection,
    catalog: &DatasetCatalog,
    target: &ActiveDatasetTarget,
    filter: &GridFilter,
    sort: Option<&SortSpec>,
    path: &Path,
) -> Result<u64> {
    ensure_parquet_extension_ready()?;
    let (relation, cols, has_combined_meta, is_external) =
        resolve_target_relation(catalog, target)?;
    if cols.is_empty() && !has_combined_meta {
        bail!("Cannot export dataset with 0 columns");
    }
    let (where_sql, params) = build_where_clause(filter, &cols, has_combined_meta, is_external);
    let order_sql = order_by_clause(sort, &cols, has_combined_meta, is_external);
    let rel_ident = quote_ident(&relation);

    let count_sql = format!("SELECT COUNT(*)::BIGINT FROM {rel_ident} {where_sql}");
    let refs = as_sql_refs(&params);
    let count: i64 = conn
        .prepare(&count_sql)?
        .query_row(refs.as_slice(), |r| r.get(0))?;

    // Note: DuckDB COPY (...) TO '...' does not accept bound parameters in older SQL grammars;
    // build inline SQL literals safely for COPY query using validated strings.
    let mut select_cols = Vec::new();
    if has_combined_meta {
        select_cols.push("_workbook".to_string());
        select_cols.push("_sheet_name".to_string());
    }
    for c in &cols {
        select_cols.push(quote_ident(&c.internal_id));
    }
    let escaped_path = duckdb_path_literal(path);

    let where_inline =
        build_inline_where_for_copy(filter, &cols, has_combined_meta, is_external);
    let sql = format!(
        "COPY (SELECT {} FROM {rel_ident} {where_inline} {order_sql}) TO '{escaped_path}' (FORMAT PARQUET, COMPRESSION ZSTD);",
        select_cols.join(", ")
    );
    conn.execute_batch(&sql)
        .with_context(|| format!("exporting Parquet to {}", path.display()))?;
    Ok(count.max(0) as u64)
}

fn build_inline_where_for_copy(
    filter: &GridFilter,
    cols: &[DynamicColumn],
    has_combined_meta: bool,
    is_external: bool,
) -> String {
    let mut sink = SqlArgSink::Inline;
    build_where_clause_with_sink(filter, cols, has_combined_meta, is_external, &mut sink)
}

fn extract_first_sql_string_literal(s: &str) -> Option<String> {
    let start = s.find('\'')?;
    let mut chars = s[start + 1..].chars().peekable();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            if chars.peek() == Some(&'\'') {
                chars.next();
                out.push('\'');
            } else {
                return Some(out);
            }
        } else {
            out.push(ch);
        }
    }
    None
}

/// Loads the persisted Step 7 audit report from an existing v3 `.duckdb` dataset (or `None` for external DBs).
pub fn load_saved_audit_report(
    conn: &Connection,
    db_path: &Path,
) -> Result<Option<ImportAuditReport>> {
    let has_audit: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = 'main' AND table_name IN ('_rustd_audit_sheets', '_rustd_sheets', '_rustd_meta')",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        >= 3;
    if !has_audit {
        return Ok(None);
    }

    let has_workbooks: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = 'main' AND table_name = '_rustd_workbooks'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        >= 1;

    let mut meta = HashMap::<String, String>::new();
    {
        let mut stmt = conn.prepare("SELECT key, value FROM _rustd_meta")?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            if let (Ok(k), Ok(Some(v))) = (r.get::<_, String>(0), r.get::<_, Option<String>>(1)) {
                meta.insert(k, v);
            }
        }
    }
    let import_status_str = meta.get("import_status").map(|s| s.as_str()).unwrap_or("");
    let cancelled = import_status_str == "CANCELLED";
    let output_format = meta
        .get("output_format")
        .cloned()
        .unwrap_or_else(|| "duckdb".to_string());

    let sharded_dir = if output_format == "sharded_parquet" {
        let from_meta = meta.get("sharded_parquet_dir").map(PathBuf::from);
        let from_glob: Option<PathBuf> = if from_meta.is_none() {
            conn.query_row(
                "SELECT parquet_glob FROM _rustd_sheets WHERE parquet_glob IS NOT NULL LIMIT 1",
                [],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
            .and_then(|g| {
                let first_path = extract_first_sql_string_literal(&g)?;
                PathBuf::from(first_path)
                    .parent()?
                    .parent()?
                    .parent()
                    .map(Path::to_path_buf)
            })
        } else {
            None
        };
        Some(
            from_meta
                .or(from_glob)
                .unwrap_or_else(|| default_sharded_dir_for(db_path)),
        )
    } else {
        None
    };

    let mut sheets = Vec::<SheetAuditRecord>::new();
    {
        let query_sql = if has_workbooks {
            "SELECT a.sheet_id, a.workbook_name, w.file_path, a.sheet_name, \
                    COALESCE(s.sheet_index, 0)::BIGINT, \
                    a.declared_dimension, a.observed_dimension, \
                    a.original_row_count, a.imported_row_count, \
                    COALESCE(s.data_rows, 0)::BIGINT, \
                    a.original_col_count, a.imported_col_count, \
                    a.original_non_empty_cells, a.imported_non_empty_cells, \
                    a.original_formula_cells, a.imported_formula_cells, \
                    a.error_cell_count, a.cells_verified, \
                    a.mismatches_json, a.unsupported_features_json, a.conversion_warnings_json, \
                    a.import_error, a.validation_status \
             FROM _rustd_audit_sheets a \
             LEFT JOIN _rustd_sheets s ON a.sheet_id = s.sheet_id \
             LEFT JOIN _rustd_workbooks w ON s.workbook_id = w.workbook_id \
             ORDER BY a.sheet_id"
        } else {
            "SELECT a.sheet_id, a.workbook_name, NULL::VARCHAR, a.sheet_name, \
                    COALESCE(s.sheet_index, 0)::BIGINT, \
                    a.declared_dimension, a.observed_dimension, \
                    a.original_row_count, a.imported_row_count, \
                    COALESCE(s.data_rows, 0)::BIGINT, \
                    a.original_col_count, a.imported_col_count, \
                    a.original_non_empty_cells, a.imported_non_empty_cells, \
                    a.original_formula_cells, a.imported_formula_cells, \
                    a.error_cell_count, a.cells_verified, \
                    a.mismatches_json, a.unsupported_features_json, a.conversion_warnings_json, \
                    a.import_error, a.validation_status \
             FROM _rustd_audit_sheets a \
             LEFT JOIN _rustd_sheets s ON a.sheet_id = s.sheet_id \
             ORDER BY a.sheet_id"
        };
        let mut stmt = conn.prepare(query_sql)?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            let mismatches_json: String = r.get(18)?;
            let unsup_json: String = r.get(19)?;
            let warn_json: String = r.get(20)?;
            let status_str: String = r.get(22)?;
            let wb_path_str: Option<String> = r.get(2)?;
            sheets.push(SheetAuditRecord {
                sheet_id: r.get(0)?,
                workbook_name: r.get(1)?,
                workbook_path: wb_path_str.map(PathBuf::from),
                sheet_name: r.get(3)?,
                sheet_index: r.get::<_, i64>(4)?.max(0) as usize,
                declared_dimension: r.get(5)?,
                observed_dimension: r.get(6)?,
                original_row_count: r.get::<_, i64>(7)?.max(0) as u64,
                imported_row_count: r.get::<_, i64>(8)?.max(0) as u64,
                data_row_count: r.get::<_, i64>(9)?.max(0) as u64,
                original_col_count: r.get::<_, i64>(10)?.max(0) as usize,
                imported_col_count: r.get::<_, i64>(11)?.max(0) as usize,
                original_non_empty_cells: r.get::<_, i64>(12)?.max(0) as u64,
                imported_non_empty_cells: r.get::<_, i64>(13)?.max(0) as u64,
                original_formula_cells: r.get::<_, i64>(14)?.max(0) as u64,
                imported_formula_cells: r.get::<_, i64>(15)?.max(0) as u64,
                error_cell_count: r.get::<_, i64>(16)?.max(0) as u64,
                cells_verified: r.get::<_, i64>(17)?.max(0) as usize,
                mismatches: serde_json::from_str(&mismatches_json).unwrap_or_default(),
                unsupported_features: serde_json::from_str(&unsup_json).unwrap_or_default(),
                conversion_warnings: serde_json::from_str(&warn_json).unwrap_or_default(),
                import_error: r.get(21)?,
                reused_cached_shard: false,
                validation_status: ValidationStatus::from_str_lossy(&status_str),
            });
        }
    }

    let mut schema_groups = Vec::<AuditSchemaGroupSummary>::new();
    {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT group_id, group_name, view_name, sheet_count, column_count FROM _rustd_schema_groups ORDER BY group_id",
        ) {
            if let Ok(mut iter) = stmt.query([]) {
                while let Ok(Some(r)) = iter.next() {
                    schema_groups.push(AuditSchemaGroupSummary {
                        group_id: r.get(0)?,
                        group_name: r.get(1)?,
                        view_name: r.get(2)?,
                        sheet_count: r.get::<_, i64>(3)?.max(0) as usize,
                        column_count: r.get::<_, i64>(4)?.max(0) as usize,
                    });
                }
            }
        }
    }

    let mut passed = 0usize;
    let mut warned = 0usize;
    let mut failed = 0usize;
    let mut total_rows = 0u64;
    let mut total_data_rows = 0u64;
    let mut total_cells = 0u64;
    let mut total_formulas = 0u64;
    let mut total_errors = 0u64;
    let mut wb_names = BTreeSet::new();

    for s in &sheets {
        wb_names.insert(s.workbook_name.clone());
        match s.validation_status {
            ValidationStatus::Pass => passed += 1,
            ValidationStatus::Warning => warned += 1,
            ValidationStatus::Fail => failed += 1,
        }
        total_rows += s.imported_row_count;
        total_data_rows += s.data_row_count;
        total_cells += s.imported_non_empty_cells;
        total_formulas += s.imported_formula_cells;
        total_errors += s.error_cell_count;
    }

    let overall_status = if cancelled || failed > 0 || import_status_str == "COMPLETE_WITH_ERRORS" {
        ValidationStatus::Fail
    } else if warned > 0 || import_status_str == "COMPLETE_WITH_WARNINGS" {
        ValidationStatus::Warning
    } else {
        ValidationStatus::Pass
    };

    let mut output_bytes = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
    if let Some(ref sdir) = sharded_dir {
        for entry in walkdir::WalkDir::new(sdir).into_iter().flatten() {
            if entry.file_type().is_file() {
                output_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }

    Ok(Some(ImportAuditReport {
        overall_status,
        cancelled,
        fatal_error: None,
        total_workbooks: wb_names.len(),
        total_sheets: sheets.len(),
        passed_sheets: passed,
        warning_sheets: warned,
        failed_sheets: failed,
        total_rows,
        total_data_rows,
        total_non_empty_cells: total_cells,
        total_formula_cells: total_formulas,
        total_error_cells: total_errors,
        reused_shards: 0,
        elapsed_secs: 0.0,
        rows_per_sec: 0.0,
        peak_rss_bytes: None,
        output_path: db_path.to_path_buf(),
        output_bytes,
        output_format,
        sharded_parquet_dir: sharded_dir,
        log_path: derive_log_path(db_path),
        sheets,
        schema_groups,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_mutating_sql_in_readonly_analysis() {
        assert!(validate_readonly_sql("SELECT * FROM raw_sheet_000001 LIMIT 10").is_ok());
        assert!(validate_readonly_sql("WITH x AS (SELECT 1) SELECT * FROM x").is_ok());
        assert!(validate_readonly_sql("DESCRIBE raw_sheet_000001").is_ok());
        assert!(validate_readonly_sql("SELECT REPLACE(col_0001, '-', '') FROM v_sheet_000001").is_ok());
        assert!(validate_readonly_sql("SELECT \"UPDATE\", \"DELETE\" FROM v_sheet_000001; -- ok").is_ok());
        assert!(validate_readonly_sql("SELECT 'foo; DROP TABLE x' AS s").is_ok());
        assert!(validate_readonly_sql("SELECT $$DROP TABLE x;$$ AS s").is_ok());
        assert!(validate_readonly_sql("DROP TABLE raw_sheet_000001").is_err());
        assert!(validate_readonly_sql("UPDATE raw_sheet_000001 SET col_0001 = 'x'").is_err());
        assert!(validate_readonly_sql("SELECT 1; DELETE FROM _rustd_sheets").is_err());
        assert!(validate_readonly_sql("PRAGMA memory_limit = '10MB'").is_err());
        assert!(validate_readonly_sql("SELECT /* outer /* inner */ 1 */ 2").is_ok());
        assert!(validate_readonly_sql("/* a */ ; DROP TABLE x /* b */ SELECT 1").is_err());
        assert!(validate_readonly_sql("SELECT 1 /* unclosed ; DROP TABLE x").is_ok());
        assert!(validate_readonly_sql("SELECT 1; /* comment */ DROP TABLE x").is_err());
    }

    #[test]
    fn like_escaping_and_inline_where_with_question_mark_columns() {
        let cols = vec![
            DynamicColumn {
                col_pos: 0,
                excel_letter: "A".into(),
                internal_id: "Amount?".into(),
                original_header: Some("Amount?".into()),
                display_header: "Amount?".into(),
                multi_header_parts: vec![],
                is_blank_header: false,
                is_duplicate_header: false,
                duplicate_occurrence: 0,
                inferred_kind: ColumnKind::Text,
                dominant_num_fmt: None,
                non_empty_count: 3,
                numeric_count: 0,
                optional_gl_role: None,
            },
            DynamicColumn {
                col_pos: 1,
                excel_letter: "B".into(),
                internal_id: "Num?".into(),
                original_header: Some("Num?".into()),
                display_header: "Num?".into(),
                multi_header_parts: vec![],
                is_blank_header: false,
                is_duplicate_header: false,
                duplicate_occurrence: 0,
                inferred_kind: ColumnKind::Number,
                dominant_num_fmt: None,
                non_empty_count: 3,
                numeric_count: 3,
                optional_gl_role: None,
            },
        ];
        let mut filter = GridFilter::default();
        filter.columns.insert(
            "Amount?".to_string(),
            ColumnFilter {
                text_contains: "100%_a\\b'c".to_string(),
                ..Default::default()
            },
        );
        filter.columns.insert(
            "Num?".to_string(),
            ColumnFilter {
                min_val: "NaN".to_string(),
                ..Default::default()
            },
        );
        let inline = build_inline_where_for_copy(&filter, &cols, false, true);
        assert!(inline.contains("\"Amount?\""));
        assert!(inline.contains("100%_a\\b''c"));
        assert!(!inline.contains("NaN"));

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE ext (\"Amount?\" VARCHAR, \"Num?\" DOUBLE);
             INSERT INTO ext VALUES ('100%_a\\b''c', 10.0), ('1000_axb''c', 20.0), ('other', 30.0);",
        )
        .unwrap();
        let cat = synthesize_external_catalog(&conn, vec!["ext".to_string()]).unwrap();
        let res = query_dataset_slice(
            &conn,
            &cat,
            &ActiveDatasetTarget::ExternalTable {
                table_name: "ext".to_string(),
            },
            0,
            10,
            &filter,
            None,
            0,
            50,
        )
        .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0].values[0].as_deref(), Some("100%_a\\b'c"));
    }

    #[test]
    fn summary_ignores_nan_inf_and_counts_them_skipped() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE t (_row_id BIGINT, _excel_row BIGINT, _row_kind VARCHAR, _is_blank_row BOOLEAN, _cell_types VARCHAR, col_0001 VARCHAR);
             INSERT INTO t VALUES
               (1, 2, 'data', FALSE, 'n', '100.50'),
               (2, 3, 'data', FALSE, 's', 'NaN'),
               (3, 4, 'data', FALSE, 's', 'Infinity'),
               (4, 5, 'data', FALSE, 's', 'N/A'),
               (5, 6, 'data', FALSE, 'n', '250.25'),
               (6, 7, 'data', FALSE, 's', '$1,000.00');",
        )
        .unwrap();
        let cat = DatasetCatalog {
            sheets: vec![SheetCatalogEntry {
                sheet_id: 1,
                workbook_id: 1,
                workbook_name: "wb.xlsx".into(),
                sheet_name: "S1".into(),
                sheet_index: 0,
                sheet_state: "visible".into(),
                has_header_row: true,
                header_start_row: Some(1),
                header_end_row: Some(1),
                data_start_row: 2,
                raw_table_name: "t".into(),
                data_view_name: "t".into(),
                gl_view_name: None,
                parquet_glob: None,
                declared_dimension: None,
                observed_rows: 5,
                data_rows: 5,
                column_count: 1,
                non_empty_cell_count: 5,
                validation_status: "PASS".into(),
                unsupported_features: vec![],
                header_signature: String::new(),
                import_error: None,
                columns: vec![DynamicColumn {
                    col_pos: 0,
                    excel_letter: "A".into(),
                    internal_id: "col_0001".into(),
                    original_header: Some("AMT".into()),
                    display_header: "AMT".into(),
                    multi_header_parts: vec![],
                    is_blank_header: false,
                    is_duplicate_header: false,
                    duplicate_occurrence: 0,
                    inferred_kind: ColumnKind::Mixed,
                    dominant_num_fmt: None,
                    non_empty_count: 5,
                    numeric_count: 2,
                    optional_gl_role: None,
                }],
            }],
            ..Default::default()
        };
        let target = ActiveDatasetTarget::Sheet {
            sheet_id: 1,
            raw_mode: false,
        };
        let sum = query_dataset_summary(
            &conn,
            &cat,
            &target,
            &GridFilter::default(),
            &ManualTotalsRequest {
                sum_cols: vec!["col_0001".to_string()],
                net_pair: None,
            },
        )
        .unwrap();
        assert!((sum.stats.column_sums[0].sum - 1350.75).abs() < 1e-9);
        assert_eq!(sum.stats.column_sums[0].numeric_count, 3);
        assert_eq!(sum.stats.column_sums[0].skipped_non_numeric, 3);

        let rstats = query_range_stats(
            &conn,
            &cat,
            &target,
            &GridFilter::default(),
            None,
            CellRange {
                r_min: 0,
                r_max: 5,
                c_min: 0,
                c_max: 0,
            },
        )
        .unwrap();
        assert_eq!(rstats.count, 6);
        assert_eq!(rstats.numeric_count, 2);
        assert!((rstats.sum - 350.75).abs() < 1e-9);
    }

    #[test]
    fn extracts_escaped_sql_string_literal_and_missing_db_does_not_create_file() {
        let extracted = extract_first_sql_string_literal(
            "['C:/Client''s Data/shards/sheets/sheet_000001/part_0000.parquet']",
        );
        assert_eq!(
            extracted.as_deref(),
            Some("C:/Client's Data/shards/sheets/sheet_000001/part_0000.parquet")
        );

        let missing = std::env::temp_dir().join(format!("rustd_missing_{}.duckdb", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        assert!(open_dataset_connection(&missing).is_err());
        assert!(!missing.exists());
    }
}
