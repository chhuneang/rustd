use anyhow::{bail, Context, Result};
use duckdb::{types::Value as DuckValue, Connection, ToSql};
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use crate::cleaner::{parse_clean_date_str, parse_clean_number_str, DateParse, NumericParse};
use crate::grid_selection::{CellRange, SelectionStats};
use crate::schema::{GlRow, GridColumn};

/// Excel-style per-column filter (text search, distinct value checklist, min/max range, non-zero).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnFilter {
    pub text_contains: String,
    pub selected_values: Option<Vec<String>>,
    pub include_blanks: bool,
    pub min_val: String,
    pub max_val: String,
    pub non_zero_only: bool,
}

impl ColumnFilter {
    pub fn is_empty(&self) -> bool {
        self.text_contains.trim().is_empty()
            && self.selected_values.is_none()
            && self.min_val.trim().is_empty()
            && self.max_val.trim().is_empty()
            && !self.non_zero_only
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
        parts.join(", ")
    }
}

/// Filter parameters applied to DuckDB queries in the Grid View.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GridFilter {
    pub quick_search: String,
    pub columns: HashMap<GridColumn, ColumnFilter>,
}

impl GridFilter {
    pub fn is_empty(&self) -> bool {
        self.quick_search.trim().is_empty()
            && self.columns.values().all(ColumnFilter::is_empty)
    }

    pub fn has_column_filter(&self, col: GridColumn) -> bool {
        self.columns
            .get(&col)
            .is_some_and(|cf| !cf.is_empty())
    }

    pub fn clear_column(&mut self, col: GridColumn) {
        self.columns.remove(&col);
    }

    /// Returns a clone excluding `col`'s filter so distinct-value dropdowns reflect other filters.
    pub fn without_column(&self, col: GridColumn) -> Self {
        let mut cloned = self.clone();
        cloned.columns.remove(&col);
        cloned
    }
}

/// Active sort column and direction (mapped strictly via `GridColumn::sql_name`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortSpec {
    pub col: GridColumn,
    pub ascending: bool,
}

/// Live aggregate totals for the currently filtered GL dataset.
#[derive(Debug, Clone, Copy, Default)]
pub struct SummaryStats {
    pub row_count: i64,
    pub sum_debit: f64,
    pub sum_credit: f64,
    pub net: f64,
}

#[derive(Debug, Clone)]
pub struct SummaryResult {
    pub stats: SummaryStats,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone)]
pub struct SliceResult {
    pub rows: Vec<GlRow>,
    pub elapsed_ms: f64,
}

/// One distinct value + occurrence count returned for an Excel-style column filter dropdown.
#[derive(Debug, Clone)]
pub struct DistinctValueItem {
    pub value: Option<String>,
    pub count: i64,
}

/// Single cell edit applied by Ctrl+V paste or reverted by Ctrl+Z undo.
#[derive(Debug, Clone)]
pub struct CellEdit {
    pub row_id: i64,
    pub col: GridColumn,
    pub old_raw: String,
    pub new_raw: String,
}

/// Safely drops `gl_entries` regardless of whether it is currently a table or a view.
pub fn drop_gl_entries_any(conn: &Connection) -> Result<()> {
    let table_type: Option<String> = conn
        .query_row(
            "SELECT table_type FROM information_schema.tables WHERE table_name = 'gl_entries' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .ok();
    match table_type.as_deref() {
        Some("VIEW") => conn
            .execute_batch("DROP VIEW IF EXISTS gl_entries;")
            .context("dropping existing gl_entries view")?,
        Some(_) => conn
            .execute_batch("DROP TABLE IF EXISTS gl_entries;")
            .context("dropping existing gl_entries table")?,
        None => {}
    }
    Ok(())
}

/// Returns true if `gl_entries` is a writable DuckDB base table (not a read-only Parquet view).
pub fn is_writable_table(conn: &Connection) -> bool {
    let table_type: Option<String> = conn
        .query_row(
            "SELECT table_type FROM information_schema.tables WHERE table_name = 'gl_entries' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .ok();
    matches!(table_type.as_deref(), Some("BASE TABLE"))
}

/// Recreates the canonical `gl_entries` table in DuckDB.
pub fn create_gl_table(conn: &Connection) -> Result<()> {
    drop_gl_entries_any(conn)?;
    conn.execute_batch(
        "CREATE TABLE gl_entries (
             row_id       BIGINT NOT NULL,
             posting_date VARCHAR,
             journal_id   VARCHAR,
             account_code VARCHAR,
             account_name VARCHAR,
             cost_center  VARCHAR,
             currency     VARCHAR,
             debit        DOUBLE,
             credit       DOUBLE,
             fx_rate      DOUBLE,
             memo         VARCHAR,
             source_file  VARCHAR NOT NULL,
             sheet_name   VARCHAR NOT NULL,
             row_num      BIGINT NOT NULL
         );",
    )
    .context("creating gl_entries table")?;
    Ok(())
}

/// Opens either a `.duckdb` database file or mounts a `.parquet` file via DuckDB `read_parquet`.
pub fn open_dataset_connection(path: &Path) -> Result<Connection> {
    let is_parquet = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("parquet"));

    let conn = if is_parquet {
        let c = Connection::open_in_memory().context("opening in-memory DuckDB for Parquet")?;
        let escaped = path.to_string_lossy().replace('\'', "''");
        c.execute_batch(&format!(
            "CREATE VIEW gl_entries AS SELECT * FROM read_parquet('{escaped}', union_by_name=true);"
        ))
        .with_context(|| format!("mounting Parquet dataset {}", path.display()))?;
        c
    } else {
        Connection::open(path)
            .with_context(|| format!("opening DuckDB database {}", path.display()))?
    };

    conn.execute_batch("SELECT 1 FROM gl_entries LIMIT 1;")
        .with_context(|| format!("verifying gl_entries in {}", path.display()))?;
    Ok(conn)
}

/// Builds a strictly parameterized SQL `WHERE` clause from the active `GridFilter`.
pub fn build_where_clause(filter: &GridFilter) -> (String, Vec<DuckValue>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<DuckValue> = Vec::new();

    let quick = filter.quick_search.trim();
    if !quick.is_empty() {
        let pat = format!("%{quick}%");
        clauses.push(
            "(account_code ILIKE ? OR account_name ILIKE ? OR memo ILIKE ? OR journal_id ILIKE ? OR cost_center ILIKE ? OR currency ILIKE ? OR source_file ILIKE ?)"
                .to_string(),
        );
        for _ in 0..7 {
            params.push(DuckValue::Text(pat.clone()));
        }
    }

    for &col in &GridColumn::ALL {
        let Some(cf) = filter.columns.get(&col) else {
            continue;
        };
        if cf.is_empty() {
            continue;
        }
        let sql_col = col.sql_name();

        let text = cf.text_contains.trim();
        if !text.is_empty() {
            clauses.push(format!("CAST({sql_col} AS VARCHAR) ILIKE ?"));
            params.push(DuckValue::Text(format!("%{text}%")));
        }

        if let Some(vals) = &cf.selected_values {
            let mut sub_parts: Vec<String> = Vec::new();
            if !vals.is_empty() {
                let placeholders = std::iter::repeat("?")
                    .take(vals.len())
                    .collect::<Vec<_>>()
                    .join(",");
                sub_parts.push(format!("CAST({sql_col} AS VARCHAR) IN ({placeholders})"));
                for v in vals {
                    params.push(DuckValue::Text(v.clone()));
                }
            }
            if cf.include_blanks {
                if col.is_numeric() {
                    sub_parts.push(format!("{sql_col} IS NULL"));
                } else {
                    sub_parts.push(format!("({sql_col} IS NULL OR {sql_col} = '')"));
                }
            }
            if sub_parts.is_empty() {
                clauses.push("1 = 0".to_string());
            } else {
                clauses.push(format!("({})", sub_parts.join(" OR ")));
            }
        }

        let min_v = cf.min_val.trim();
        if !min_v.is_empty() {
            if col.is_numeric() {
                if let Ok(num) = min_v.replace(',', "").parse::<f64>() {
                    clauses.push(format!("{sql_col} >= ?"));
                    params.push(DuckValue::Double(num));
                }
            } else {
                clauses.push(format!("CAST({sql_col} AS VARCHAR) >= ?"));
                params.push(DuckValue::Text(min_v.to_string()));
            }
        }

        let max_v = cf.max_val.trim();
        if !max_v.is_empty() {
            if col.is_numeric() {
                if let Ok(num) = max_v.replace(',', "").parse::<f64>() {
                    clauses.push(format!("{sql_col} <= ?"));
                    params.push(DuckValue::Double(num));
                }
            } else {
                clauses.push(format!("CAST({sql_col} AS VARCHAR) <= ?"));
                params.push(DuckValue::Text(max_v.to_string()));
            }
        }

        if cf.non_zero_only && col.is_numeric() {
            clauses.push(format!("({sql_col} IS NOT NULL AND {sql_col} != 0)"));
        }
    }

    if clauses.is_empty() {
        (String::new(), params)
    } else {
        (format!("WHERE {}", clauses.join(" AND ")), params)
    }
}

fn order_by_clause(sort: Option<SortSpec>) -> String {
    match sort {
        Some(s) => {
            let dir = if s.ascending { "ASC" } else { "DESC" };
            let col = s.col.sql_name();
            if s.col == GridColumn::RowId {
                format!("ORDER BY row_id {dir}")
            } else {
                format!("ORDER BY {col} {dir} NULLS LAST, row_id ASC")
            }
        }
        None => "ORDER BY row_id ASC".to_string(),
    }
}

fn as_sql_refs(values: &[DuckValue]) -> Vec<&dyn ToSql> {
    values.iter().map(|v| v as &dyn ToSql).collect()
}

fn row_from_duck(row: &duckdb::Row<'_>) -> duckdb::Result<GlRow> {
    Ok(GlRow {
        row_id: row.get(0)?,
        posting_date: row.get(1)?,
        journal_id: row.get(2)?,
        account_code: row.get(3)?,
        account_name: row.get(4)?,
        cost_center: row.get(5)?,
        currency: row.get(6)?,
        debit: row.get(7)?,
        credit: row.get(8)?,
        fx_rate: row.get(9)?,
        memo: row.get(10)?,
        source_file: row.get(11)?,
        sheet_name: row.get(12)?,
        row_num: row.get(13)?,
    })
}

const SELECT_COLS: &str = "row_id, posting_date, journal_id, account_code, account_name, cost_center, currency, debit, credit, fx_rate, memo, source_file, sheet_name, row_num";

/// Computes `COUNT(*)`, `SUM(debit)`, `SUM(credit)`, and net difference on the active filter.
pub fn query_summary(conn: &Connection, filter: &GridFilter) -> Result<SummaryResult> {
    let t0 = Instant::now();
    let (where_sql, params) = build_where_clause(filter);
    let sql = format!(
        "SELECT COUNT(*)::BIGINT, COALESCE(SUM(debit), 0.0)::DOUBLE, COALESCE(SUM(credit), 0.0)::DOUBLE FROM gl_entries {where_sql}"
    );
    let refs = as_sql_refs(&params);
    let mut stmt = conn.prepare(&sql).context("preparing summary query")?;
    let stats = stmt
        .query_row(refs.as_slice(), |r| {
            let row_count: i64 = r.get(0)?;
            let sum_debit: f64 = r.get(1)?;
            let sum_credit: f64 = r.get(2)?;
            Ok(SummaryStats {
                row_count,
                sum_debit,
                sum_credit,
                net: sum_debit - sum_credit,
            })
        })
        .context("running summary query")?;
    Ok(SummaryResult {
        stats,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Fetches a virtualized viewport slice from DuckDB using `LIMIT`/`OFFSET`.
pub fn query_slice(
    conn: &Connection,
    filter: &GridFilter,
    sort: Option<SortSpec>,
    offset: usize,
    limit: usize,
) -> Result<SliceResult> {
    let t0 = Instant::now();
    let (where_sql, mut params) = build_where_clause(filter);
    let order_sql = order_by_clause(sort);
    let sql = format!(
        "SELECT {SELECT_COLS} FROM gl_entries {where_sql} {order_sql} LIMIT ? OFFSET ?"
    );
    params.push(DuckValue::BigInt(limit as i64));
    params.push(DuckValue::BigInt(offset as i64));

    let refs = as_sql_refs(&params);
    let mut stmt = conn.prepare(&sql).context("preparing slice query")?;
    let mut rows_iter = stmt.query(refs.as_slice()).context("running slice query")?;
    let mut rows = Vec::with_capacity(limit.min(1024));
    while let Some(r) = rows_iter.next().context("reading slice row")? {
        rows.push(row_from_duck(r).context("decoding GlRow")?);
    }
    Ok(SliceResult {
        rows,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Queries top distinct values + counts for an Excel-style column filter dropdown.
pub fn query_distinct_values(
    conn: &Connection,
    filter: &GridFilter,
    col: GridColumn,
    search_text: &str,
    limit: usize,
) -> Result<Vec<DistinctValueItem>> {
    let base_filter = filter.without_column(col);
    let (mut where_sql, mut params) = build_where_clause(&base_filter);
    let sql_col = col.sql_name();

    let s = search_text.trim();
    if !s.is_empty() {
        let extra = format!("CAST({sql_col} AS VARCHAR) ILIKE ?");
        if where_sql.is_empty() {
            where_sql = format!("WHERE {extra}");
        } else {
            where_sql.push_str(&format!(" AND {extra}"));
        }
        params.push(DuckValue::Text(format!("%{s}%")));
    }

    let sql = format!(
        "SELECT NULLIF(CAST({sql_col} AS VARCHAR), '') AS v, COUNT(*)::BIGINT AS cnt \
         FROM gl_entries {where_sql} \
         GROUP BY 1 \
         ORDER BY cnt DESC, v ASC NULLS FIRST \
         LIMIT ?"
    );
    params.push(DuckValue::BigInt(limit as i64));

    let refs = as_sql_refs(&params);
    let mut stmt = conn.prepare(&sql).context("preparing distinct query")?;
    let mut iter = stmt.query(refs.as_slice()).context("running distinct query")?;
    let mut out = Vec::new();
    while let Some(r) = iter.next().context("reading distinct item")? {
        let value: Option<String> = r.get(0)?;
        let count: i64 = r.get(1)?;
        out.push(DistinctValueItem { value, count });
    }
    Ok(out)
}

/// Computes exact `Count` and `Sum` in DuckDB when a drag selection spans beyond the viewport cache.
pub fn query_range_stats(
    conn: &Connection,
    filter: &GridFilter,
    sort: Option<SortSpec>,
    range: CellRange,
) -> Result<SelectionStats> {
    let row_span = range.r_max.saturating_sub(range.r_min) + 1;
    let (where_sql, mut params) = build_where_clause(filter);
    let order_sql = order_by_clause(sort);

    let mut count_exprs = Vec::new();
    let mut num_count_exprs = Vec::new();
    let mut sum_exprs = Vec::new();

    for c in range.c_min..=range.c_max {
        let Some(&col) = GridColumn::ALL.get(c) else {
            continue;
        };
        let sc = col.sql_name();
        if matches!(col, GridColumn::RowId | GridColumn::RowNum) {
            count_exprs.push("COUNT(*)".to_string());
        } else if col.is_numeric() {
            count_exprs.push(format!("COUNT({sc})"));
        } else {
            count_exprs.push(format!(
                "COALESCE(SUM(CASE WHEN {sc} IS NOT NULL AND {sc} != '' THEN 1 ELSE 0 END), 0)"
            ));
        }

        if col.is_amount() {
            num_count_exprs.push(format!("COUNT({sc})"));
            sum_exprs.push(format!("COALESCE(SUM({sc}), 0.0)"));
        }
    }

    let count_sql = if count_exprs.is_empty() {
        "0".to_string()
    } else {
        count_exprs.join(" + ")
    };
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
            SELECT {SELECT_COLS} FROM gl_entries {where_sql} {order_sql} LIMIT ? OFFSET ? \
         ) \
         SELECT ({count_sql})::BIGINT, ({num_count_sql})::BIGINT, ({sum_sql})::DOUBLE FROM sliced"
    );
    params.push(DuckValue::BigInt(row_span as i64));
    params.push(DuckValue::BigInt(range.r_min as i64));

    let refs = as_sql_refs(&params);
    let mut stmt = conn.prepare(&sql).context("preparing range stats query")?;
    let (count, numeric_count, sum): (i64, i64, f64) = stmt
        .query_row(refs.as_slice(), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .context("running range stats query")?;

    Ok(SelectionStats {
        count: count.max(0) as usize,
        numeric_count: numeric_count.max(0) as usize,
        sum,
        has_uncached: false,
    })
}

/// Applies `Ctrl+V` paste (or `Ctrl+Z` undo) cell edits transactionally to a writable DuckDB table.
pub fn apply_cell_edits(conn: &Connection, edits: &[CellEdit]) -> Result<usize> {
    if edits.is_empty() {
        return Ok(0);
    }
    if !is_writable_table(conn) {
        bail!("Dataset is a read-only Parquet view; edits cannot be written to disk.");
    }

    conn.execute_batch("BEGIN TRANSACTION;")
        .context("starting edit transaction")?;

    let mut applied = 0usize;
    let res: Result<()> = (|| {
        for edit in edits {
            if !edit.col.is_editable() {
                continue;
            }
            let sql_col = edit.col.sql_name();
            let sql = format!("UPDATE gl_entries SET {sql_col} = ? WHERE row_id = ?");
            let val = coerce_pasted_value(edit.col, &edit.new_raw)?;
            let params_vec = [val, DuckValue::BigInt(edit.row_id)];
            let refs = as_sql_refs(&params_vec);
            conn.execute(&sql, refs.as_slice())
                .with_context(|| format!("updating {sql_col} for row_id {}", edit.row_id))?;
            applied += 1;
        }
        Ok(())
    })();

    if let Err(err) = res {
        let _ = conn.execute_batch("ROLLBACK;");
        return Err(err);
    }

    conn.execute_batch("COMMIT;")
        .context("committing edit transaction")?;
    Ok(applied)
}

fn coerce_pasted_value(col: GridColumn, raw: &str) -> Result<DuckValue> {
    if col.is_amount() {
        return match parse_clean_number_str(raw) {
            NumericParse::Value(v) => Ok(DuckValue::Double(v)),
            NumericParse::Null => Ok(DuckValue::Null),
            NumericParse::Dirty => bail!(
                "Invalid numeric value '{}' for column {}",
                raw.trim(),
                col.display_name()
            ),
        };
    }

    if col.is_date() {
        return match parse_clean_date_str(raw) {
            DateParse::Normalized(d) => Ok(DuckValue::Text(d)),
            DateParse::Null => Ok(DuckValue::Null),
            DateParse::Dirty(Some(s)) => Ok(DuckValue::Text(s)),
            DateParse::Dirty(None) => Ok(DuckValue::Null),
        };
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Ok(DuckValue::Null)
    } else if matches!(col, GridColumn::Currency | GridColumn::CostCenter) {
        Ok(DuckValue::Text(trimmed.to_ascii_uppercase()))
    } else {
        Ok(DuckValue::Text(trimmed.to_string()))
    }
}

/// Streams the filtered & sorted query result directly into a CSV file with full numeric precision.
pub fn export_filtered_csv(
    conn: &Connection,
    filter: &GridFilter,
    sort: Option<SortSpec>,
    path: &Path,
) -> Result<u64> {
    let (where_sql, params) = build_where_clause(filter);
    let order_sql = order_by_clause(sort);
    let sql = format!("SELECT {SELECT_COLS} FROM gl_entries {where_sql} {order_sql}");
    let refs = as_sql_refs(&params);

    let mut stmt = conn.prepare(&sql).context("preparing CSV export query")?;
    let mut rows_iter = stmt.query(refs.as_slice()).context("running CSV export")?;
    let mut wtr = csv::Writer::from_path(path).context("creating CSV writer")?;

    let header: Vec<&str> = GridColumn::ALL.iter().map(|c| c.sql_name()).collect();
    wtr.write_record(&header).context("writing CSV header")?;

    let mut count = 0u64;
    let mut record = Vec::with_capacity(GridColumn::ALL.len());
    while let Some(r) = rows_iter.next().context("streaming CSV row")? {
        let gl = row_from_duck(r).context("decoding CSV row")?;
        record.clear();
        for &col in &GridColumn::ALL {
            record.push(gl.cell_raw(col));
        }
        wtr.write_record(&record).context("writing CSV record")?;
        count += 1;
    }
    wtr.flush().context("flushing CSV writer")?;
    Ok(count)
}

/// Streams the filtered & sorted query result into an `.xlsx` workbook,
/// preserving full numeric precision and capping at Excel's 1,048,575 data-row limit.
pub fn export_filtered_xlsx(
    conn: &Connection,
    filter: &GridFilter,
    sort: Option<SortSpec>,
    path: &Path,
) -> Result<(u64, bool)> {
    const EXCEL_MAX_DATA_ROWS: u32 = 1_048_575;

    let (where_sql, params) = build_where_clause(filter);
    let order_sql = order_by_clause(sort);
    let sql = format!("SELECT {SELECT_COLS} FROM gl_entries {where_sql} {order_sql}");
    let refs = as_sql_refs(&params);

    let mut stmt = conn.prepare(&sql).context("preparing XLSX export query")?;
    let mut rows_iter = stmt.query(refs.as_slice()).context("running XLSX export")?;

    let mut wb = rust_xlsxwriter::Workbook::new();
    let ws = wb.add_worksheet();
    ws.set_name("GL_Filtered").context("naming XLSX worksheet")?;

    let header_fmt = rust_xlsxwriter::Format::new().set_bold();
    for (c_idx, &col) in GridColumn::ALL.iter().enumerate() {
        ws.write_string_with_format(0, c_idx as u16, col.display_name(), &header_fmt)
            .context("writing XLSX header")?;
    }

    let mut row_idx: u32 = 1;
    let mut written: u64 = 0;
    let mut truncated = false;

    while let Some(r) = rows_iter.next().context("streaming XLSX row")? {
        if written >= EXCEL_MAX_DATA_ROWS as u64 {
            truncated = true;
            break;
        }
        let gl = row_from_duck(r).context("decoding XLSX row")?;
        write_xlsx_row(ws, row_idx, &gl)?;
        row_idx += 1;
        written += 1;
    }

    wb.save(path).context("saving exported .xlsx workbook")?;
    Ok((written, truncated))
}

fn write_xlsx_row(ws: &mut rust_xlsxwriter::Worksheet, r: u32, gl: &GlRow) -> Result<()> {
    ws.write_number(r, 0, gl.row_id as f64)?;
    if let Some(v) = &gl.posting_date {
        ws.write_string(r, 1, v)?;
    }
    if let Some(v) = &gl.journal_id {
        ws.write_string(r, 2, v)?;
    }
    if let Some(v) = &gl.account_code {
        ws.write_string(r, 3, v)?;
    }
    if let Some(v) = &gl.account_name {
        ws.write_string(r, 4, v)?;
    }
    if let Some(v) = &gl.cost_center {
        ws.write_string(r, 5, v)?;
    }
    if let Some(v) = &gl.currency {
        ws.write_string(r, 6, v)?;
    }
    if let Some(v) = gl.debit {
        ws.write_number(r, 7, v)?;
    }
    if let Some(v) = gl.credit {
        ws.write_number(r, 8, v)?;
    }
    if let Some(v) = gl.fx_rate {
        ws.write_number(r, 9, v)?;
    }
    if let Some(v) = &gl.memo {
        ws.write_string(r, 10, v)?;
    }
    ws.write_string(r, 11, &gl.source_file)?;
    ws.write_string(r, 12, &gl.sheet_name)?;
    ws.write_number(r, 13, gl.row_num as f64)?;
    Ok(())
}
