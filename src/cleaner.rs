use chrono::{Duration, NaiveDate};

/// Outcome of optionally parsing a numeric filter or optional GL analysis expression.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumericParse {
    Value(f64),
    Null,
    Dirty,
}

/// Outcome of optionally parsing a date filter or optional GL analysis expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DateParse {
    Normalized(String),
    Null,
    Dirty(Option<String>),
}

/// Parses numeric filter inputs or optional GL analysis values (never alters stored raw data).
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

    let mut negative = false;
    let mut work = s;
    // Strip currency symbols/spaces around parentheses like `$(1,250.50)` or `USD (1,250.50)`
    let mut had_outer_parens_or_trailing_minus = false;
    let trimmed_currency_prefix = work
        .trim_start_matches(['$', '€', '£', '¥', '₹', '₩', '₱', '฿', '₫', '¤', ' '])
        .trim();
    if trimmed_currency_prefix.starts_with('(')
        && trimmed_currency_prefix.ends_with(')')
        && trimmed_currency_prefix.len() >= 2
    {
        negative = true;
        had_outer_parens_or_trailing_minus = true;
        work = trimmed_currency_prefix[1..trimmed_currency_prefix.len() - 1].trim();
    } else if work.ends_with('-') && work.len() >= 2 {
        negative = true;
        had_outer_parens_or_trailing_minus = true;
        work = work[..work.len() - 1].trim();
    }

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
    let mut leading_sign: Option<char> = None;
    if !had_outer_parens_or_trailing_minus
        && (lower_cleaned.starts_with('-') || lower_cleaned.starts_with('+'))
    {
        let first = lower_cleaned.chars().next().unwrap();
        let rest = &lower_cleaned[1..];
        if CURRENCIES.iter().any(|c| rest.starts_with(c)) {
            leading_sign = Some(first);
            lower_cleaned = rest.to_string();
        }
    }
    for code in CURRENCIES {
        if let Some(rest) = lower_cleaned.strip_prefix(code) {
            lower_cleaned = rest.to_string();
        }
        if let Some(rest) = lower_cleaned.strip_suffix(code) {
            lower_cleaned = rest.to_string();
        }
    }
    if let Some(sign) = leading_sign {
        lower_cleaned.insert(0, sign);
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

/// Parses common date strings or Excel serials for optional date range filtering (never alters raw data).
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

    if trimmed.is_char_boundary(10)
        && (trimmed.len() == 10
            || matches!(
                trimmed.as_bytes().get(10),
                Some(b' ' | b'T' | b't' | b'Z' | b'z')
            ))
    {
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

    if let Ok(serial) = trimmed.parse::<f64>() {
        if serial.is_finite() && (1.0..=2_958_465.0).contains(&serial) {
            let base = NaiveDate::from_ymd_opt(1899, 12, 30).unwrap();
            if let Some(d) = base.checked_add_signed(Duration::days(serial.floor() as i64)) {
                return DateParse::Normalized(d.format("%Y-%m-%d").to_string());
            }
        }
    }

    DateParse::Dirty(Some(trimmed.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_optional_filter_numbers_and_dates() {
        assert_eq!(
            parse_clean_number_str(" $1,250.50 "),
            NumericParse::Value(1250.50)
        );
        assert_eq!(
            parse_clean_number_str("(500.25)"),
            NumericParse::Value(-500.25)
        );
        assert_eq!(
            parse_clean_date_str("03/15/2025"),
            DateParse::Normalized("2025-03-15".into())
        );
        assert_eq!(
            parse_clean_date_str("not-a-date"),
            DateParse::Dirty(Some("not-a-date".into()))
        );
        // UTF-8 multi-byte string crossing byte index 10 must not panic
        assert_eq!(
            parse_clean_date_str("2025年03月15日"),
            DateParse::Dirty(Some("2025年03月15日".into()))
        );
        assert_eq!(
            parse_clean_date_str("2025-03-15garbage"),
            DateParse::Dirty(Some("2025-03-15garbage".into()))
        );
        assert_eq!(
            parse_clean_date_str("2025-03-15T14:30:00Z"),
            DateParse::Normalized("2025-03-15".into())
        );
        assert_eq!(
            parse_clean_number_str("$(1,250.50)"),
            NumericParse::Value(-1250.50)
        );
        assert_eq!(
            parse_clean_number_str("-USD 1,250.50"),
            NumericParse::Value(-1250.50)
        );
        assert_eq!(parse_clean_number_str("NaN"), NumericParse::Dirty);
        assert_eq!(parse_clean_number_str("--100"), NumericParse::Dirty);
    }
}
