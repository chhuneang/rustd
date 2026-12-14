use serde::{Deserialize, Serialize};
use std::fmt;

/// Canonical General Ledger columns normalized from varied `.xlsx` header names.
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

    /// Core GL fields highlighted with a warning banner when missing from a sheet.
    pub fn is_core_field(self) -> bool {
        matches!(self, Self::PostingDate | Self::Debit | Self::Credit)
    }
}

/// All columns stored in DuckDB/Parquet and displayed in the virtualized grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GridColumn {
    RowId,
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
    SourceFile,
    SheetName,
    RowNum,
}

impl GridColumn {
    pub const ALL: [GridColumn; 14] = [
        Self::RowId,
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
        Self::SourceFile,
        Self::SheetName,
        Self::RowNum,
    ];

    /// Strict SQL column allowlist used in parameterized SELECT / ORDER BY clauses.
    pub fn sql_name(self) -> &'static str {
        match self {
            Self::RowId => "row_id",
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
            Self::SourceFile => "source_file",
            Self::SheetName => "sheet_name",
            Self::RowNum => "row_num",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::RowId => "Row ID",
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
            Self::SourceFile => "Source File",
            Self::SheetName => "Sheet Name",
            Self::RowNum => "Source Row",
        }
    }

    pub fn default_width(self) -> f32 {
        match self {
            Self::RowId => 88.0,
            Self::PostingDate => 116.0,
            Self::JournalId => 118.0,
            Self::AccountCode => 122.0,
            Self::AccountName => 190.0,
            Self::CostCenter => 116.0,
            Self::Currency => 98.0,
            Self::Debit => 126.0,
            Self::Credit => 126.0,
            Self::FxRate => 94.0,
            Self::Memo => 245.0,
            Self::SourceFile => 155.0,
            Self::SheetName => 130.0,
            Self::RowNum => 104.0,
        }
    }

    pub fn is_numeric(self) -> bool {
        matches!(
            self,
            Self::RowId | Self::Debit | Self::Credit | Self::FxRate | Self::RowNum
        )
    }

    pub fn is_monospace(self) -> bool {
        self.is_numeric()
            || matches!(
                self,
                Self::PostingDate | Self::JournalId | Self::AccountCode | Self::Currency
            )
    }

    pub fn is_editable(self) -> bool {
        !matches!(
            self,
            Self::RowId | Self::SourceFile | Self::SheetName | Self::RowNum
        )
    }

    pub fn is_date(self) -> bool {
        matches!(self, Self::PostingDate)
    }

    pub fn is_amount(self) -> bool {
        matches!(self, Self::Debit | Self::Credit | Self::FxRate)
    }
}

/// Canonical GL row stored in DuckDB/Parquet and rendered in the grid.
#[derive(Debug, Clone, Default)]
pub struct GlRow {
    pub row_id: i64,
    pub posting_date: Option<String>,
    pub journal_id: Option<String>,
    pub account_code: Option<String>,
    pub account_name: Option<String>,
    pub cost_center: Option<String>,
    pub currency: Option<String>,
    pub debit: Option<f64>,
    pub credit: Option<f64>,
    pub fx_rate: Option<f64>,
    pub memo: Option<String>,
    pub source_file: String,
    pub sheet_name: String,
    pub row_num: i64,
}

impl GlRow {
    /// Formats a single cell for grid display (amounts displayed to `.00`).
    pub fn cell_display(&self, col: GridColumn) -> String {
        match col {
            GridColumn::RowId => self.row_id.to_string(),
            GridColumn::PostingDate => self.posting_date.clone().unwrap_or_default(),
            GridColumn::JournalId => self.journal_id.clone().unwrap_or_default(),
            GridColumn::AccountCode => self.account_code.clone().unwrap_or_default(),
            GridColumn::AccountName => self.account_name.clone().unwrap_or_default(),
            GridColumn::CostCenter => self.cost_center.clone().unwrap_or_default(),
            GridColumn::Currency => self.currency.clone().unwrap_or_default(),
            GridColumn::Debit => self.debit.map(format_money).unwrap_or_default(),
            GridColumn::Credit => self.credit.map(format_money).unwrap_or_default(),
            GridColumn::FxRate => self.fx_rate.map(|v| format!("{v:.2}")).unwrap_or_default(),
            GridColumn::Memo => self.memo.clone().unwrap_or_default(),
            GridColumn::SourceFile => self.source_file.clone(),
            GridColumn::SheetName => self.sheet_name.clone(),
            GridColumn::RowNum => self.row_num.to_string(),
        }
    }

    /// Formats a single cell preserving full unrounded numeric precision for copy and CSV export.
    pub fn cell_raw(&self, col: GridColumn) -> String {
        match col {
            GridColumn::Debit => self.debit.map(format_raw_f64).unwrap_or_default(),
            GridColumn::Credit => self.credit.map(format_raw_f64).unwrap_or_default(),
            GridColumn::FxRate => self.fx_rate.map(format_raw_f64).unwrap_or_default(),
            _ => self.cell_display(col),
        }
    }

    /// Returns true if the cell has non-empty content (for Excel-style `Count`).
    pub fn has_content(&self, col: GridColumn) -> bool {
        match col {
            GridColumn::RowId | GridColumn::RowNum => true,
            GridColumn::SourceFile => !self.source_file.is_empty(),
            GridColumn::SheetName => !self.sheet_name.is_empty(),
            GridColumn::PostingDate => self.posting_date.as_deref().is_some_and(|s| !s.is_empty()),
            GridColumn::JournalId => self.journal_id.as_deref().is_some_and(|s| !s.is_empty()),
            GridColumn::AccountCode => self.account_code.as_deref().is_some_and(|s| !s.is_empty()),
            GridColumn::AccountName => self.account_name.as_deref().is_some_and(|s| !s.is_empty()),
            GridColumn::CostCenter => self.cost_center.as_deref().is_some_and(|s| !s.is_empty()),
            GridColumn::Currency => self.currency.as_deref().is_some_and(|s| !s.is_empty()),
            GridColumn::Memo => self.memo.as_deref().is_some_and(|s| !s.is_empty()),
            GridColumn::Debit => self.debit.is_some(),
            GridColumn::Credit => self.credit.is_some(),
            GridColumn::FxRate => self.fx_rate.is_some(),
        }
    }

    /// Returns numeric amount for financial amount columns (`Debit`, `Credit`, `FxRate`).
    pub fn numeric_value(&self, col: GridColumn) -> Option<f64> {
        match col {
            GridColumn::Debit => self.debit,
            GridColumn::Credit => self.credit,
            GridColumn::FxRate => self.fx_rate,
            _ => None,
        }
    }

    /// Formats the full row as a single TSV line preserving full unrounded numeric precision.
    pub fn to_tsv_line(&self) -> String {
        GridColumn::ALL
            .iter()
            .map(|&c| sanitize_tsv_cell(&self.cell_raw(c)))
            .collect::<Vec<_>>()
            .join("\t")
    }

    pub fn tsv_header() -> String {
        GridColumn::ALL
            .iter()
            .map(|c| c.display_name())
            .collect::<Vec<_>>()
            .join("\t")
    }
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
    let clean = if val.abs() < 1e15 {
        let rounded = (val * 1e10).round() / 1e10;
        if (val - rounded).abs() < 1e-9 {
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
    let s = clean.to_string();
    s
}

/// Formats numbers with comma thousands separators and 2 decimal places for UI totals.
pub fn format_money(val: f64) -> String {
    let neg = val < 0.0;
    let abs = val.abs();
    let s = format!("{abs:.2}");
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

/// Normalizes a raw spreadsheet header into a space-delimited lowercase token.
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

/// Maps varied ERP and spreadsheet header names onto a canonical GL column.
pub fn map_header(raw: &str) -> Option<CanonicalCol> {
    let tok = normalize_header_token(raw);
    if tok.is_empty() {
        return None;
    }

    match tok.as_str() {
        // Posting Date
        "posting date" | "post date" | "posting dt" | "post dt" | "budat"
        | "gl date" | "accounting date" | "effective date" | "doc date"
        | "document date" | "transaction date" | "trans date" | "trx date"
        | "entry date" | "date" | "period date" | "value date" => {
            Some(CanonicalCol::PostingDate)
        }

        // Journal ID
        "journal id" | "journal no" | "journal num" | "journal number"
        | "journal entry" | "je" | "je no" | "je id" | "je number" | "je ref"
        | "doc no" | "doc num" | "doc number" | "document no" | "document number"
        | "belnr" | "voucher" | "voucher no" | "voucher id" | "batch id"
        | "trx id" | "transaction id" | "ref no" | "reference" => {
            Some(CanonicalCol::JournalId)
        }

        // Account Code
        "account code" | "acct code" | "account no" | "account num"
        | "account number" | "acct no" | "acct num" | "acct number" | "acct"
        | "account id" | "gl account" | "gl acct" | "gl code" | "hkont"
        | "saknr" | "coa code" | "account" => Some(CanonicalCol::AccountCode),

        // Account Name
        "account name" | "acct name" | "account description" | "acct description"
        | "account desc" | "acct desc" | "gl account name" | "gl description"
        | "account title" | "txt50" | "txt20" => Some(CanonicalCol::AccountName),

        // Cost Center
        "cost center" | "cost centre" | "costcenter" | "cost ctr" | "cc"
        | "cc code" | "kostl" | "department" | "dept" | "dept code" | "dept cc"
        | "profit center" | "business unit" | "segment" => {
            Some(CanonicalCol::CostCenter)
        }

        // Currency
        "currency" | "curr" | "ccy" | "currency code" | "curr code" | "waers"
        | "doc currency" | "trans currency" | "trx currency" => {
            Some(CanonicalCol::Currency)
        }

        // Debit
        "debit" | "dr" | "debit amt" | "debit amount" | "dr amt" | "dr amount"
        | "debit local" | "debit doc" | "soll" | "debits" | "debit value" => {
            Some(CanonicalCol::Debit)
        }

        // Credit
        "credit" | "cr" | "credit amt" | "credit amount" | "cr amt"
        | "cr amount" | "credit local" | "credit doc" | "haben" | "credits"
        | "credit value" => Some(CanonicalCol::Credit),

        // FX Rate
        "fx rate" | "fx" | "exchange rate" | "exch rate" | "ex rate" | "rate"
        | "kursf" | "ukurs" | "conversion rate" => Some(CanonicalCol::FxRate),

        // Memo / Description
        "memo" | "description" | "desc" | "narration" | "narrative"
        | "line description" | "line memo" | "journal memo" | "sgtxt"
        | "particulars" | "remarks" | "comment" | "comments" | "notes"
        | "note" | "details" | "item text" | "line text" => {
            Some(CanonicalCol::Memo)
        }

        _ => None,
    }
}

impl fmt::Display for CanonicalCol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_messy_headers() {
        assert_eq!(map_header("Post_Date"), Some(CanonicalCol::PostingDate));
        assert_eq!(map_header("  JE # "), Some(CanonicalCol::JournalId));
        assert_eq!(map_header("je_ref"), Some(CanonicalCol::JournalId));
        assert_eq!(map_header("dept_cc"), Some(CanonicalCol::CostCenter));
        assert_eq!(map_header("Acct. No."), Some(CanonicalCol::AccountCode));
        assert_eq!(map_header("DR Amt"), Some(CanonicalCol::Debit));
        assert_eq!(map_header("CR Amount"), Some(CanonicalCol::Credit));
        assert_eq!(map_header("Narration"), Some(CanonicalCol::Memo));
        assert_eq!(map_header("Exch. Rate"), Some(CanonicalCol::FxRate));
        assert_eq!(map_header("Extra Flag"), None);
    }

    #[test]
    fn formats_display_vs_raw_precision() {
        let row = GlRow {
            row_id: 1,
            debit: Some(1250.5678),
            credit: Some(0.0),
            fx_rate: Some(1.085432),
            ..Default::default()
        };
        assert_eq!(row.cell_display(GridColumn::Debit), "1,250.57");
        assert_eq!(row.cell_raw(GridColumn::Debit), "1250.5678");
        assert_eq!(row.cell_display(GridColumn::FxRate), "1.09");
        assert_eq!(row.cell_raw(GridColumn::FxRate), "1.085432");
        assert_eq!(format_raw_f64(0.1 + 0.2), "0.3");
    }

    #[test]
    fn formats_money_and_counts() {
        assert_eq!(format_money(1234567.8), "1,234,567.80");
        assert_eq!(format_money(-42.5), "-42.50");
        assert_eq!(format_count(5000000), "5,000,000");
    }
}
