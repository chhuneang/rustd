use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fmt;

use crate::xlsx_stream::CellType;

/// Optional General Ledger analysis roles that can be mapped onto any imported column
/// via derived views without modifying or dropping raw source columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalCol {
    PostingDate,
    JournalId,
    AccountCode,
    AccountName,
    CostCenter,
    Currency,
    Debit,
    Credit,
    FxRate,
    Memo,
}

impl CanonicalCol {
    pub const ALL: [CanonicalCol; 10] = [
        Self::PostingDate,
        Self::JournalId,
        Self::AccountCode,
        Self::AccountName,
        Self::CostCenter,
        Self::Currency,
        Self::Debit,
        Self::Credit,
        Self::FxRate,
        Self::Memo,
    ];

    pub fn sql_name(self) -> &'static str {
        match self {
            Self::PostingDate => "posting_date",
            Self::JournalId => "journal_id",
            Self::AccountCode => "account_code",
            Self::AccountName => "account_name",
            Self::CostCenter => "cost_center",
            Self::Currency => "currency",
            Self::Debit => "debit",
            Self::Credit => "credit",
            Self::FxRate => "fx_rate",
            Self::Memo => "memo",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::PostingDate => "Posting Date",
            Self::JournalId => "Journal ID",
            Self::AccountCode => "Account Code",
            Self::AccountName => "Account Name",
            Self::CostCenter => "Cost Center",
            Self::Currency => "Currency",
            Self::Debit => "Debit",
            Self::Credit => "Credit",
            Self::FxRate => "FX Rate",
            Self::Memo => "Memo",
        }
    }

    pub fn from_sql_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.sql_name() == name)
    }
}

impl fmt::Display for CanonicalCol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Inferred dominant data kind for a column (used only for display alignment & UI hints; raw storage is lossless).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ColumnKind {
    #[default]
    Text,
    Number,
    Date,
    Boolean,
    Mixed,
    Empty,
}

impl ColumnKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::Date => "date",
            Self::Boolean => "boolean",
            Self::Mixed => "mixed",
            Self::Empty => "empty",
        }
    }

    pub fn from_storage_str(s: &str) -> Self {
        match s {
            "number" => Self::Number,
            "date" => Self::Date,
            "boolean" => Self::Boolean,
            "mixed" => Self::Mixed,
            "empty" => Self::Empty,
            _ => Self::Text,
        }
    }

    pub fn is_numeric(self) -> bool {
        matches!(self, Self::Number)
    }

    pub fn is_date(self) -> bool {
        matches!(self, Self::Date)
    }
}

/// Dynamic column metadata stored per worksheet in `_rustd_columns`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DynamicColumn {
    pub col_pos: usize,
    pub excel_letter: String,
    pub internal_id: String,
    pub original_header: Option<String>,
    pub display_header: String,
    pub multi_header_parts: Vec<String>,
    pub is_blank_header: bool,
    pub is_duplicate_header: bool,
    pub duplicate_occurrence: usize,
    pub inferred_kind: ColumnKind,
    pub dominant_num_fmt: Option<String>,
    pub non_empty_count: u64,
    pub numeric_count: u64,
    pub optional_gl_role: Option<CanonicalCol>,
}

impl DynamicColumn {
    pub fn default_width(&self) -> f32 {
        let hdr_len = self.display_header.chars().count();
        let base = (hdr_len as f32 * 8.0 + 36.0).clamp(96.0, 260.0);
        if self.inferred_kind == ColumnKind::Number {
            base.max(120.0)
        } else if self.inferred_kind == ColumnKind::Date {
            base.max(118.0)
        } else {
            base
        }
    }
}

/// Workbook metadata loaded from `_rustd_workbooks`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkbookCatalogEntry {
    pub workbook_id: i64,
    pub filename: String,
    pub file_path: String,
    pub file_size: u64,
    pub date_system: String,
    pub sheet_count: usize,
}

/// Worksheet logical dataset entry loaded from `_rustd_sheets` + `_rustd_columns`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SheetCatalogEntry {
    pub sheet_id: i64,
    pub workbook_id: i64,
    pub workbook_name: String,
    pub sheet_name: String,
    pub sheet_index: usize,
    pub sheet_state: String,
    pub has_header_row: bool,
    pub header_start_row: Option<u64>,
    pub header_end_row: Option<u64>,
    pub data_start_row: u64,
    pub raw_table_name: String,
    pub data_view_name: String,
    pub gl_view_name: Option<String>,
    pub parquet_glob: Option<String>,
    pub declared_dimension: Option<String>,
    pub observed_rows: u64,
    pub data_rows: u64,
    pub column_count: usize,
    pub non_empty_cell_count: u64,
    pub validation_status: String,
    pub unsupported_features: Vec<String>,
    pub header_signature: String,
    pub import_error: Option<String>,
    pub columns: Vec<DynamicColumn>,
}

/// Optional combined view of worksheets sharing an identical ordered header sequence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaGroupEntry {
    pub group_id: i64,
    pub group_name: String,
    pub header_signature: String,
    pub sheet_ids: Vec<i64>,
    pub sheet_count: usize,
    pub column_count: usize,
    pub view_name: String,
    pub columns: Vec<DynamicColumn>,
}

/// Full catalog of an opened DuckDB / Parquet dataset.
#[derive(Debug, Clone, Default)]
pub struct DatasetCatalog {
    pub import_status: String,
    pub output_format: String,
    pub is_legacy_or_external: bool,
    pub workbooks: Vec<WorkbookCatalogEntry>,
    pub sheets: Vec<SheetCatalogEntry>,
    pub schema_groups: Vec<SchemaGroupEntry>,
    pub external_tables: Vec<String>,
}

impl DatasetCatalog {
    pub fn find_sheet(&self, sheet_id: i64) -> Option<&SheetCatalogEntry> {
        self.sheets.iter().find(|s| s.sheet_id == sheet_id)
    }

    pub fn find_group(&self, group_id: i64) -> Option<&SchemaGroupEntry> {
        self.schema_groups.iter().find(|g| g.group_id == group_id)
    }
}

/// Active logical dataset selected in the Grid View explorer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveDatasetTarget {
    Sheet { sheet_id: i64, raw_mode: bool },
    CombinedGroup { group_id: i64 },
    ExternalTable { table_name: String },
}

/// Virtualized grid row containing only the fetched column window (and metadata).
#[derive(Debug, Clone, Default)]
pub struct GridRow {
    pub row_id: i64,
    pub excel_row: i64,
    pub row_kind: String,
    pub is_blank_row: bool,
    pub cell_types: String,
    pub source_workbook: Option<String>,
    pub source_sheet: Option<String>,
    pub values: Vec<Option<String>>,
}

impl GridRow {
    /// Decodes the cell type & formula flag at 0-based Excel column position `col_pos`.
    pub fn cell_type_at(&self, col_pos: usize) -> (CellType, bool) {
        self.cell_types
            .as_bytes()
            .get(col_pos)
            .map(|&b| CellType::from_code(b as char))
            .unwrap_or((CellType::Empty, false))
    }

    /// Returns true if cell `val_idx` in `self.values` has non-empty content.
    pub fn has_content(&self, val_idx: usize) -> bool {
        self.values
            .get(val_idx)
            .and_then(|v| v.as_deref())
            .is_some_and(|s| !s.is_empty())
    }

    /// Parses numeric value from cell `val_idx` when cell is a number (or numeric string) for selection `Sum`.
    pub fn numeric_value(&self, val_idx: usize, col_pos: usize) -> Option<f64> {
        let raw = self.values.get(val_idx)?.as_deref()?;
        let (ct, _) = self.cell_type_at(col_pos);
        if matches!(ct, CellType::Date | CellType::Bool | CellType::Error) {
            return None;
        }
        // Only treat text/empty-typed cells as summable if `ct == CellType::Number` OR strict numeric text
        // (never strip/mutate raw value; used purely for live Excel-style status bar sum!).
        if ct == CellType::Number || self.cell_types.is_empty() {
            raw.trim().parse::<f64>().ok().filter(|v| v.is_finite())
        } else {
            None
        }
    }
}

/// Detailed cell metadata displayed in the Grid View Formula & Cell Inspector bar.
#[derive(Debug, Clone, Default)]
pub struct CellInspectorInfo {
    pub excel_row: i64,
    pub col_pos: usize,
    pub excel_coord: String,
    pub internal_id: String,
    pub display_header: String,
    pub raw_value: Option<String>,
    pub cell_type_label: String,
    pub formula_expr: Option<String>,
    pub formula_kind: Option<String>,
    pub number_format: Option<String>,
}

pub fn sanitize_tsv_cell(s: &str) -> String {
    s.replace(['\t', '\r', '\n'], " ")
}

/// Formats a floating-point value preserving full unrounded precision while stripping
/// binary float addition artifacts (e.g. `0.1 + 0.2 -> "0.3"`).
pub fn format_raw_f64(val: f64) -> String {
    if !val.is_finite() {
        return String::new();
    }
    let clean = if val.abs() < 1e15 && val != 0.0 {
        let rounded = (val * 1e10).round() / 1e10;
        let tol = val.abs() * 1e-12;
        if (val - rounded).abs() <= tol {
            rounded
        } else {
            val
        }
    } else {
        val
    };
    if clean == 0.0 {
        return "0".to_string();
    }
    clean.to_string()
}

/// Visually hides IEEE-754 binary float noise (e.g. `34.98999999999999` -> `34.99`)
/// for optional display formatting ONLY — never alters stored values, exports, or clipboard copy.
pub fn format_clean_excel_number(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Cow::Borrowed(raw);
    }
    let unsigned = trimmed.strip_prefix(['-', '+']).unwrap_or(trimmed);
    if unsigned.len() >= 2 && unsigned.starts_with('0') && !unsigned.starts_with("0.") {
        return Cow::Borrowed(raw);
    }
    let has_sci = trimmed.contains(['e', 'E']);
    if !has_sci {
        let Some((_, frac)) = trimmed.split_once('.') else {
            return Cow::Borrowed(raw);
        };
        if frac.len() < 8 {
            return Cow::Borrowed(raw);
        }
    }
    let Ok(val) = trimmed.parse::<f64>() else {
        return Cow::Borrowed(raw);
    };
    if !val.is_finite() || val == 0.0 || val.abs() >= 1e15 {
        return Cow::Borrowed(raw);
    }
    let rel_tol = val.abs() * 1e-12;
    for d in 0..=10 {
        let factor = 10_f64.powi(d);
        let rounded = (val * factor).round() / factor;
        let step_tol = 10_f64.powi(-d) * 1e-5;
        if (val - rounded).abs() <= rel_tol.min(step_tol) {
            let mut s = format!("{:.*}", d as usize, rounded);
            if s.contains('.') {
                while s.ends_with('0') {
                    s.pop();
                }
                if s.ends_with('.') {
                    s.pop();
                }
            }
            if s == "-0" {
                s = "0".to_string();
            }
            return Cow::Owned(s);
        }
    }
    Cow::Borrowed(raw)
}

/// Formats numbers with comma thousands separators and 2 decimal places for UI totals.
pub fn format_money(val: f64) -> String {
    let neg = val < 0.0;
    let abs = val.abs();
    let s = format!("{abs:.2}");
    if s == "0.00" {
        return s;
    }
    let Some((int_part, frac_part)) = s.split_once('.') else {
        return s;
    };
    let mut grouped = String::with_capacity(int_part.len() + int_part.len() / 3 + 4);
    for (idx, ch) in int_part.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let int_fmt: String = grouped.chars().rev().collect();
    if neg {
        format!("-{int_fmt}.{frac_part}")
    } else {
        format!("{int_fmt}.{frac_part}")
    }
}

/// Formats integer counts with comma thousands separators.
pub fn format_count(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let out: String = grouped.chars().rev().collect();
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

/// Normalizes a raw spreadsheet header into a space-delimited lowercase token for optional GL role hints.
/// NEVER used to alter or rename stored client column headers.
pub fn normalize_header_token(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.trim().chars() {
        let mapped = match ch {
            '_' | '-' | '.' | '/' | '\\' | '#' | '&' | '(' | ')' | ':' | ',' => ' ',
            _ => ch,
        };
        if mapped.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lc in mapped.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// Suggests an optional GL analysis role from a header name. Never mandatory and never alters raw data.
pub fn map_header(raw: &str) -> Option<CanonicalCol> {
    let tok = normalize_header_token(raw);
    if tok.is_empty() {
        return None;
    }

    match tok.as_str() {
        "posting date" | "post date" | "posting dt" | "post dt" | "budat" | "gl date"
        | "accounting date" | "effective date" | "doc date" | "document date"
        | "transaction date" | "trans date" | "trx date" | "trn dt" | "entry date" | "date"
        | "period date" | "value date" => Some(CanonicalCol::PostingDate),

        "journal id" | "journal no" | "journal num" | "journal number" | "journal entry" | "je"
        | "je no" | "je id" | "je number" | "je ref" | "doc no" | "doc num" | "doc number"
        | "document no" | "document number" | "belnr" | "voucher" | "voucher no" | "voucher id"
        | "batch id" | "trx id" | "transaction id" | "trn ref no" | "ref no" | "reference" => {
            Some(CanonicalCol::JournalId)
        }

        "account code" | "acct code" | "account no" | "account num" | "account number"
        | "acct no" | "acct num" | "acct number" | "acct" | "account id" | "gl account"
        | "gl acct" | "gl code" | "hkont" | "saknr" | "coa code" | "ac no" | "account" => {
            Some(CanonicalCol::AccountCode)
        }

        "account name"
        | "acct name"
        | "account description"
        | "acct description"
        | "account desc"
        | "acct desc"
        | "gl account name"
        | "gl description"
        | "account title"
        | "ac desc"
        | "txt50"
        | "txt20" => Some(CanonicalCol::AccountName),

        "cost center" | "cost centre" | "costcenter" | "cost ctr" | "cc" | "cc code" | "kostl"
        | "department" | "dept" | "dept code" | "dept cc" | "profit center" | "business unit"
        | "segment" => Some(CanonicalCol::CostCenter),

        "currency" | "curr" | "ccy" | "currency code" | "curr code" | "waers" | "doc currency"
        | "trans currency" | "trx currency" => Some(CanonicalCol::Currency),

        "debit" | "dr" | "debit amt" | "debit amount" | "dr amt" | "dr amount" | "debit local"
        | "debit doc" | "soll" | "debits" | "debit value" => Some(CanonicalCol::Debit),

        "credit" | "cr" | "credit amt" | "credit amount" | "cr amt" | "cr amount"
        | "credit local" | "credit doc" | "haben" | "credits" | "credit value" => {
            Some(CanonicalCol::Credit)
        }

        "fx rate" | "fx" | "exchange rate" | "exch rate" | "ex rate" | "rate" | "kursf"
        | "ukurs" | "conversion rate" => Some(CanonicalCol::FxRate),

        "memo" | "description" | "desc" | "narration" | "narrative" | "line description"
        | "line memo" | "journal memo" | "sgtxt" | "particulars" | "remarks" | "comment"
        | "comments" | "notes" | "note" | "details" | "item text" | "line text" => {
            Some(CanonicalCol::Memo)
        }

        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_optional_gl_hints_without_requiring_them() {
        assert_eq!(map_header("Post_Date"), Some(CanonicalCol::PostingDate));
        assert_eq!(map_header("TRN_DT"), Some(CanonicalCol::PostingDate));
        assert_eq!(map_header("AC_NO"), Some(CanonicalCol::AccountCode));
        assert_eq!(map_header("Extra Flag"), None);
    }

    #[test]
    fn formats_money_counts_and_raw_f64() {
        assert_eq!(format_money(1234567.8), "1,234,567.80");
        assert_eq!(format_money(-42.5), "-42.50");
        assert_eq!(format_money(-0.001), "0.00");
        assert_eq!(format_count(5000000), "5,000,000");
        assert_eq!(format_raw_f64(0.1 + 0.2), "0.3");
        assert_eq!(format_raw_f64(4e-11), "0.00000000004");
        assert_eq!(format_raw_f64(0.12345678904), "0.12345678904");
    }

    #[test]
    fn cleans_ieee754_float_noise_only_for_display() {
        assert_eq!(format_clean_excel_number("34.98999999999999"), "34.99");
        assert_eq!(format_clean_excel_number("32.15999999999999"), "32.16");
        assert_eq!(format_clean_excel_number("100.00000000000001"), "100");
        assert_eq!(format_clean_excel_number("0.30000000000000004"), "0.3");
        assert_eq!(format_clean_excel_number("9.73"), "9.73");
        assert_eq!(format_clean_excel_number("1.2345678901"), "1.2345678901");
        assert_eq!(format_clean_excel_number("00102030"), "00102030");
        assert_eq!(format_clean_excel_number("+00102030"), "+00102030");
        assert_eq!(format_clean_excel_number("-0.00"), "-0.00");
        assert_eq!(
            format_clean_excel_number("0.00000000001"),
            "0.00000000001"
        );
        assert_eq!(format_clean_excel_number("1E-12"), "1E-12");
        assert_eq!(
            format_clean_excel_number("100000.01234567"),
            "100000.01234567"
        );
        assert_eq!(
            format_clean_excel_number("10000000000.01000000"),
            "10000000000.01"
        );
    }
}
