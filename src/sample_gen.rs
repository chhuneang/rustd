use anyhow::{Context, Result};
use rust_xlsxwriter::{Format, Workbook};
use std::path::Path;

/// Generates synthetic multi-schema Excel workbooks (no confidential data) exercising
/// custom ERP headers, blank/duplicate headers, banner rows, leading zeros, formulas, and headerless sheets.
pub fn generate_sample_dataset(dir: &Path, rows_per_sheet: usize) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating sample directory {}", dir.display()))?;

    write_core_banking_workbook(&dir.join("bank_gl_jan_feb.xlsx"), rows_per_sheet)?;
    write_sap_and_custom_workbook(&dir.join("sap_audit_extract.xlsx"), rows_per_sheet)?;
    Ok(())
}

fn write_core_banking_workbook(path: &Path, rows: usize) -> Result<()> {
    let mut wb = Workbook::new();
    let bold = Format::new().set_bold();

    // Sheet 1: Core banking extract with custom headers (`TRN_DT`, `AC_NO`, `LCY_AMOUNT`, etc.) + banners
    let ws1 = wb.add_worksheet();
    ws1.set_name("CoreBank_Jan")?;
    ws1.write_string_with_format(0, 0, "SYNTHETIC CORE BANKING GENERAL LEDGER", &bold)?;
    ws1.write_string(1, 0, "Period: Jan 2025 | Unaltered Source Headers")?;
    // Row 2 intentionally blank
    let headers_1 = [
        "TRN_DT",
        "TRN_REF_NO",
        "AC_NO",
        "AC_DESC",
        "LCY_AMOUNT",
        "FCY_AMOUNT",
        "USER_ID",
        "AUTH_ID",
        "EVENT",
    ];
    for (c, h) in headers_1.iter().enumerate() {
        ws1.write_string_with_format(3, c as u16, *h, &bold)?;
    }

    for i in 0..rows {
        let r = (i + 4) as u32;
        ws1.write_string(
            r,
            0,
            if i % 5 == 0 {
                "2025-01-15"
            } else {
                "2025-01-16"
            },
        )?;
        ws1.write_string(r, 1, format!("TRN-{:06}", i + 1))?;
        // Leading-zero account codes preserved as text
        ws1.write_string(r, 2, if i % 2 == 0 { "00101000" } else { "00400100" })?;
        ws1.write_string(
            r,
            3,
            if i % 2 == 0 {
                "Cash & Balances"
            } else {
                "Fee Income"
            },
        )?;
        let amt = if i % 3 == 0 {
            -1250.5075
        } else {
            500.25 + (i % 100) as f64
        };
        ws1.write_number(r, 4, amt)?;
        ws1.write_number(r, 5, amt)?;
        ws1.write_string(r, 6, "USR01")?;
        ws1.write_string(r, 7, "AUTH99")?;
        ws1.write_string(r, 8, if i % 2 == 0 { "DEPOSIT" } else { "FEE" })?;
    }

    // Sheet 2: Identical schema to Sheet 1 (so user can optionally view Combined!)
    let ws2 = wb.add_worksheet();
    ws2.set_name("CoreBank_Feb")?;
    ws2.write_string_with_format(0, 0, "SYNTHETIC CORE BANKING GENERAL LEDGER - FEB", &bold)?;
    for (c, h) in headers_1.iter().enumerate() {
        ws2.write_string_with_format(2, c as u16, *h, &bold)?;
    }
    for i in 0..rows {
        let r = (i + 3) as u32;
        ws2.write_string(r, 0, "2025-02-10")?;
        ws2.write_string(r, 1, format!("FEB-{:06}", i + 1))?;
        ws2.write_string(r, 2, "00201050")?;
        ws2.write_string(r, 3, "Settlement Payable")?;
        ws2.write_number(r, 4, 890.125)?;
        ws2.write_number(r, 5, 890.125)?;
        ws2.write_string(r, 6, "USR02")?;
        ws2.write_string(r, 7, "AUTH88")?;
        ws2.write_string(r, 8, "SETTLE")?;
    }

    wb.save(path)?;
    Ok(())
}

fn write_sap_and_custom_workbook(path: &Path, rows: usize) -> Result<()> {
    let mut wb = Workbook::new();
    let bold = Format::new().set_bold();

    // Sheet 1: Blank header + Duplicate headers (`AMOUNT`, `AMOUNT`) + formulas + error cell
    let ws1 = wb.add_worksheet();
    ws1.set_name("BlankAndDuplicate")?;
    ws1.write_string_with_format(0, 0, "TRN_DT", &bold)?;
    // Col 1 intentionally blank header!
    ws1.write_string_with_format(0, 2, "AMOUNT", &bold)?;
    ws1.write_string_with_format(0, 3, "AMOUNT", &bold)?;
    ws1.write_string_with_format(0, 4, "CHECK_FORMULA", &bold)?;

    for i in 0..rows {
        let r = (i + 1) as u32;
        ws1.write_string(r, 0, "2025-03-01")?;
        ws1.write_string(r, 1, format!("Note #{i}"))?;
        ws1.write_number(r, 2, 100.0 + i as f64)?;
        ws1.write_number(r, 3, 25.5)?;
        ws1.write_formula(r, 4, format!("=C{}-D{}", r + 1, r + 1).as_str())?;
    }

    // Sheet 2: Headerless raw extract
    let ws2 = wb.add_worksheet();
    ws2.set_name("Headerless_Raw")?;
    for i in 0..rows.min(100) {
        let r = i as u32;
        ws2.write_string(r, 0, "2025-04-01")?;
        ws2.write_string(r, 1, format!("000{}", 100 + i))?;
        ws2.write_number(r, 2, (i as f64) * 10.25)?;
    }

    wb.save(path)?;
    Ok(())
}
