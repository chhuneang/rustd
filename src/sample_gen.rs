use anyhow::{Context, Result};
use rust_xlsxwriter::{Format, Workbook};
use std::path::Path;

/// Generates realistic messy General Ledger `.xlsx` workbooks for testing and demos.
/// Includes banner rows above headers, varied header aliases, unmapped columns,
/// dirty currency/error cells, mixed date formats, and intentional sheet row-count variance.
pub fn generate_sample_dataset(dir: &Path, rows_per_sheet: usize) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating sample directory {}", dir.display()))?;

    write_workbook_a(&dir.join("gl_fy2025_q1.xlsx"), rows_per_sheet)?;
    write_workbook_b(&dir.join("gl_fy2025_q2.xlsx"), rows_per_sheet)?;
    Ok(())
}

fn write_workbook_a(path: &Path, rows: usize) -> Result<()> {
    let mut wb = Workbook::new();
    let bold = Format::new().set_bold();

    // Sheet 1: 3 banner rows + blank row before header
    let ws1 = wb.add_worksheet();
    ws1.set_name("Jan_GL")?;
    ws1.write_string_with_format(0, 0, "ACME GLOBAL HOLDINGS - GENERAL LEDGER", &bold)?;
    ws1.write_string(1, 0, "Period: Jan 2025 | Confidential Audit Extract")?;
    // Row 2 intentionally blank
    let headers_1 = [
        "Post Date",
        "JE #",
        "Acct No",
        "Account Description",
        "Cost Ctr",
        "Curr",
        "DR Amt",
        "CR Amt",
        "Exch. Rate",
        "Narration",
        "Extra Flag",
    ];
    for (c, h) in headers_1.iter().enumerate() {
        ws1.write_string_with_format(3, c as u16, *h, &bold)?;
    }

    for i in 0..rows {
        let r = (i + 4) as u32;
        let date_str = match i % 4 {
            0 => "2025-01-15",
            1 => "01/20/2025",
            2 => "25-Jan-2025",
            _ => "bad-date",
        };
        ws1.write_string(r, 0, date_str)?;
        ws1.write_string(r, 1, format!("JE-2025-{:05}", i + 1))?;
        ws1.write_string(r, 2, if i % 2 == 0 { "101000" } else { "400100" })?;
        ws1.write_string(
            r,
            3,
            if i % 2 == 0 {
                "Cash & Equivalents"
            } else {
                "Product Revenue"
            },
        )?;
        ws1.write_string(r, 4, if i % 3 == 0 { "cc-100" } else { "cc-200" })?;
        ws1.write_string(r, 5, if i % 5 == 0 { "eur" } else { "usd" })?;

        match i % 10 {
            0 => {
                ws1.write_string(r, 6, "$1,250.50")?;
                ws1.write_string(r, 7, "-")?;
            }
            1 => {
                ws1.write_string(r, 6, "(250.00)")?;
                ws1.write_string(r, 7, "N/A")?;
            }
            2 => {
                ws1.write_string(r, 6, "#VALUE!")?;
                ws1.write_number(r, 7, 1250.50)?;
            }
            _ => {
                if i % 2 == 0 {
                    ws1.write_number(r, 6, 500.0 + (i % 100) as f64)?;
                    ws1.write_number(r, 7, 0.0)?;
                } else {
                    ws1.write_number(r, 6, 0.0)?;
                    ws1.write_number(r, 7, 500.0 + (i % 100) as f64)?;
                }
            }
        }
        ws1.write_number(r, 8, if i % 5 == 0 { 1.085 } else { 1.0 })?;
        ws1.write_string(r, 9, format!("Monthly accrual batch #{}", i % 7))?;
        ws1.write_string(r, 10, "REVIEW")?;
    }

    // Sheet 2: intentionally different row count (+3 rows) to test variance report
    let ws2 = wb.add_worksheet();
    ws2.set_name("Feb_GL")?;
    ws2.write_string_with_format(0, 0, "FEBRUARY ADJUSTMENTS", &bold)?;
    let headers_2 = [
        "Posting_Date",
        "Voucher No",
        "GL Account",
        "Account Title",
        "Department",
        "CCY",
        "Debit",
        "Credit",
        "FX",
        "Remarks",
    ];
    for (c, h) in headers_2.iter().enumerate() {
        ws2.write_string_with_format(2, c as u16, *h, &bold)?;
    }

    for i in 0..(rows + 3) {
        let r = (i + 3) as u32;
        ws2.write_string(r, 0, "2025-02-18")?;
        ws2.write_string(r, 1, format!("JV-2025-{:05}", i + 1))?;
        ws2.write_number(r, 2, 502000.0)?;
        ws2.write_string(r, 3, "Cloud Infrastructure Expense")?;
        ws2.write_string(r, 4, "ENG")?;
        ws2.write_string(r, 5, "USD")?;
        ws2.write_number(r, 6, 320.25)?;
        ws2.write_number(r, 7, 0.0)?;
        ws2.write_number(r, 8, 1.0)?;
        ws2.write_string(r, 9, "AWS compute allocation")?;
    }

    wb.save(path)?;
    Ok(())
}

fn write_workbook_b(path: &Path, rows: usize) -> Result<()> {
    let mut wb = Workbook::new();
    let bold = Format::new().set_bold();
    let ws = wb.add_worksheet();
    ws.set_name("Apr_GL")?;

    let headers = [
        "BUDAT", "BELNR", "HKONT", "TXT50", "KOSTL", "WAERS", "SOLL", "HABEN", "KURSF", "SGTXT",
    ];
    for (c, h) in headers.iter().enumerate() {
        ws.write_string_with_format(1, c as u16, *h, &bold)?;
    }

    for i in 0..rows {
        let r = (i + 2) as u32;
        ws.write_string(r, 0, "2025-04-05")?;
        ws.write_string(r, 1, format!("SAP-{:06}", i + 1))?;
        ws.write_string(r, 2, "210000")?;
        ws.write_string(r, 3, "Accounts Payable Trade")?;
        ws.write_string(r, 4, "FIN-01")?;
        ws.write_string(r, 5, "GBP")?;
        ws.write_number(r, 6, 0.0)?;
        ws.write_string(r, 7, "GBP 890.00")?;
        ws.write_number(r, 8, 1.27)?;
        ws.write_string(r, 9, "Vendor invoice settlement")?;
    }

    wb.save(path)?;
    Ok(())
}
