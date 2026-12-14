use calamine::{Data, Range};
use chrono::{Duration, NaiveDate};
use std::collections::HashMap;

use crate::schema::{map_header, CanonicalCol, GlRow};

/// Outcome of coercing a spreadsheet cell into a numeric GL amount.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumericParse {
    Value(f64),
    Null,
    Dirty,
}

/// Outcome of normalizing a spreadsheet cell into a `YYYY-MM-DD` date string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DateParse {
    Normalized(String),
    Null,
    Dirty(Option<String>),
}

/// Result of scanning the top rows of a worksheet for its real header row.
#[derive(Debug, Clone)]
pub struct HeaderDetection {
    pub header_row_idx: usize,
    pub col_map: HashMap<CanonicalCol, usize>,
    pub unmapped_headers: Vec<String>,
}

/// Scans up to `max_scan` rows of a `Range<Data>` to find the header row above title banners and blanks.
pub fn detect_header_row(range: &Range<Data>, max_scan: usize) -> HeaderDetection {
    let scan_limit = range.height().min(max_scan);
    let rows: Vec<&[Data]> = range.rows().take(scan_limit).collect();
    detect_header_from_slices(&rows)
}

/// Shared header detection over pre-extracted row slices (used by both `Range` and streaming pre-scan).
pub fn detect_header_from_slices(rows: &[&[Data]]) -> HeaderDetection {
    let mut best_row = 0usize;
    let mut best_score = i64::MIN;

    for (r, row) in rows.iter().enumerate() {
        let mut non_empty = 0i64;
        let mut mapped_count = 0i64;
        let mut seen = std::collections::HashSet::new();

        for cell in *row {
            let text = cell_raw_header_str(cell);
            if text.is_empty() {
                continue;
            }
            non_empty += 1;
            if let Some(col) = map_header(&text) {
                if seen.insert(col) {
                    mapped_count += 1;
                }
            }
        }

        // Ignore single-cell title banners like "ACME Corp General Ledger FY2025".
        if non_empty <= 1 {
            continue;
        }

        let score = mapped_count * 10 + non_empty;
        if score > best_score {
            best_score = score;
            best_row = r;
        }
    }

    let mut col_map = HashMap::new();
    let mut unmapped_headers = Vec::new();

    if let Some(header_row) = rows.get(best_row) {
        for (idx, cell) in header_row.iter().enumerate() {
            let raw = cell_raw_header_str(cell);
            if raw.is_empty() {
                continue;
            }
            match map_header(&raw) {
                Some(canonical) => {
                    if let std::collections::hash_map::Entry::Vacant(e) = col_map.entry(canonical) {
                        e.insert(idx);
                    } else {
                        unmapped_headers.push(format!("{raw} (duplicate)"));
                    }
                }
                None => unmapped_headers.push(raw),
            }
        }
    }

    HeaderDetection {
        header_row_idx: best_row,
        col_map,
        unmapped_headers,
    }
}

pub fn cell_raw_header_str(cell: &Data) -> String {
    match cell {
        Data::String(s) => s.trim().to_string(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) if f.is_finite() => {
            if f.fract() == 0.0 {
                format!("{:.0}", f)
            } else {
                f.to_string()
            }
        }
        _ => String::new(),
    }
}

/// Safely parses numeric fields (`debit`, `credit`, `fx_rate`) without panicking.
/// Strips commas, spaces, currency symbols, handles `(1,234.56)` and `1,234.56-` negatives.
pub fn parse_clean_number(cell: &Data) -> NumericParse {
    match cell {
        Data::Empty => NumericParse::Null,
        Data::Error(_) => NumericParse::Dirty,
        Data::Int(i) => NumericParse::Value(*i as f64),
        Data::Float(f) => {
            if f.is_finite() {
                NumericParse::Value(*f)
            } else {
                NumericParse::Dirty
            }
        }
        Data::Bool(_) | Data::DateTime(_) | Data::DateTimeIso(_) | Data::DurationIso(_) => {
            NumericParse::Dirty
        }
        Data::String(raw) => parse_clean_number_str(raw),
    }
}

pub fn parse_clean_number_str(raw: &str) -> NumericParse {
    let trimmed = raw.replace('\u{00A0}', " ");
    let s = trimmed.trim();
    if s.is_empty() {
        return NumericParse::Null;
    }

    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "-" | "--" | "---" | "—" | "–" | "n/a" | "na" | "null" | "nil" | "none"
    ) {
        return NumericParse::Null;
    }
    if s.starts_with('#') {
        return NumericParse::Dirty;
    }

    // Accounting negative: `(1,234.56)` or `($1,234.56)`
    let mut negative = false;
    let mut work = s;
    if work.starts_with('(') && work.ends_with(')') && work.len() >= 2 {
        negative = true;
        work = work[1..work.len() - 1].trim();
    } else if work.ends_with('-') && work.len() >= 2 {
        negative = true;
        work = work[..work.len() - 1].trim();
    }

    // Strip leading/trailing currency tokens (case-insensitive) and common currency glyphs.
    const CURRENCIES: [&str; 12] = [
        "usd", "eur", "gbp", "jpy", "chf", "cad", "aud", "sgd", "hkd", "cny", "rmb", "inr",
    ];
    let mut cleaned = String::with_capacity(work.len());
    for ch in work.chars() {
        if ch.is_ascii_digit() || matches!(ch, '.' | '+' | '-') {
            cleaned.push(ch);
        } else if matches!(
            ch,
            ',' | ' ' | '$' | '€' | '£' | '¥' | '₹' | '₩' | '₱' | '฿' | '₫' | '¤'
        ) {
            continue;
        } else if ch.is_ascii_alphabetic() {
            cleaned.push(ch);
        } else {
            return NumericParse::Dirty;
        }
    }

    let mut lower_cleaned = cleaned.to_ascii_lowercase();
    for code in CURRENCIES {
        if let Some(rest) = lower_cleaned.strip_prefix(code) {
            lower_cleaned = rest.to_string();
        }
        if let Some(rest) = lower_cleaned.strip_suffix(code) {
            lower_cleaned = rest.to_string();
        }
    }

    let final_str = lower_cleaned.trim();
    if final_str.is_empty() {
        return NumericParse::Dirty;
    }

    match final_str.parse::<f64>() {
        Ok(v) if v.is_finite() => {
            let signed = if negative { -v.abs() } else { v };
            NumericParse::Value(signed)
        }
        _ => NumericParse::Dirty,
    }
}

/// Safely parses Excel serial dates or common date strings into `YYYY-MM-DD`.
pub fn parse_clean_date(cell: &Data) -> DateParse {
    match cell {
        Data::Empty => DateParse::Null,
        Data::Error(_) | Data::Bool(_) | Data::DurationIso(_) => DateParse::Dirty(None),
        Data::DateTime(dt) => match excel_serial_to_date(dt.as_f64()) {
            Some(d) => DateParse::Normalized(d.format("%Y-%m-%d").to_string()),
            None => DateParse::Dirty(Some(dt.as_f64().to_string())),
        },
        Data::Float(f) => match excel_serial_to_date(*f) {
            Some(d) => DateParse::Normalized(d.format("%Y-%m-%d").to_string()),
            None => DateParse::Dirty(Some(f.to_string())),
        },
        Data::Int(i) => match excel_serial_to_date(*i as f64) {
            Some(d) => DateParse::Normalized(d.format("%Y-%m-%d").to_string()),
            None => DateParse::Dirty(Some(i.to_string())),
        },
        Data::DateTimeIso(s) | Data::String(s) => parse_clean_date_str(s),
    }
}

fn excel_serial_to_date(serial: f64) -> Option<NaiveDate> {
    if !serial.is_finite() || serial < 1.0 || serial > 2_958_465.0 {
        return None;
    }
    let days = serial.floor() as i64;
    // Excel epoch uses 1899-12-30 to account for the 1900 leap-year bug for dates >= Mar 1900.
    let base = NaiveDate::from_ymd_opt(1899, 12, 30)?;
    base.checked_add_signed(Duration::days(days))
}

pub fn parse_clean_date_str(raw: &str) -> DateParse {
    let s = raw.replace('\u{00A0}', " ");
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return DateParse::Null;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "-" | "--" | "n/a" | "na" | "null" | "nil") {
        return DateParse::Null;
    }
    if trimmed.starts_with('#') {
        return DateParse::Dirty(Some(trimmed.to_string()));
    }

    // Fast path for ISO timestamps like `2025-03-14T00:00:00Z`
    if trimmed.len() >= 10 {
        if let Ok(d) = NaiveDate::parse_from_str(&trimmed[..10], "%Y-%m-%d") {
            return DateParse::Normalized(d.format("%Y-%m-%d").to_string());
        }
    }

    const FORMATS: [&str; 12] = [
        "%Y-%m-%d",
        "%Y/%m/%d",
        "%m/%d/%Y",
        "%d/%m/%Y",
        "%m-%d-%Y",
        "%d-%m-%Y",
        "%d-%b-%Y",
        "%d %b %Y",
        "%b %d, %Y",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y%m%d",
    ];

    for fmt in FORMATS {
        if let Ok(d) = NaiveDate::parse_from_str(trimmed, fmt) {
            return DateParse::Normalized(d.format("%Y-%m-%d").to_string());
        }
    }

    DateParse::Dirty(Some(trimmed.to_string()))
}

/// Cleans text cells cleanly without crashing, stripping trailing `.0` from numeric IDs.
pub fn clean_text(cell: &Data, uppercase: bool) -> (Option<String>, bool) {
    match cell {
        Data::Empty => (None, false),
        Data::Error(_) => (None, true),
        Data::String(s) => {
            let t = s.replace('\u{00A0}', " ");
            let t = t.trim();
            if t.is_empty() {
                (None, false)
            } else if uppercase {
                (Some(t.to_ascii_uppercase()), false)
            } else {
                (Some(t.to_string()), false)
            }
        }
        Data::Int(i) => (Some(i.to_string()), false),
        Data::Float(f) => {
            if !f.is_finite() {
                (None, true)
            } else if f.fract() == 0.0 && f.abs() < 9e15 {
                (Some(format!("{:.0}", f)), false)
            } else {
                (Some(f.to_string()), false)
            }
        }
        Data::Bool(b) => (Some(b.to_string()), false),
        Data::DateTime(dt) => (Some(dt.to_string()), false),
        Data::DateTimeIso(s) | Data::DurationIso(s) => {
            let t = s.trim();
            if t.is_empty() {
                (None, false)
            } else {
                (Some(t.to_string()), false)
            }
        }
    }
}

/// Per-sheet cleaning counters accumulated while parsing rows.
#[derive(Debug, Default, Clone)]
pub struct RowCleanStats {
    pub ingested_rows: u64,
    pub skipped_blank_rows: u64,
    pub dirty_numeric_cells: u64,
    pub dirty_date_cells: u64,
    pub dirty_error_cells: u64,
}

/// Converts a raw worksheet row into a canonical `GlRow`, returning `None` if completely blank.
pub fn clean_row(
    row: &[Data],
    col_map: &HashMap<CanonicalCol, usize>,
    source_file: &str,
    sheet_name: &str,
    row_num_1based: i64,
    stats: &mut RowCleanStats,
) -> Option<GlRow> {
    let get = |col: CanonicalCol| -> &Data {
        col_map
            .get(&col)
            .and_then(|&idx| row.get(idx))
            .unwrap_or(&Data::Empty)
    };

    // Check if every mapped cell in this row is empty.
    let all_empty = col_map.values().all(|&idx| {
        matches!(
            row.get(idx).unwrap_or(&Data::Empty),
            Data::Empty
        ) || matches!(row.get(idx), Some(Data::String(s)) if s.trim().is_empty())
    });
    if all_empty {
        stats.skipped_blank_rows += 1;
        return None;
    }

    let posting_date = match parse_clean_date(get(CanonicalCol::PostingDate)) {
        DateParse::Normalized(d) => Some(d),
        DateParse::Null => None,
        DateParse::Dirty(raw) => {
            stats.dirty_date_cells += 1;
            raw
        }
    };

    let mut take_text = |col: CanonicalCol, upper: bool| -> Option<String> {
        let (val, err) = clean_text(get(col), upper);
        if err {
            stats.dirty_error_cells += 1;
        }
        val
    };

    let journal_id = take_text(CanonicalCol::JournalId, false);
    let account_code = take_text(CanonicalCol::AccountCode, false);
    let account_name = take_text(CanonicalCol::AccountName, false);
    let cost_center = take_text(CanonicalCol::CostCenter, true);
    let currency = take_text(CanonicalCol::Currency, true);
    let memo = take_text(CanonicalCol::Memo, false);

    let mut take_num = |col: CanonicalCol| -> Option<f64> {
        match parse_clean_number(get(col)) {
            NumericParse::Value(v) => Some(v),
            NumericParse::Null => None,
            NumericParse::Dirty => {
                stats.dirty_numeric_cells += 1;
                None
            }
        }
    };

    let debit = take_num(CanonicalCol::Debit);
    let credit = take_num(CanonicalCol::Credit);
    let fx_rate = take_num(CanonicalCol::FxRate);

    stats.ingested_rows += 1;

    Some(GlRow {
        row_id: 0, // assigned sequentially by the DuckDB writer thread
        posting_date,
        journal_id,
        account_code,
        account_name,
        cost_center,
        currency,
        debit,
        credit,
        fx_rate,
        memo,
        source_file: source_file.to_string(),
        sheet_name: sheet_name.to_string(),
        row_num: row_num_1based,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coerces_dirty_numbers_safely() {
        assert_eq!(
            parse_clean_number(&Data::String(" $1,250.50 ".into())),
            NumericParse::Value(1250.50)
        );
        assert_eq!(
            parse_clean_number(&Data::String("(500.25)".into())),
            NumericParse::Value(-500.25)
        );
        assert_eq!(
            parse_clean_number(&Data::String("1,000.00-".into())),
            NumericParse::Value(-1000.0)
        );
        assert_eq!(
            parse_clean_number(&Data::String("USD 42.10".into())),
            NumericParse::Value(42.10)
        );
        assert_eq!(
            parse_clean_number(&Data::String("N/A".into())),
            NumericParse::Null
        );
        assert_eq!(
            parse_clean_number(&Data::String("-".into())),
            NumericParse::Null
        );
        assert_eq!(
            parse_clean_number(&Data::String("#VALUE!".into())),
            NumericParse::Dirty
        );
        assert_eq!(
            parse_clean_number(&Data::Float(f64::NAN)),
            NumericParse::Dirty
        );
    }

    #[test]
    fn coerces_dates_and_serials_safely() {
        assert_eq!(
            parse_clean_date(&Data::String("03/15/2025".into())),
            DateParse::Normalized("2025-03-15".into())
        );
        assert_eq!(
            parse_clean_date(&Data::String("15-Mar-2025".into())),
            DateParse::Normalized("2025-03-15".into())
        );
        assert_eq!(
            parse_clean_date(&Data::Int(45731)), // 2025-03-15 in Excel serial
            DateParse::Normalized("2025-03-15".into())
        );
        assert_eq!(
            parse_clean_date(&Data::String("not-a-date".into())),
            DateParse::Dirty(Some("not-a-date".into()))
        );
    }

    #[test]
    fn strips_dot_zero_on_numeric_account_codes() {
        assert_eq!(
            clean_text(&Data::Float(101000.0), false),
            (Some("101000".into()), false)
        );
        assert_eq!(
            clean_text(&Data::String(" usd ".into()), true),
            (Some("USD".into()), false)
        );
    }

    #[test]
    fn detects_header_below_title_banners() {
        let mut range = Range::new((0, 0), (5, 4));
        range.set_value((0, 0), Data::String("ACME CORP - GENERAL LEDGER".into()));
        range.set_value((1, 0), Data::String("Generated 2025-04-01".into()));
        // row 2 blank
        range.set_value((3, 0), Data::String("Post Date".into()));
        range.set_value((3, 1), Data::String("Acct No".into()));
        range.set_value((3, 2), Data::String("DR Amt".into()));
        range.set_value((3, 3), Data::String("CR Amt".into()));
        range.set_value((3, 4), Data::String("Extra Flag".into()));

        let det = detect_header_row(&range, 20);
        assert_eq!(det.header_row_idx, 3);
        assert_eq!(det.col_map.get(&CanonicalCol::PostingDate), Some(&0));
        assert_eq!(det.col_map.get(&CanonicalCol::AccountCode), Some(&1));
        assert_eq!(det.col_map.get(&CanonicalCol::Debit), Some(&2));
        assert_eq!(det.col_map.get(&CanonicalCol::Credit), Some(&3));
        assert_eq!(det.unmapped_headers, vec!["Extra Flag"]);
    }
}
