use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use duckdb::Connection;
use rust_xlsxwriter::Workbook;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

use rustd::audit::{reconcile_sheet, CellSampleCheck, SheetReconcileInput, ValidationStatus};
use rustd::db::{
    export_dataset_csv, export_dataset_parquet, export_dataset_xlsx, load_saved_audit_report,
    open_dataset_connection, query_cell_inspector, query_dataset_slice, query_dataset_summary,
    query_distinct_values, query_range_stats, run_readonly_sql_analysis,
    update_optional_gl_roles, ColumnFilter, GridFilter, ManualTotalsRequest, SortSpec,
};
use rustd::grid_selection::{build_selection_tsv, compute_selection_stats, CellRange, GridSelection};
use rustd::header_detect::{scan_folder_structures, HeaderConfidence, DEFAULT_PREVIEW_ROWS};
use rustd::ingest::{
    repair_sheets_in_db, run_lossless_ingest, ImportStage, IngestConfig, OutputFormat,
    ParquetCompression, PerformanceConfig, RepairConfig, SheetRepairSpec,
};
use rustd::schema::{
    format_clean_excel_number, format_money, format_raw_f64, ActiveDatasetTarget, CanonicalCol,
    ColumnKind, GridRow,
};

static TEST_DIR_SEQ: AtomicUsize = AtomicUsize::new(1);

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(name: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rustd_audit_test_{}_{}_{}",
            name,
            std::process::id(),
            seq
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn join(&self, sub: &str) -> PathBuf {
        self.path.join(sub)
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct OoxmlSheetSpec<'a> {
    name: &'a str,
    state: Option<&'a str>,
    sheet_xml: &'a str,
}

fn write_ooxml_workbook(
    path: &Path,
    date1904: bool,
    shared_strings: &[&str],
    custom_styles_xml: Option<&str>,
    sheets: &[OoxmlSheetSpec<'_>],
    extra_parts: &[(&str, &str)],
) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = File::create(path).expect("create xlsx file");
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default();

    let mut overrides = String::new();
    for i in 0..sheets.len() {
        overrides.push_str(&format!(
            "<Override PartName=\"/xl/worksheets/sheet{}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>",
            i + 1
        ));
    }
    for (part_name, _) in extra_parts {
        let normalized = part_name.trim_start_matches('/');
        if normalized.contains("comments") {
            overrides.push_str(&format!(
                "<Override PartName=\"/{normalized}\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml\"/>"
            ));
        } else if normalized.contains("chart") {
            overrides.push_str(&format!(
                "<Override PartName=\"/{normalized}\" ContentType=\"application/vnd.openxmlformats-officedocument.drawingml.chart+xml\"/>"
            ));
        }
    }

    zip.start_file("[Content_Types].xml", opts).unwrap();
    let ct_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>{overrides}</Types>"#
    );
    zip.write_all(ct_xml.as_bytes()).unwrap();

    zip.start_file("_rels/.rels", opts).unwrap();
    zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#).unwrap();

    let mut sheets_xml = String::new();
    let mut wb_rels_xml = String::new();
    for (idx, sh) in sheets.iter().enumerate() {
        let rid = format!("rId{}", idx + 1);
        let state_attr = sh
            .state
            .map(|s| format!(" state=\"{s}\""))
            .unwrap_or_default();
        sheets_xml.push_str(&format!(
            "<sheet name=\"{}\" sheetId=\"{}\"{state_attr} r:id=\"{rid}\"/>",
            sh.name,
            idx + 1
        ));
        wb_rels_xml.push_str(&format!(
            "<Relationship Id=\"{rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{}.xml\"/>",
            idx + 1
        ));
    }

    let mut next_rid = sheets.len() + 1;
    if !shared_strings.is_empty() {
        wb_rels_xml.push_str(&format!(
            "<Relationship Id=\"rId{next_rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings\" Target=\"sharedStrings.xml\"/>"
        ));
        next_rid += 1;
    }
    wb_rels_xml.push_str(&format!(
        "<Relationship Id=\"rId{next_rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>"
    ));

    let wb_pr = if date1904 {
        r#"<workbookPr date1904="1"/>"#
    } else {
        r#"<workbookPr/>"#
    };
    zip.start_file("xl/workbook.xml", opts).unwrap();
    let wb_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">{wb_pr}<sheets>{sheets_xml}</sheets></workbook>"#
    );
    zip.write_all(wb_xml.as_bytes()).unwrap();

    zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
    let rels_full = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{wb_rels_xml}</Relationships>"#
    );
    zip.write_all(rels_full.as_bytes()).unwrap();

    zip.start_file("xl/styles.xml", opts).unwrap();
    let styles_default = r#"<?xml version="1.0" encoding="UTF-8"?><styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><numFmts count="1"><numFmt numFmtId="164" formatCode="yyyy-mm-dd hh:mm:ss"/></numFmts><cellXfs count="4"><xf numFmtId="0"/><xf numFmtId="14"/><xf numFmtId="164"/><xf numFmtId="49"/></cellXfs></styleSheet>"#;
    zip.write_all(custom_styles_xml.unwrap_or(styles_default).as_bytes())
        .unwrap();

    if !shared_strings.is_empty() {
        zip.start_file("xl/sharedStrings.xml", opts).unwrap();
        let mut sst = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="{}" uniqueCount="{}">"#,
            shared_strings.len(),
            shared_strings.len()
        );
        for s in shared_strings {
            sst.push_str(&format!("<si><t xml:space=\"preserve\">{s}</t></si>"));
        }
        sst.push_str("</sst>");
        zip.write_all(sst.as_bytes()).unwrap();
    }

    for (idx, sh) in sheets.iter().enumerate() {
        zip.start_file(format!("xl/worksheets/sheet{}.xml", idx + 1), opts)
            .unwrap();
        zip.write_all(sh.sheet_xml.as_bytes()).unwrap();
    }

    for (part_name, body) in extra_parts {
        zip.start_file(part_name.trim_start_matches('/'), opts)
            .unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }

    zip.finish().unwrap();
}

fn default_test_ingest_config(input_dir: PathBuf, output_path: PathBuf) -> IngestConfig {
    IngestConfig {
        input_dir,
        output_path,
        output_format: OutputFormat::DuckDb,
        sharded_parquet_dir: None,
        resume_from_checkpoints: false,
        sheet_plans: None,
        perf: PerformanceConfig {
            max_workers: 2,
            batch_size: 2_000,
            parquet_chunk_rows: 25_000,
            duckdb_memory_limit_mb: 1024,
            compression: ParquetCompression::Zstd,
            parquet_row_group_size: 10_000,
            use_parquet_staging_for_duckdb: true,
        },
    }
}

#[test]
fn test_01_custom_headers_no_predefined_gl_and_optional_roles_sql() {
    let tmp = TempTestDir::new("t01_custom_headers");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("client_core_bank.xlsx");

    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.set_name("CoreGL").unwrap();
    let headers = [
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
    for (c, h) in headers.iter().enumerate() {
        ws.write_string(0, c as u16, *h).unwrap();
    }
    ws.write_string(1, 0, "2025-03-01").unwrap();
    ws.write_string(1, 1, "FT250601001").unwrap();
    ws.write_string(1, 2, "00102030").unwrap();
    ws.write_string(1, 3, "Nostro USD").unwrap();
    ws.write_number(1, 4, 1500.25).unwrap();
    ws.write_number(1, 5, 1500.25).unwrap();
    ws.write_string(1, 6, "TELLER01").unwrap();
    ws.write_string(1, 7, "SUPV09").unwrap();
    ws.write_string(1, 8, "INIT").unwrap();
    wb.save(&xlsx).unwrap();

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.total_data_rows, 1);

    let (conn, mut cat) = open_dataset_connection(&out_db).unwrap();
    assert_eq!(cat.sheets.len(), 1);
    let sh = &cat.sheets[0];
    let col_headers: Vec<&str> = sh
        .columns
        .iter()
        .map(|c| c.display_header.as_str())
        .collect();
    assert_eq!(col_headers, headers);
    let internal_ids: Vec<&str> = sh.columns.iter().map(|c| c.internal_id.as_str()).collect();
    assert_eq!(
        internal_ids,
        vec![
            "col_0001", "col_0002", "col_0003", "col_0004", "col_0005", "col_0006", "col_0007",
            "col_0008", "col_0009"
        ]
    );
    // Custom headers must NOT be renamed to posting_date / account_code in raw schema
    assert_ne!(sh.columns[0].display_header, "posting_date");
    assert_ne!(sh.columns[2].display_header, "account_code");

    // Assign optional GL role without modifying raw table
    update_optional_gl_roles(
        &conn,
        sh,
        &[("col_0005".to_string(), Some(CanonicalCol::Debit))],
    )
    .unwrap();
    drop(conn);
    let (conn, cat_after) = open_dataset_connection(&out_db).unwrap();
    cat = cat_after;
    assert!(cat.sheets[0].gl_view_name.is_some());

    // Raw table still holds unaltered header/data
    let sql_res = run_readonly_sql_analysis(
        &conn,
        "SELECT col_0001, col_0003, col_0005 FROM v_sheet_000001",
        100,
    )
    .unwrap();
    assert_eq!(sql_res.rows.len(), 1);
    assert_eq!(sql_res.rows[0][1].as_deref(), Some("00102030"));
    assert!(cat.sheets[0].gl_view_name.as_deref() == Some("v_gl_analysis_sheet_000001"));

    // Read-only guard rejects mutations
    assert!(run_readonly_sql_analysis(&conn, "DELETE FROM raw_sheet_000001", 10).is_err());
    assert!(run_readonly_sql_analysis(&conn, "DROP TABLE raw_sheet_000001", 10).is_err());
}

#[test]
fn test_02_blank_headers_preserved() {
    let tmp = TempTestDir::new("t02_blank_headers");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("blank_hdr.xlsx");

    let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>TRN_DT</t></is></c>
      <c r="C1" t="inlineStr"><is><t>AMOUNT</t></is></c>
    </row>
    <row r="2">
      <c r="A2" t="inlineStr"><is><t>2025-01-01</t></is></c>
      <c r="B2" t="inlineStr"><is><t>NOTES_IN_BLANK_COL_B</t></is></c>
      <c r="C2" t="n"><v>42.5</v></c>
      <c r="D2" t="inlineStr"><is><t>EXTRA_IN_BLANK_COL_D</t></is></c>
    </row>
  </sheetData>
</worksheet>"#;
    write_ooxml_workbook(
        &xlsx,
        false,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "BlankHdrs",
            state: None,
            sheet_xml,
        }],
        &[],
    );

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let cols = &cat.sheets[0].columns;
    assert_eq!(cols.len(), 4);
    assert_eq!(cols[0].internal_id, "col_0001");
    assert_eq!(cols[0].display_header, "TRN_DT");
    assert!(!cols[0].is_blank_header);

    assert_eq!(cols[1].internal_id, "col_0002");
    assert_eq!(cols[1].original_header, None);
    assert_eq!(cols[1].display_header, "[Blank]");
    assert!(cols[1].is_blank_header);

    assert_eq!(cols[2].internal_id, "col_0003");
    assert_eq!(cols[2].display_header, "AMOUNT");

    assert_eq!(cols[3].internal_id, "col_0004");
    assert!(cols[3].is_blank_header);
    assert_eq!(cols[3].display_header, "[Blank]");

    let slice = query_dataset_slice(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: cat.sheets[0].sheet_id,
            raw_mode: false,
        },
        0,
        10,
        &GridFilter::default(),
        None,
        0,
        10,
    )
    .unwrap();
    assert_eq!(slice.rows.len(), 1);
    assert_eq!(
        slice.rows[0].values[1].as_deref(),
        Some("NOTES_IN_BLANK_COL_B")
    );
    assert_eq!(
        slice.rows[0].values[3].as_deref(),
        Some("EXTRA_IN_BLANK_COL_D")
    );
}

#[test]
fn test_03_duplicate_headers_preserved_and_distinguished() {
    let tmp = TempTestDir::new("t03_dup_headers");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("dup_hdr.xlsx");

    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.set_name("Duplicates").unwrap();
    ws.write_string(0, 0, "TRN_DT").unwrap();
    ws.write_string(0, 1, "AMOUNT").unwrap();
    ws.write_string(0, 2, "AMOUNT").unwrap();
    ws.write_string(0, 3, "AMOUNT").unwrap();

    ws.write_string(1, 0, "2025-02-01").unwrap();
    ws.write_number(1, 1, 100.0).unwrap();
    ws.write_number(1, 2, 200.0).unwrap();
    ws.write_number(1, 3, 300.0).unwrap();

    ws.write_string(2, 0, "2025-02-02").unwrap();
    ws.write_number(2, 1, 50.0).unwrap();
    ws.write_number(2, 2, 999.0).unwrap();
    ws.write_number(2, 3, 10.0).unwrap();
    wb.save(&xlsx).unwrap();

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let cols = &cat.sheets[0].columns;
    assert_eq!(cols.len(), 4);
    for (idx, occ) in [(1, 1usize), (2, 2), (3, 3)] {
        assert_eq!(cols[idx].display_header, "AMOUNT");
        assert!(cols[idx].is_duplicate_header);
        assert_eq!(cols[idx].duplicate_occurrence, occ);
    }
    assert_eq!(cols[1].internal_id, "col_0002");
    assert_eq!(cols[2].internal_id, "col_0003");
    assert_eq!(cols[3].internal_id, "col_0004");

    // Filter strictly on col_0003 (`>= 500`) without affecting col_0002 or col_0004
    let mut filter = GridFilter::default();
    filter.columns.insert(
        "col_0003".to_string(),
        ColumnFilter {
            min_val: "500".to_string(),
            ..Default::default()
        },
    );
    let slice = query_dataset_slice(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: cat.sheets[0].sheet_id,
            raw_mode: false,
        },
        0,
        10,
        &filter,
        None,
        0,
        10,
    )
    .unwrap();
    assert_eq!(slice.rows.len(), 1);
    assert_eq!(slice.rows[0].values[0].as_deref(), Some("2025-02-02"));
    assert_eq!(slice.rows[0].values[1].as_deref(), Some("50"));
    assert_eq!(slice.rows[0].values[2].as_deref(), Some("999"));
    assert_eq!(slice.rows[0].values[3].as_deref(), Some("10"));
}

#[test]
fn test_04_multi_row_merged_headers_and_preheader_preservation() {
    let tmp = TempTestDir::new("t04_multi_hdr");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("multi_hdr.xlsx");

    // Rows 1-3: title/banner rows; Row 4: blank; Rows 5-6: 2-row merged header; Row 7+: data
    let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>ACME AUDIT WORKPAPER</t></is></c></row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>Entity: Bank Subsidiary A</t></is></c></row>
    <row r="3"><c r="A3" t="inlineStr"><is><t>FY2025 Extract</t></is></c></row>
    <row r="5">
      <c r="A5" t="inlineStr"><is><t>Account</t></is></c>
      <c r="B5" t="inlineStr"><is><t>Balances</t></is></c>
    </row>
    <row r="6">
      <c r="B6" t="inlineStr"><is><t>LCY</t></is></c>
      <c r="C6" t="inlineStr"><is><t>FCY</t></is></c>
    </row>
    <row r="7">
      <c r="A7" t="inlineStr"><is><t>001001</t></is></c>
      <c r="B7" t="n"><v>1234.56</v></c>
      <c r="C7" t="n"><v>987.65</v></c>
    </row>
  </sheetData>
  <mergeCells count="1"><mergeCell ref="B5:C5"/></mergeCells>
</worksheet>"#;
    write_ooxml_workbook(
        &xlsx,
        false,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "Report",
            state: None,
            sheet_xml,
        }],
        &[],
    );

    let cancel = Arc::new(AtomicBool::new(false));
    let mut scan =
        scan_folder_structures(&in_dir, DEFAULT_PREVIEW_ROWS, 1, &cancel, |_, _, _| {}).unwrap();
    assert_eq!(scan.sheets.len(), 1);
    assert!(!scan.sheets[0].merged_cells.is_empty());

    // Simulate user confirming multi-row header at rows 5..=6
    scan.sheets[0].set_header_selection(true, Some(5), Some(6), "User multi-row".to_string());
    assert_eq!(scan.sheets[0].columns.len(), 3);
    assert_eq!(scan.sheets[0].columns[0].display_header, "Account");
    assert_eq!(scan.sheets[0].columns[1].display_header, "Balances / LCY");
    assert_eq!(scan.sheets[0].columns[2].display_header, "Balances / FCY");

    let out_db = tmp.join("out.duckdb");
    let mut cfg = default_test_ingest_config(in_dir, out_db.clone());
    cfg.sheet_plans = Some(scan.sheets);
    let report = run_lossless_ingest(cfg, cancel, |_| {}).unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.total_rows, 7);
    assert_eq!(report.total_data_rows, 1);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let merged_cnt: i64 = conn
        .query_row("SELECT COUNT(*) FROM _rustd_merged_cells", [], |r| r.get(0))
        .unwrap();
    assert_eq!(merged_cnt, 1);

    // Data mode: returns only row 7
    let data_slice = query_dataset_slice(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: 1,
            raw_mode: false,
        },
        0,
        10,
        &GridFilter::default(),
        None,
        0,
        20,
    )
    .unwrap();
    assert_eq!(data_slice.rows.len(), 1);
    assert_eq!(data_slice.rows[0].excel_row, 7);

    // Raw mode: preserves banners rows 1-3, blank row 4, headers 5-6, and data row 7
    let raw_slice = query_dataset_slice(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: 1,
            raw_mode: true,
        },
        0,
        10,
        &GridFilter::default(),
        None,
        0,
        20,
    )
    .unwrap();
    assert_eq!(raw_slice.rows.len(), 7);
    assert_eq!(raw_slice.rows[0].row_kind, "pre_header");
    assert_eq!(
        raw_slice.rows[0].values[0].as_deref(),
        Some("ACME AUDIT WORKPAPER")
    );
    assert!(raw_slice.rows[3].is_blank_row);
    assert_eq!(raw_slice.rows[4].row_kind, "header");
    assert_eq!(raw_slice.rows[5].row_kind, "header");
    assert_eq!(raw_slice.rows[6].row_kind, "data");
}

#[test]
fn test_05_headerless_worksheet() {
    let tmp = TempTestDir::new("t05_headerless");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("headerless.xlsx");

    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.set_name("RawDump").unwrap();
    // Row 0..=4 are all pure data (dates + numbers + codes) with NO header row
    for r in 0..5u32 {
        ws.write_string(r, 0, "2025-04-01").unwrap();
        ws.write_number(r, 1, 100.0 + (r as f64)).unwrap();
        ws.write_number(r, 2, (r + 1) as f64 * 10.5).unwrap();
    }
    wb.save(&xlsx).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let scan =
        scan_folder_structures(&in_dir, DEFAULT_PREVIEW_ROWS, 1, &cancel, |_, _, _| {}).unwrap();
    assert!(!scan.sheets[0].header_selection.has_header_row);
    assert_eq!(
        scan.sheets[0].header_selection.confidence,
        HeaderConfidence::HeaderlessSuggested
    );
    assert_eq!(scan.sheets[0].columns[0].display_header, "A");
    assert_eq!(scan.sheets[0].columns[1].display_header, "B");
    assert_eq!(scan.sheets[0].columns[2].display_header, "C");

    let out_db = tmp.join("out.duckdb");
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.total_data_rows, 5);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let slice = query_dataset_slice(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: 1,
            raw_mode: false,
        },
        0,
        10,
        &GridFilter::default(),
        None,
        0,
        10,
    )
    .unwrap();
    assert_eq!(slice.rows.len(), 5);
    assert_eq!(slice.rows[0].excel_row, 1);
    assert_eq!(slice.rows[0].values[1].as_deref(), Some("100"));
}

#[test]
fn test_06_empty_worksheet() {
    let tmp = TempTestDir::new("t06_empty");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("empty.xlsx");

    let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;
    write_ooxml_workbook(
        &xlsx,
        false,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "BlankSheet",
            state: None,
            sheet_xml,
        }],
        &[],
    );

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.total_rows, 0);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    assert_eq!(cat.sheets.len(), 1);
    let summary = query_dataset_summary(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: 1,
            raw_mode: true,
        },
        &GridFilter::default(),
        &ManualTotalsRequest::default(),
    )
    .unwrap();
    assert_eq!(summary.stats.row_count, 0);
}

#[test]
fn test_07_blank_rows_and_excel_row_numbers_preserved() {
    let tmp = TempTestDir::new("t07_blank_rows");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("blank_rows.xlsx");

    let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>ID</t></is></c><c r="B1" t="inlineStr"><is><t>VAL</t></is></c></row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>R2</t></is></c><c r="B2" t="n"><v>10</v></c></row>
    <row r="5"><c r="A5" t="inlineStr"><is><t>R5</t></is></c><c r="B5" t="n"><v>20</v></c></row>
    <row r="8"><c r="A8" t="inlineStr"><is><t>R8</t></is></c><c r="B8" t="n"><v>30</v></c></row>
  </sheetData>
</worksheet>"#;
    write_ooxml_workbook(
        &xlsx,
        false,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "SparseRows",
            state: None,
            sheet_xml,
        }],
        &[],
    );

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.total_rows, 8);
    assert_eq!(report.total_data_rows, 7);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let slice = query_dataset_slice(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: 1,
            raw_mode: true,
        },
        0,
        5,
        &GridFilter::default(),
        None,
        0,
        20,
    )
    .unwrap();
    assert_eq!(slice.rows.len(), 8);
    let excel_rows: Vec<i64> = slice.rows.iter().map(|r| r.excel_row).collect();
    assert_eq!(excel_rows, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(slice.rows[2].is_blank_row);
    assert!(slice.rows[3].is_blank_row);
    assert!(!slice.rows[4].is_blank_row);
    assert!(slice.rows[5].is_blank_row);
    assert!(slice.rows[6].is_blank_row);
    assert_eq!(slice.rows[7].values[0].as_deref(), Some("R8"));
}

#[test]
fn test_08_blank_columns_preserved() {
    let tmp = TempTestDir::new("t08_blank_cols");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("blank_cols.xlsx");

    let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>COL_A</t></is></c>
      <c r="B1" t="inlineStr"><is><t>COL_B</t></is></c>
      <c r="E1" t="inlineStr"><is><t>COL_E</t></is></c>
    </row>
    <row r="2">
      <c r="A2" t="n"><v>1</v></c>
      <c r="B2" t="n"><v>2</v></c>
      <c r="E2" t="n"><v>5</v></c>
    </row>
  </sheetData>
</worksheet>"#;
    write_ooxml_workbook(
        &xlsx,
        false,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "SparseCols",
            state: None,
            sheet_xml,
        }],
        &[],
    );

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);

    let (_, cat) = open_dataset_connection(&out_db).unwrap();
    let cols = &cat.sheets[0].columns;
    assert_eq!(cols.len(), 5);
    assert_eq!(cols[0].internal_id, "col_0001");
    assert_eq!(cols[1].internal_id, "col_0002");
    assert_eq!(cols[2].internal_id, "col_0003");
    assert_eq!(cols[2].inferred_kind, ColumnKind::Empty);
    assert_eq!(cols[3].internal_id, "col_0004");
    assert_eq!(cols[3].inferred_kind, ColumnKind::Empty);
    assert_eq!(cols[4].internal_id, "col_0005");
    assert_eq!(cols[4].display_header, "COL_E");
}

#[test]
fn test_09_mixed_data_types_and_excel_errors() {
    let tmp = TempTestDir::new("t09_mixed_errors");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("mixed.xlsx");

    let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>MIXED_COL</t></is></c>
      <c r="B1" t="inlineStr"><is><t>BOOL_OR_ERR</t></is></c>
    </row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>TextRow</t></is></c><c r="B2" t="b"><v>1</v></c></row>
    <row r="3"><c r="A3" t="n"><v>42.125</v></c><c r="B3" t="b"><v>0</v></c></row>
    <row r="4"><c r="A4" s="1"><v>45731</v></c><c r="B4" t="e"><v>#DIV/0!</v></c></row>
    <row r="5"><c r="A5" t="e"><v>#N/A</v></c><c r="B5" t="e"><v>#REF!</v></c></row>
  </sheetData>
</worksheet>"#;
    write_ooxml_workbook(
        &xlsx,
        false,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "MixedErrors",
            state: None,
            sheet_xml,
        }],
        &[],
    );

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.total_error_cells, 3);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let target = ActiveDatasetTarget::Sheet {
        sheet_id: 1,
        raw_mode: false,
    };
    let slice = query_dataset_slice(
        &conn,
        &cat,
        &target,
        0,
        5,
        &GridFilter::default(),
        None,
        0,
        10,
    )
    .unwrap();
    assert_eq!(slice.rows.len(), 4);
    assert_eq!(slice.rows[0].values[0].as_deref(), Some("TextRow"));
    assert_eq!(slice.rows[0].values[1].as_deref(), Some("TRUE"));
    assert_eq!(slice.rows[1].values[0].as_deref(), Some("42.125"));
    assert_eq!(slice.rows[1].values[1].as_deref(), Some("FALSE"));
    assert_eq!(slice.rows[2].values[0].as_deref(), Some("2025-03-15"));
    assert_eq!(slice.rows[2].values[1].as_deref(), Some("#DIV/0!"));
    assert_eq!(slice.rows[3].values[0].as_deref(), Some("#N/A"));
    assert_eq!(slice.rows[3].values[1].as_deref(), Some("#REF!"));
    assert_eq!(slice.rows[2].cell_types, "de");
    assert_eq!(slice.rows[3].cell_types, "ee");

    let info = query_cell_inspector(
        &conn,
        &cat,
        &target,
        slice.rows[2].excel_row,
        &cat.sheets[0].columns[1],
        slice.rows[2].values[1].clone(),
        &slice.rows[2].cell_types,
    )
    .unwrap();
    assert_eq!(info.cell_type_label, "Excel Error");
    assert_eq!(info.raw_value.as_deref(), Some("#DIV/0!"));
}

#[test]
fn test_10_large_negatives_zeros_full_precision_copy() {
    let tmp = TempTestDir::new("t10_numeric_precision");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("precision.xlsx");

    let expected_vals = [
        "0",
        "-0.00",
        "-123456789012.3456",
        "99999999999999.9",
        "0.000000125",
        "123456789012345",
    ];
    let mut rows_xml =
        String::from(r#"<row r="1"><c r="A1" t="inlineStr"><is><t>AMT</t></is></c></row>"#);
    for (idx, val) in expected_vals.iter().enumerate() {
        let r = idx + 2;
        rows_xml.push_str(&format!(
            r#"<row r="{r}"><c r="A{r}" t="n"><v>{val}</v></c></row>"#
        ));
    }
    let sheet_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{rows_xml}</sheetData></worksheet>"#
    );
    write_ooxml_workbook(
        &xlsx,
        false,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "Precision",
            state: None,
            sheet_xml: &sheet_xml,
        }],
        &[],
    );

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let target = ActiveDatasetTarget::Sheet {
        sheet_id: 1,
        raw_mode: false,
    };
    let slice = query_dataset_slice(
        &conn,
        &cat,
        &target,
        0,
        5,
        &GridFilter::default(),
        None,
        0,
        20,
    )
    .unwrap();
    let actual: Vec<&str> = slice
        .rows
        .iter()
        .map(|r| r.values[0].as_deref().unwrap())
        .collect();
    assert_eq!(actual, expected_vals);

    let range = CellRange {
        r_min: 0,
        r_max: 5,
        c_min: 0,
        c_max: 0,
    };
    let tsv = build_selection_tsv(range, 0, &slice.rows, 0);
    assert_eq!(tsv, expected_vals.join("\n"));

    let stats = compute_selection_stats(range, 0, &slice.rows, 0, &cat.sheets[0].columns);
    assert_eq!(stats.count, 6);
    assert_eq!(stats.numeric_count, 6);
}

#[test]
fn test_11_leading_zeros_untrimmed_text_and_text_dates() {
    let tmp = TempTestDir::new("t11_leading_zeros");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("text_ids.xlsx");

    let sst = [
        "00010100",
        "00400250",
        "  padded text  ",
        "01-02-2025",
        "Line1\nLine2",
    ];
    let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>ACCT_TXT</t></is></c>
      <c r="B1" t="inlineStr"><is><t>NOTE</t></is></c>
    </row>
    <row r="2"><c r="A2" t="s"><v>0</v></c><c r="B2" t="s"><v>2</v></c></row>
    <row r="3"><c r="A3" t="s"><v>1</v></c><c r="B3" t="s"><v>4</v></c></row>
    <row r="4"><c r="A4" t="s"><v>3</v></c><c r="B4" t="inlineStr"><is><t xml:space="preserve">  trailing </t></is></c></row>
  </sheetData>
</worksheet>"#;
    write_ooxml_workbook(
        &xlsx,
        false,
        &sst,
        None,
        &[OoxmlSheetSpec {
            name: "TextIds",
            state: None,
            sheet_xml,
        }],
        &[],
    );

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let slice = query_dataset_slice(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: 1,
            raw_mode: false,
        },
        0,
        5,
        &GridFilter::default(),
        None,
        0,
        10,
    )
    .unwrap();
    assert_eq!(slice.rows[0].values[0].as_deref(), Some("00010100"));
    assert_eq!(slice.rows[0].values[1].as_deref(), Some("  padded text  "));
    assert_eq!(slice.rows[1].values[0].as_deref(), Some("00400250"));
    assert_eq!(slice.rows[1].values[1].as_deref(), Some("Line1\nLine2"));
    assert_eq!(slice.rows[2].values[0].as_deref(), Some("01-02-2025"));
    assert_eq!(slice.rows[2].values[1].as_deref(), Some("  trailing "));
    assert_eq!(slice.rows[2].cell_types, "ss");
}

#[test]
fn test_12_dates_timestamps_1900_1904_and_invalid_dates() {
    let tmp = TempTestDir::new("t12_dates");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();

    // Workbook 1: 1900 epoch + timestamps + invalid text date in same column
    let wb1 = in_dir.join("dates_1900.xlsx");
    let s1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>TX_DT</t></is></c></row>
    <row r="2"><c r="A2" s="1"><v>45731</v></c></row>
    <row r="3"><c r="A3" s="2"><v>45731.5</v></c></row>
    <row r="4"><c r="A4" t="inlineStr"><is><t>2025-99-99-INVALID</t></is></c></row>
  </sheetData>
</worksheet>"#;
    write_ooxml_workbook(
        &wb1,
        false,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "Dates1900",
            state: None,
            sheet_xml: s1,
        }],
        &[],
    );

    // Workbook 2: 1904 epoch
    let wb2 = in_dir.join("dates_1904.xlsx");
    let s2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>TX_DT</t></is></c></row>
    <row r="2"><c r="A2" s="1"><v>0</v></c></row>
    <row r="3"><c r="A3" s="2"><v>44269.25</v></c></row>
  </sheetData>
</worksheet>"#;
    write_ooxml_workbook(
        &wb2,
        true,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "Dates1904",
            state: None,
            sheet_xml: s2,
        }],
        &[],
    );

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let s1900 = cat
        .sheets
        .iter()
        .find(|s| s.sheet_name == "Dates1900")
        .unwrap();
    let s1904 = cat
        .sheets
        .iter()
        .find(|s| s.sheet_name == "Dates1904")
        .unwrap();

    let sl1 = query_dataset_slice(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: s1900.sheet_id,
            raw_mode: false,
        },
        0,
        5,
        &GridFilter::default(),
        None,
        0,
        10,
    )
    .unwrap();
    assert_eq!(sl1.rows.len(), 3);
    assert_eq!(sl1.rows[0].values[0].as_deref(), Some("2025-03-15"));
    assert_eq!(
        sl1.rows[1].values[0].as_deref(),
        Some("2025-03-15 12:00:00")
    );
    assert_eq!(sl1.rows[2].values[0].as_deref(), Some("2025-99-99-INVALID"));

    let sl2 = query_dataset_slice(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: s1904.sheet_id,
            raw_mode: false,
        },
        0,
        5,
        &GridFilter::default(),
        None,
        0,
        10,
    )
    .unwrap();
    assert_eq!(sl2.rows.len(), 2);
    assert_eq!(sl2.rows[0].values[0].as_deref(), Some("1904-01-01"));
    assert_eq!(
        sl2.rows[1].values[0].as_deref(),
        Some("2025-03-15 06:00:00")
    );
}

#[test]
fn test_13_formulas_normal_and_shared() {
    let tmp = TempTestDir::new("t13_formulas");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("formulas.xlsx");

    let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>ITEM</t></is></c>
      <c r="B1" t="inlineStr"><is><t>NET</t></is></c>
      <c r="C1" t="inlineStr"><is><t>TAX</t></is></c>
      <c r="D1" t="inlineStr"><is><t>GROSS</t></is></c>
      <c r="E1" t="inlineStr"><is><t>TAG</t></is></c>
    </row>
    <row r="2">
      <c r="A2" t="inlineStr"><is><t>Inv1</t></is></c>
      <c r="B2" t="n"><v>100</v></c>
      <c r="C2" t="n"><v>10</v></c>
      <c r="D2" t="n"><f t="shared" ref="D2:D3" si="0">B2+C2</f><v>110</v></c>
      <c r="E2" t="str"><f>CONCAT(A2,"-OK")</f><v>Inv1-OK</v></c>
    </row>
    <row r="3">
      <c r="A3" t="inlineStr"><is><t>Inv2</t></is></c>
      <c r="B3" t="n"><v>250</v></c>
      <c r="C3" t="n"><v>25</v></c>
      <c r="D3" t="n"><f t="shared" si="0"/><v>275</v></c>
      <c r="E3" t="inlineStr"><is><t>Manual</t></is></c>
    </row>
  </sheetData>
</worksheet>"#;
    write_ooxml_workbook(
        &xlsx,
        false,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "Formulas",
            state: None,
            sheet_xml,
        }],
        &[],
    );

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    // Shared slave explicitly flags WARNING (`shared_formula_slave`) while preserving formula + cached value
    assert_eq!(report.overall_status, ValidationStatus::Warning);
    assert_eq!(report.total_formula_cells, 3);
    assert!(report.sheets[0]
        .unsupported_features
        .contains(&"shared_formula_slave".to_string()));

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let target = ActiveDatasetTarget::Sheet {
        sheet_id: 1,
        raw_mode: false,
    };
    let slice = query_dataset_slice(
        &conn,
        &cat,
        &target,
        0,
        10,
        &GridFilter::default(),
        None,
        0,
        10,
    )
    .unwrap();
    assert_eq!(slice.rows[0].values[3].as_deref(), Some("110"));
    assert_eq!(slice.rows[0].values[4].as_deref(), Some("Inv1-OK"));
    assert_eq!(slice.rows[0].cell_types, "snnNS");
    assert_eq!(slice.rows[1].values[3].as_deref(), Some("275"));
    assert_eq!(slice.rows[1].cell_types, "snnNs");

    let insp_slave = query_cell_inspector(
        &conn,
        &cat,
        &target,
        3,
        &cat.sheets[0].columns[3],
        slice.rows[1].values[3].clone(),
        &slice.rows[1].cell_types,
    )
    .unwrap();
    assert_eq!(insp_slave.formula_expr.as_deref(), Some("B3+C3"));
    assert_eq!(insp_slave.formula_kind.as_deref(), Some("shared_ref"));

    let insp_norm = query_cell_inspector(
        &conn,
        &cat,
        &target,
        2,
        &cat.sheets[0].columns[4],
        slice.rows[0].values[4].clone(),
        &slice.rows[0].cell_types,
    )
    .unwrap();
    assert_eq!(
        insp_norm.formula_expr.as_deref(),
        Some("CONCAT(A2,\"-OK\")")
    );
    assert_eq!(insp_norm.formula_kind.as_deref(), Some("normal"));
}

#[test]
fn test_14_and_15_multiple_workbooks_sheets_and_optional_combined() {
    let tmp = TempTestDir::new("t14_t15_multi_wb_schema");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();

    // Workbook 1: S1 & S2 have identical ordered headers INCLUDING exact blank & duplicate positions!
    let mut wb1 = Workbook::new();
    for (sidx, sname) in ["Jan", "Feb"].iter().enumerate() {
        let ws = wb1.add_worksheet();
        ws.set_name(*sname).unwrap();
        ws.write_string(0, 0, "TRN_DT").unwrap();
        // col B blank header intentionally
        ws.write_string(0, 2, "AMOUNT").unwrap();
        ws.write_string(0, 3, "AMOUNT").unwrap();

        ws.write_string(1, 0, "2025-01-01").unwrap();
        ws.write_string(1, 1, format!("B-{sname}")).unwrap();
        ws.write_number(1, 2, (sidx + 1) as f64 * 100.0).unwrap();
        ws.write_number(1, 3, (sidx + 1) as f64 * 10.0).unwrap();
    }
    // Workbook 1 S3 has different column order (blank is col D, not col B) -> MUST NOT combine!
    let ws3 = wb1.add_worksheet();
    ws3.set_name("DifferentOrder").unwrap();
    ws3.write_string(0, 0, "TRN_DT").unwrap();
    ws3.write_string(0, 1, "AMOUNT").unwrap();
    ws3.write_string(0, 2, "AMOUNT").unwrap();
    ws3.write_string(1, 0, "2025-01-05").unwrap();
    ws3.write_number(1, 1, 55.0).unwrap();
    ws3.write_number(1, 2, 66.0).unwrap();
    wb1.save(in_dir.join("wb_one.xlsx")).unwrap();

    // Workbook 2: One matching sheet (same as Jan/Feb) + one extra-col sheet
    let mut wb2 = Workbook::new();
    let ws2a = wb2.add_worksheet();
    ws2a.set_name("Mar").unwrap();
    ws2a.write_string(0, 0, "TRN_DT").unwrap();
    ws2a.write_string(0, 2, "AMOUNT").unwrap();
    ws2a.write_string(0, 3, "AMOUNT").unwrap();
    ws2a.write_string(1, 0, "2025-03-01").unwrap();
    ws2a.write_string(1, 1, "B-Mar").unwrap();
    ws2a.write_number(1, 2, 300.0).unwrap();
    ws2a.write_number(1, 3, 30.0).unwrap();

    let ws2b = wb2.add_worksheet();
    ws2b.set_name("ExtraCols").unwrap();
    ws2b.write_string(0, 0, "VENDOR_CODE").unwrap();
    ws2b.write_string(0, 1, "BALANCE").unwrap();
    ws2b.write_string(1, 0, "V001").unwrap();
    ws2b.write_number(1, 1, 999.0).unwrap();
    wb2.save(in_dir.join("wb_two.xlsx")).unwrap();

    // Workbook 3: Single sheet with distinct structure
    let mut wb3 = Workbook::new();
    let ws3a = wb3.add_worksheet();
    ws3a.set_name("FX_Rates").unwrap();
    ws3a.write_string(0, 0, "CCY").unwrap();
    ws3a.write_string(0, 1, "RATE").unwrap();
    ws3a.write_string(1, 0, "EUR").unwrap();
    ws3a.write_number(1, 1, 1.09).unwrap();
    wb3.save(in_dir.join("wb_three.xlsx")).unwrap();

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.total_workbooks, 3);
    assert_eq!(report.total_sheets, 6);
    assert_eq!(report.schema_groups.len(), 1);
    assert_eq!(report.schema_groups[0].sheet_count, 3);
    assert_eq!(report.schema_groups[0].column_count, 4);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    assert_eq!(cat.workbooks.len(), 3);
    assert_eq!(cat.sheets.len(), 6);
    assert_eq!(cat.schema_groups.len(), 1);

    let combined = query_dataset_slice(
        &conn,
        &cat,
        &ActiveDatasetTarget::CombinedGroup {
            group_id: cat.schema_groups[0].group_id,
        },
        0,
        10,
        &GridFilter::default(),
        None,
        0,
        20,
    )
    .unwrap();
    assert_eq!(combined.rows.len(), 3);
    let src_sheets: BTreeSet<&str> = combined
        .rows
        .iter()
        .filter_map(|r| r.source_sheet.as_deref())
        .collect();
    assert_eq!(src_sheets, BTreeSet::from(["Feb", "Jan", "Mar"]));

    // Confirm incompatible sheets remained independent and unaffected
    let diff = cat
        .sheets
        .iter()
        .find(|s| s.sheet_name == "DifferentOrder")
        .unwrap();
    assert_eq!(diff.columns.len(), 3);
    let fx = cat
        .sheets
        .iter()
        .find(|s| s.sheet_name == "FX_Rates")
        .unwrap();
    assert_eq!(fx.columns.len(), 2);
}

#[test]
fn test_16_corrupted_workbook_and_unsupported_features() {
    let tmp = TempTestDir::new("t16_corrupt_unsup");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();

    // Workbook 1: valid sheet PLUS unsupported features (comments + hidden sheet)
    let valid_wb = in_dir.join("has_unsupported.xlsx");
    let vis_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>ACC</t></is></c></row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>001</t></is></c></row>
  </sheetData>
</worksheet>"#;
    let hid_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>SECRET_NOTE</t></is></c></row>
  </sheetData>
</worksheet>"#;
    write_ooxml_workbook(
        &valid_wb,
        false,
        &[],
        None,
        &[
            OoxmlSheetSpec {
                name: "Visible",
                state: None,
                sheet_xml: vis_xml,
            },
            OoxmlSheetSpec {
                name: "HiddenTab",
                state: Some("hidden"),
                sheet_xml: hid_xml,
            },
        ],
        &[(
            "xl/comments1.xml",
            r#"<comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"/>"#,
        )],
    );

    // Workbook 2: corrupted zip bytes
    std::fs::write(
        in_dir.join("broken_client.xlsx"),
        b"NOT_A_VALID_ZIP_FILE_CORRUPTED",
    )
    .unwrap();

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    // Overall FAIL because broken_client.xlsx failed, but valid sheets are NOT dropped
    assert_eq!(report.overall_status, ValidationStatus::Fail);
    assert!(report.failed_sheets >= 1);
    assert!(report.warning_sheets >= 1);
    assert!(report.log_path.is_file());

    let corrupt_rec = report
        .sheets
        .iter()
        .find(|s| s.workbook_name == "broken_client.xlsx")
        .unwrap();
    assert_eq!(corrupt_rec.validation_status, ValidationStatus::Fail);
    assert!(corrupt_rec.import_error.is_some());

    let hidden_rec = report
        .sheets
        .iter()
        .find(|s| s.sheet_name == "HiddenTab")
        .unwrap();
    assert_eq!(hidden_rec.validation_status, ValidationStatus::Warning);
    assert!(hidden_rec
        .unsupported_features
        .iter()
        .any(|u| u.contains("comments")));
    assert!(hidden_rec
        .unsupported_features
        .iter()
        .any(|u| u.contains("hidden_sheet")));
}

#[test]
fn test_17_cancelled_import_and_checkpoint_resume() {
    let tmp = TempTestDir::new("t17_cancel_resume");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();

    let mut wb = Workbook::new();
    for sname in ["S1", "S2"] {
        let ws = wb.add_worksheet();
        ws.set_name(sname).unwrap();
        ws.write_string(0, 0, "COL_A").unwrap();
        ws.write_string(0, 1, "COL_B").unwrap();
        for r in 1..=200u32 {
            ws.write_string(r, 0, format!("{sname}-{r}")).unwrap();
            ws.write_number(r, 1, r as f64).unwrap();
        }
    }
    wb.save(in_dir.join("resume_wb.xlsx")).unwrap();

    // 1. Pre-cancelled run fails cleanly and leaves no final or temp DuckDB files
    let cancelled_db = tmp.join("cancelled.duckdb");
    let cancel_true = Arc::new(AtomicBool::new(true));
    let cancel_res = run_lossless_ingest(
        default_test_ingest_config(in_dir.clone(), cancelled_db.clone()),
        cancel_true,
        |_| {},
    );
    assert!(cancel_res.is_err());
    assert!(!cancelled_db.exists());
    let leftover_tmp: Vec<_> = std::fs::read_dir(&tmp.path)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("rustd_tmp_"))
        .collect();
    assert!(leftover_tmp.is_empty());

    // 2. Sharded Parquet initial run + resume run using checkpoints
    let sharded_db = tmp.join("sharded.duckdb");
    let shards_dir = tmp.join("shards");
    let mut cfg = default_test_ingest_config(in_dir, sharded_db.clone());
    cfg.output_format = OutputFormat::ShardedParquet;
    cfg.sharded_parquet_dir = Some(shards_dir.clone());
    cfg.resume_from_checkpoints = true;

    let cancel_false = Arc::new(AtomicBool::new(false));
    let first = run_lossless_ingest(cfg.clone(), Arc::clone(&cancel_false), |_| {}).unwrap();
    assert_eq!(first.overall_status, ValidationStatus::Pass);
    assert_eq!(first.reused_shards, 0);
    assert!(shards_dir.join("manifest.json").is_file());

    let second = run_lossless_ingest(cfg, cancel_false, |_| {}).unwrap();
    assert_eq!(second.overall_status, ValidationStatus::Pass);
    assert_eq!(second.reused_shards, second.total_sheets);
    assert_eq!(second.total_rows, first.total_rows);
    assert_eq!(second.total_data_rows, first.total_data_rows);
}

#[test]
fn test_18_large_100k_rows_2d_virtualization_filters_and_exports() {
    let tmp = TempTestDir::new("t18_100k_virtual");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();

    let mut wb = Workbook::new();
    for s_idx in 0..2u32 {
        let ws = wb.add_worksheet();
        ws.set_name(format!("GL_{s_idx}")).unwrap();
        let hdrs = [
            "TX_DATE", "REF_ID", "ACCT", "DEPT", "CCY", "DR", "CR", "NOTE",
        ];
        for (c, h) in hdrs.iter().enumerate() {
            ws.write_string(0, c as u16, *h).unwrap();
        }
        for r in 0..50_000u32 {
            let row1 = r + 1;
            ws.write_string(
                row1,
                0,
                if r % 2 == 0 {
                    "2025-05-01"
                } else {
                    "2025-05-02"
                },
            )
            .unwrap();
            ws.write_string(row1, 1, format!("REF-{s_idx}-{r:06}"))
                .unwrap();
            ws.write_string(row1, 2, if r % 4 == 0 { "001001" } else { "002002" })
                .unwrap();
            ws.write_string(row1, 3, if r % 5 == 0 { "AUDIT" } else { "OPS" })
                .unwrap();
            ws.write_string(row1, 4, if r % 3 == 0 { "EUR" } else { "USD" })
                .unwrap();
            ws.write_number(row1, 5, (r % 500) as f64 + 1.25).unwrap();
            ws.write_number(row1, 6, (r % 250) as f64 + 0.50).unwrap();
            ws.write_string(row1, 7, "Bulk 100k row").unwrap();
        }
    }
    wb.save(in_dir.join("scale_100k.xlsx")).unwrap();

    let out_db = tmp.join("scale_100k.duckdb");
    let mut cfg = default_test_ingest_config(in_dir, out_db.clone());
    cfg.perf.batch_size = 10_000;
    cfg.perf.parquet_chunk_rows = 50_000;

    let observed_stages = Arc::new(Mutex::new(Vec::<ImportStage>::new()));
    let st_ref = Arc::clone(&observed_stages);
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(cfg, cancel, move |snap| {
        st_ref.lock().unwrap().push(snap.stage);
    })
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.total_data_rows, 100_000);

    let stages = observed_stages.lock().unwrap();
    assert!(stages.contains(&ImportStage::ScanningWorkbooks));
    assert!(stages.contains(&ImportStage::ValidatingData));
    assert!(stages.contains(&ImportStage::Completed));

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    assert_eq!(cat.schema_groups.len(), 1);
    let combined_target = ActiveDatasetTarget::CombinedGroup {
        group_id: cat.schema_groups[0].group_id,
    };

    let sum = query_dataset_summary(
        &conn,
        &cat,
        &combined_target,
        &GridFilter::default(),
        &ManualTotalsRequest::default(),
    )
    .unwrap();
    assert_eq!(sum.stats.row_count, 100_000);

    // 2D window: fetch ONLY columns 2..6 (width 4) and rows 50_000..50_100
    let slice = query_dataset_slice(
        &conn,
        &cat,
        &combined_target,
        2,
        4,
        &GridFilter::default(),
        Some(&SortSpec {
            col_id: "col_0006".to_string(),
            ascending: false,
        }),
        50_000,
        100,
    )
    .unwrap();
    assert_eq!(slice.col_slice_start, 2);
    assert_eq!(slice.rows.len(), 100);
    assert_eq!(slice.rows[0].values.len(), 4);

    // Filter scoped to specific columns (`search_columns: ["col_0002"]`) + numeric range filter
    let mut filter = GridFilter {
        quick_search: "REF-1-049999".to_string(),
        search_columns: vec!["col_0002".to_string()],
        columns: Default::default(),
    };
    let single =
        query_dataset_slice(&conn, &cat, &combined_target, 0, 8, &filter, None, 0, 50).unwrap();
    assert_eq!(single.rows.len(), 1);

    filter.quick_search.clear();
    filter.search_columns.clear();
    filter.columns.insert(
        "col_0005".to_string(),
        ColumnFilter {
            selected_values: Some(vec!["EUR".to_string()]),
            include_blanks: false,
            ..Default::default()
        },
    );
    let distinct = query_distinct_values(
        &conn,
        &cat,
        &combined_target,
        "col_0005",
        &GridFilter::default(),
        "",
        20,
    )
    .unwrap();
    assert_eq!(distinct.len(), 2);

    let rstats = query_range_stats(
        &conn,
        &cat,
        &combined_target,
        &filter,
        None,
        CellRange {
            r_min: 0,
            r_max: 199,
            c_min: 5,
            c_max: 5,
        },
    )
    .unwrap();
    assert_eq!(rstats.count, 200);
    assert_eq!(rstats.numeric_count, 200);
    assert!(rstats.sum > 0.0);

    // Verify CSV, XLSX, and Parquet exports on filtered view
    let csv_out = tmp.join("export.csv");
    let xlsx_out = tmp.join("export.xlsx");
    let pq_out = tmp.join("export.parquet");
    let csv_rows =
        export_dataset_csv(&conn, &cat, &combined_target, &filter, None, &csv_out).unwrap();
    let (xlsx_rows, truncated) =
        export_dataset_xlsx(&conn, &cat, &combined_target, &filter, None, &xlsx_out).unwrap();
    let pq_rows =
        export_dataset_parquet(&conn, &cat, &combined_target, &filter, None, &pq_out).unwrap();
    assert_eq!(csv_rows, xlsx_rows);
    assert_eq!(csv_rows, pq_rows);
    assert!(csv_rows > 30_000);
    assert!(!truncated);
    assert!(csv_out.is_file());
    assert!(xlsx_out.is_file());
    assert!(pq_out.is_file());
}

#[test]
fn test_19_duplicate_gl_transactions_not_deduplicated() {
    let tmp = TempTestDir::new("t19_dup_rows");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("dup_rows.xlsx");

    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.set_name("IdenticalTx").unwrap();
    ws.write_string(0, 0, "DOC_NO").unwrap();
    ws.write_string(0, 1, "ACCT").unwrap();
    ws.write_string(0, 2, "AMOUNT").unwrap();
    for r in 1..=5u32 {
        ws.write_string(r, 0, "JRN-999").unwrap();
        ws.write_string(r, 1, "0050100").unwrap();
        ws.write_number(r, 2, 250.75).unwrap();
    }
    wb.save(&xlsx).unwrap();

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.total_data_rows, 5);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let sum = query_dataset_summary(
        &conn,
        &cat,
        &ActiveDatasetTarget::Sheet {
            sheet_id: 1,
            raw_mode: false,
        },
        &GridFilter::default(),
        &ManualTotalsRequest::default(),
    )
    .unwrap();
    assert_eq!(sum.stats.row_count, 5);
}

#[test]
fn test_20_reconciliation_pass_fail_and_exhaustive_cell_recovery() {
    let tmp = TempTestDir::new("t20_reconciliation");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("verify_all.xlsx");

    let sheet_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>ACC</t></is></c>
      <c r="B1" t="inlineStr"><is><t>AMT</t></is></c>
      <c r="C1" t="inlineStr"><is><t>CALC</t></is></c>
    </row>
    <row r="2">
      <c r="A2" t="inlineStr"><is><t>00100</t></is></c>
      <c r="B2" t="n"><v>-42.125</v></c>
      <c r="C2" t="n"><f>B2*2</f><v>-84.25</v></c>
    </row>
    <row r="3">
      <c r="A3" t="inlineStr"><is><t>00200</t></is></c>
      <c r="B3" t="n"><v>10.5</v></c>
      <c r="C3" t="e"><v>#DIV/0!</v></c>
    </row>
  </sheetData>
</worksheet>"#;
    write_ooxml_workbook(
        &xlsx,
        false,
        &[],
        None,
        &[OoxmlSheetSpec {
            name: "AuditCheck",
            state: None,
            sheet_xml,
        }],
        &[],
    );

    let out_db = tmp.join("out.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.sheets[0].cells_verified, 9);

    // Exhaustive cell-by-cell recovery check directly on raw_sheet_000001 + _rustd_formulas
    {
        let conn = Connection::open(&out_db).unwrap();
        let mut stmt = conn
            .prepare("SELECT _excel_row, _cell_types, col_0001, col_0002, col_0003 FROM raw_sheet_000001 ORDER BY _excel_row")
            .unwrap();
        type RecoveredRow = (i64, String, Option<String>, Option<String>, Option<String>);
        let recovered: Vec<RecoveredRow> = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            recovered,
            vec![
                (
                    1,
                    "sss".into(),
                    Some("ACC".into()),
                    Some("AMT".into()),
                    Some("CALC".into())
                ),
                (
                    2,
                    "snN".into(),
                    Some("00100".into()),
                    Some("-42.125".into()),
                    Some("-84.25".into())
                ),
                (
                    3,
                    "sne".into(),
                    Some("00200".into()),
                    Some("10.5".into()),
                    Some("#DIV/0!".into())
                ),
            ]
        );
        let f_expr: String = conn
            .query_row(
                "SELECT formula_expr FROM _rustd_formulas WHERE sheet_id = 1 AND excel_row = 2 AND col_pos = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(f_expr, "B2*2");

        // Now tamper with a stored cell and confirm reconcile_sheet detects FAIL!
        conn.execute(
            "UPDATE raw_sheet_000001 SET col_0001 = '100' WHERE _excel_row = 2",
            [],
        )
        .unwrap();
        let rec_in = SheetReconcileInput {
            sheet_id: 1,
            workbook_name: "verify_all.xlsx".into(),
            workbook_path: None,
            sheet_name: "AuditCheck".into(),
            sheet_index: 0,
            raw_table_name: "raw_sheet_000001".into(),
            declared_dimension: None,
            observed_dimension: Some("A1:C3".into()),
            original_row_count: 3,
            data_row_count: 2,
            original_col_count: 3,
            original_non_empty_cells: 9,
            original_string_cells: 5,
            original_number_cells: 3,
            original_date_cells: 0,
            original_bool_cells: 0,
            original_error_cells: 1,
            original_formula_cells: 1,
            col_internal_ids: vec!["col_0001".into(), "col_0002".into(), "col_0003".into()],
            sample_checks: vec![CellSampleCheck {
                excel_row: 2,
                col_pos: 0,
                expected_value: Some("00100".into()),
                expected_type_char: 's',
                expected_formula: None,
            }],
            unsupported_features: Vec::new(),
            conversion_warnings: Vec::new(),
            import_error: None,
            reused_cached_shard: false,
        };
        let fail_rec = reconcile_sheet(&conn, &rec_in).unwrap();
        assert_eq!(fail_rec.validation_status, ValidationStatus::Fail);
        assert!(!fail_rec.mismatches.is_empty());
    }
}

#[test]
fn test_21_manual_column_sums_and_net_with_filters_and_skipped_text() {
    let tmp = TempTestDir::new("t21_manual_totals");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();

    // Workbook 1 and 2 have identical headers including misspelled "CRDIT" and "DEBIT"
    for (fname, rows) in [
        (
            "gl_a.xlsx",
            vec![
                ("USD", "100.50", "40.25"),
                ("KHR", "N/A", "10.00"),
                ("USD", "50.00", "20.25"),
            ],
        ),
        (
            "gl_b.xlsx",
            vec![("USD", "25.00", "15.00"), ("KHR", "10.00", "5.00")],
        ),
    ] {
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        ws.set_name("GL").unwrap();
        ws.write_string(0, 0, "CCY").unwrap();
        ws.write_string(0, 1, "DEBIT").unwrap();
        ws.write_string(0, 2, "CRDIT").unwrap();
        for (idx, (ccy, dr, cr)) in rows.iter().enumerate() {
            let r = (idx + 1) as u32;
            ws.write_string(r, 0, *ccy).unwrap();
            if let Ok(n) = dr.parse::<f64>() {
                ws.write_number(r, 1, n).unwrap();
            } else {
                ws.write_string(r, 1, *dr).unwrap();
            }
            ws.write_number(r, 2, cr.parse::<f64>().unwrap()).unwrap();
        }
        wb.save(in_dir.join(fname)).unwrap();
    }

    let out_db = tmp.join("manual_totals.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let sheet_target = ActiveDatasetTarget::Sheet {
        sheet_id: 1,
        raw_mode: false,
    };

    let req = ManualTotalsRequest {
        sum_cols: vec!["col_0002".to_string(), "col_0003".to_string()],
        net_pair: Some(("col_0002".to_string(), "col_0003".to_string())),
    };
    let res = query_dataset_summary(&conn, &cat, &sheet_target, &GridFilter::default(), &req)
        .unwrap();
    assert_eq!(res.stats.row_count, 3);
    assert_eq!(res.stats.column_sums.len(), 2);
    // DEBIT has 100.50 + 50.00 = 150.50, and 1 non-numeric "N/A"
    assert!((res.stats.column_sums[0].sum - 150.50).abs() < 1e-9);
    assert_eq!(res.stats.column_sums[0].numeric_count, 2);
    assert_eq!(res.stats.column_sums[0].non_empty_count, 3);
    assert_eq!(res.stats.column_sums[0].skipped_non_numeric, 1);
    // CRDIT has 40.25 + 10.00 + 20.25 = 70.50, 0 skipped
    assert!((res.stats.column_sums[1].sum - 70.50).abs() < 1e-9);
    assert_eq!(res.stats.column_sums[1].skipped_non_numeric, 0);

    let net = res.stats.net_total.as_ref().expect("net_total present");
    assert!((net.net - 80.0).abs() < 1e-9);
    assert_eq!(net.skipped_a, 1);
    assert_eq!(net.skipped_b, 0);

    // Filtered summary across CombinedGroup (CCY == "USD")
    assert_eq!(cat.schema_groups.len(), 1);
    let comb_target = ActiveDatasetTarget::CombinedGroup {
        group_id: cat.schema_groups[0].group_id,
    };
    let mut filter = GridFilter::default();
    filter.columns.insert(
        "col_0001".to_string(),
        ColumnFilter {
            selected_values: Some(vec!["USD".to_string()]),
            ..Default::default()
        },
    );
    let comb_res = query_dataset_summary(&conn, &cat, &comb_target, &filter, &req).unwrap();
    assert_eq!(comb_res.stats.row_count, 3);
    // USD DEBIT = 100.50 + 50.00 + 25.00 = 175.50; CRDIT = 40.25 + 20.25 + 15.00 = 75.50
    assert!((comb_res.stats.column_sums[0].sum - 175.50).abs() < 1e-9);
    assert_eq!(comb_res.stats.column_sums[0].skipped_non_numeric, 0);
    assert!((comb_res.stats.net_total.unwrap().net - 100.0).abs() < 1e-9);
}

#[test]
fn test_22_in_place_repair_retry_and_replace_duckdb_and_sharded() {
    for output_format in [OutputFormat::DuckDb, OutputFormat::ShardedParquet] {
        let tmp = TempTestDir::new(if output_format == OutputFormat::DuckDb {
            "t22_repair_duckdb"
        } else {
            "t22_repair_sharded"
        });
        let in_dir = tmp.join("in");
        let fixed_dir = tmp.join("fixed");
        std::fs::create_dir_all(&in_dir).unwrap();
        std::fs::create_dir_all(&fixed_dir).unwrap();

        // Workbook 1: valid
        let wb1_path = in_dir.join("01_good.xlsx");
        {
            let mut wb = Workbook::new();
            let ws = wb.add_worksheet();
            ws.set_name("Export Worksheet").unwrap();
            ws.write_string(0, 0, "ACCT").unwrap();
            ws.write_string(0, 1, "AMT").unwrap();
            ws.write_string(1, 0, "00100").unwrap();
            ws.write_number(1, 1, 250.5).unwrap();
            wb.save(&wb1_path).unwrap();
        }

        // Workbook 2: corrupted zip bytes (will FAIL during initial ingest)
        let wb2_path = in_dir.join("02_broken.xlsx");
        std::fs::write(&wb2_path, b"not a valid xlsx zip file").unwrap();

        let out_db = tmp.join("audit.duckdb");
        let mut cfg = default_test_ingest_config(in_dir, out_db.clone());
        cfg.output_format = output_format;
        if output_format == OutputFormat::ShardedParquet {
            cfg.sharded_parquet_dir = Some(tmp.join("shards"));
            cfg.resume_from_checkpoints = true;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let initial_report = run_lossless_ingest(cfg, Arc::clone(&cancel), |_| {}).unwrap();
        assert_eq!(initial_report.overall_status, ValidationStatus::Fail);
        assert_eq!(initial_report.passed_sheets, 1);
        assert_eq!(initial_report.failed_sheets, 1);
        assert!(initial_report.schema_groups.is_empty());

        // Reopen DB from disk and verify saved audit report loads with workbook_path + FAIL status
        let (conn_before, _cat_before) = open_dataset_connection(&out_db).unwrap();
        let loaded_before = load_saved_audit_report(&conn_before, &out_db)
            .unwrap()
            .expect("saved audit report exists");
        assert_eq!(loaded_before.overall_status, ValidationStatus::Fail);
        assert_eq!(loaded_before.failed_sheets, 1);
        let failed_sheet = loaded_before
            .sheets
            .iter()
            .find(|s| s.validation_status == ValidationStatus::Fail)
            .expect("failed sheet present")
            .clone();
        assert_eq!(failed_sheet.workbook_path.as_deref(), Some(wb2_path.as_path()));
        drop(conn_before);

        // Create replacement valid Excel file with matching schema
        let fixed_path = fixed_dir.join("02_fixed.xlsx");
        {
            let mut wb = Workbook::new();
            let ws = wb.add_worksheet();
            ws.set_name("Export Worksheet").unwrap();
            ws.write_string(0, 0, "ACCT").unwrap();
            ws.write_string(0, 1, "AMT").unwrap();
            ws.write_string(1, 0, "00200").unwrap();
            ws.write_number(1, 1, 750.25).unwrap();
            ws.write_string(2, 0, "00300").unwrap();
            ws.write_number(2, 1, 99.75).unwrap();
            wb.save(&fixed_path).unwrap();
        }

        // Repair only the failed sheet in-place
        let repaired_report = repair_sheets_in_db(
            RepairConfig {
                db_path: out_db.clone(),
                repairs: vec![SheetRepairSpec {
                    sheet_id: failed_sheet.sheet_id,
                    source_path: fixed_path.clone(),
                    source_sheet_name: "Export Worksheet".to_string(),
                }],
                perf: PerformanceConfig::default_for_32gb(),
            },
            cancel,
            |_| {},
        )
        .unwrap();

        assert_eq!(repaired_report.overall_status, ValidationStatus::Pass);
        assert_eq!(repaired_report.passed_sheets, 2);
        assert_eq!(repaired_report.failed_sheets, 0);
        assert_eq!(repaired_report.total_data_rows, 3);
        assert_eq!(repaired_report.schema_groups.len(), 1);

        // Verify untouched workbook 1 and repaired workbook 2 + combined view all work cleanly
        let (conn_after, cat_after) = open_dataset_connection(&out_db).unwrap();
        assert_eq!(cat_after.import_status, "COMPLETE");
        assert_eq!(cat_after.schema_groups.len(), 1);

        let comb_target = ActiveDatasetTarget::CombinedGroup {
            group_id: cat_after.schema_groups[0].group_id,
        };
        let sum_res = query_dataset_summary(
            &conn_after,
            &cat_after,
            &comb_target,
            &GridFilter::default(),
            &ManualTotalsRequest {
                sum_cols: vec!["col_0002".to_string()],
                net_pair: None,
            },
        )
        .unwrap();
        assert_eq!(sum_res.stats.row_count, 3);
        // 250.5 + 750.25 + 99.75 = 1100.50
        assert!((sum_res.stats.column_sums[0].sum - 1100.50).abs() < 1e-9);
    }
}

#[test]
fn test_23_parallel_parquet_ingest_no_extension_race() {
    let tmp = TempTestDir::new("t23_parallel_parquet");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();

    for i in 1..=6 {
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        ws.set_name("Data").unwrap();
        ws.write_string(0, 0, "ID").unwrap();
        ws.write_string(0, 1, "AMT").unwrap();
        for r in 1..=50u32 {
            ws.write_string(r, 0, format!("W{i}-R{r}")).unwrap();
            ws.write_number(r, 1, (r * i) as f64).unwrap();
        }
        wb.save(in_dir.join(format!("wb_{i:02}.xlsx"))).unwrap();
    }

    let out_db = tmp.join("parallel.duckdb");
    let mut cfg = default_test_ingest_config(in_dir, out_db);
    cfg.perf.max_workers = 4;
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(cfg, cancel, |_| {}).unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);
    assert_eq!(report.passed_sheets, 6);
    assert_eq!(report.failed_sheets, 0);
    assert_eq!(report.total_data_rows, 300);
}

#[test]
fn test_24_literal_filter_escaping_nan_inf_summary_and_readonly_sql_edge_cases() {
    let tmp = TempTestDir::new("t24_filter_nan_sql");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("edge_filters.xlsx");

    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.set_name("EdgeData").unwrap();
    ws.write_string(0, 0, "TAG").unwrap();
    ws.write_string(0, 1, "AMT").unwrap();

    let rows = [
        ("100%_a\\b'c", Some(100.50), None),
        ("1000_axb'c", None, Some("NaN")),
        ("alpha", None, Some("Infinity")),
        ("beta", Some(-25.25), None),
        ("gamma", Some(50.00), None),
        ("delta", None, Some("N/A")),
    ];
    for (idx, (tag, num_opt, txt_opt)) in rows.iter().enumerate() {
        let r = (idx + 1) as u32;
        ws.write_string(r, 0, *tag).unwrap();
        if let Some(n) = num_opt {
            ws.write_number(r, 1, *n).unwrap();
        } else if let Some(t) = txt_opt {
            ws.write_string(r, 1, *t).unwrap();
        }
    }
    wb.save(&xlsx).unwrap();

    // Nonexistent DB path must fail without creating an empty DuckDB file
    let missing_db = tmp.join("does_not_exist.duckdb");
    assert!(open_dataset_connection(&missing_db).is_err());
    assert!(!missing_db.exists());

    let out_db = tmp.join("edge.duckdb");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_lossless_ingest(
        default_test_ingest_config(in_dir, out_db.clone()),
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Pass);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let target = ActiveDatasetTarget::Sheet {
        sheet_id: 1,
        raw_mode: false,
    };

    // Literal wildcard escaping in text_contains, quick_search, distinct values, and Parquet export
    let mut filter = GridFilter::default();
    filter.columns.insert(
        "col_0001".to_string(),
        ColumnFilter {
            text_contains: "100%_a\\b'c".to_string(),
            ..Default::default()
        },
    );
    let unfiltered =
        query_dataset_slice(&conn, &cat, &target, 0, 2, &GridFilter::default(), None, 0, 20)
            .unwrap();
    assert_eq!(unfiltered.rows.len(), 6);
    let slice =
        query_dataset_slice(&conn, &cat, &target, 0, 2, &filter, None, 0, 20).unwrap();
    assert_eq!(slice.rows.len(), 1);
    assert_eq!(slice.rows[0].values[0].as_deref(), Some("100%_a\\b'c"));

    let quick_filter = GridFilter {
        quick_search: "100%_a\\b'c".to_string(),
        search_columns: vec!["col_0001".to_string()],
        columns: Default::default(),
    };
    let quick_slice =
        query_dataset_slice(&conn, &cat, &target, 0, 2, &quick_filter, None, 0, 20).unwrap();
    assert_eq!(quick_slice.rows.len(), 1);
    assert_eq!(quick_slice.rows[0].values[0].as_deref(), Some("100%_a\\b'c"));

    let distinct = query_distinct_values(
        &conn,
        &cat,
        &target,
        "col_0001",
        &GridFilter::default(),
        "100%_a\\b'c",
        20,
    )
    .unwrap();
    assert_eq!(distinct.len(), 1);
    assert_eq!(distinct[0].value.as_deref(), Some("100%_a\\b'c"));

    let pq_out = tmp.join("filtered.parquet");
    let pq_rows = export_dataset_parquet(&conn, &cat, &target, &filter, None, &pq_out).unwrap();
    assert_eq!(pq_rows, 1);
    assert!(pq_out.is_file());

    // Summary & range stats ignore "NaN" / "Infinity" strings and count them as skipped
    let sum = query_dataset_summary(
        &conn,
        &cat,
        &target,
        &GridFilter::default(),
        &ManualTotalsRequest {
            sum_cols: vec!["col_0002".to_string()],
            net_pair: None,
        },
    )
    .unwrap();
    assert_eq!(sum.stats.row_count, 6);
    assert_eq!(sum.stats.column_sums[0].numeric_count, 3);
    assert_eq!(sum.stats.column_sums[0].skipped_non_numeric, 3);
    assert!((sum.stats.column_sums[0].sum - 125.25).abs() < 1e-9);

    let rstats = query_range_stats(
        &conn,
        &cat,
        &target,
        &GridFilter::default(),
        None,
        CellRange {
            r_min: 0,
            r_max: 5,
            c_min: 1,
            c_max: 1,
        },
    )
    .unwrap();
    assert_eq!(rstats.count, 6);
    assert_eq!(rstats.numeric_count, 3);
    assert!((rstats.sum - 125.25).abs() < 1e-9);

    // Read-only SQL allows REPLACE(...) and trailing comments, blocks PRAGMA assignment and multi-statement mutations
    let ok_sql = run_readonly_sql_analysis(
        &conn,
        "SELECT REPLACE(col_0001, '%', '') AS cleaned FROM v_sheet_000001 LIMIT 2; -- trailing comment",
        10,
    )
    .unwrap();
    assert_eq!(ok_sql.rows.len(), 2);
    assert!(run_readonly_sql_analysis(&conn, "PRAGMA memory_limit = '64MB'", 10).is_err());
    assert!(run_readonly_sql_analysis(&conn, "SELECT 1; DELETE FROM _rustd_sheets", 10).is_err());
}

#[test]
fn test_25_vertical_header_merge_cross_sheet_formula_and_sharded_repair_audit() {
    let tmp = TempTestDir::new("t25_vert_merge_formula");
    let in_dir = tmp.join("in");
    std::fs::create_dir_all(&in_dir).unwrap();
    let xlsx = in_dir.join("sub_a").join("report.xlsx");

    let s1_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>Account</t></is></c>
      <c r="B1" t="inlineStr"><is><t>Balances</t></is></c>
    </row>
    <row r="2">
      <c r="B2" t="inlineStr"><is><t>DR</t></is></c>
      <c r="C2" t="inlineStr"><is><t>CR</t></is></c>
    </row>
    <row r="3">
      <c r="A3" t="inlineStr"><is><t>00100</t></is></c>
      <c r="B3" t="n"><v>120.5</v></c>
      <c r="C3" t="n"><f t="shared" ref="C3:C4" si="0">Sheet2!A1+'Sales Q1'!B1</f><v>30</v></c>
    </row>
    <row r="4">
      <c r="A4" t="inlineStr"><is><t>00200</t></is></c>
      <c r="B4" t="n"><v>45.0</v></c>
      <c r="C4" t="n"><f t="shared" si="0"/><v>40</v></c>
    </row>
  </sheetData>
  <mergeCells count="2">
    <mergeCell ref="A1:A2"/>
    <mergeCell ref="B1:C1"/>
  </mergeCells>
</worksheet>"#;
    let s2_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="n"><v>10</v></c></row>
    <row r="2"><c r="A2" t="n"><v>15</v></c></row>
  </sheetData>
</worksheet>"#;
    let s3_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="B1" t="n"><v>20</v></c></row>
    <row r="2"><c r="B2" t="n"><v>25</v></c></row>
  </sheetData>
</worksheet>"#;

    write_ooxml_workbook(
        &xlsx,
        false,
        &[],
        None,
        &[
            OoxmlSheetSpec {
                name: "Summary",
                state: None,
                sheet_xml: s1_xml,
            },
            OoxmlSheetSpec {
                name: "Sheet2",
                state: None,
                sheet_xml: s2_xml,
            },
            OoxmlSheetSpec {
                name: "Sales Q1",
                state: None,
                sheet_xml: s3_xml,
            },
        ],
        &[],
    );

    // Same filename in a second subfolder (corrupted) to verify workbook_path disambiguation
    let broken_xlsx = in_dir.join("sub_b").join("report.xlsx");
    std::fs::create_dir_all(broken_xlsx.parent().unwrap()).unwrap();
    std::fs::write(&broken_xlsx, b"BROKEN_ZIP").unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let mut scan =
        scan_folder_structures(&in_dir, DEFAULT_PREVIEW_ROWS, 1, &cancel, |_, _, _| {}).unwrap();
    let summary_plan = scan
        .sheets
        .iter_mut()
        .find(|s| s.sheet_name == "Summary")
        .unwrap();
    summary_plan.set_header_selection(true, Some(1), Some(2), "2-row vertical+horizontal merge".into());
    assert_eq!(summary_plan.columns.len(), 3);
    // Vertical merge A1:A2 must NOT duplicate as "Account / Account"
    assert_eq!(summary_plan.columns[0].display_header, "Account");
    assert_eq!(summary_plan.columns[1].display_header, "Balances / DR");
    assert_eq!(summary_plan.columns[2].display_header, "Balances / CR");

    let out_db = tmp.join("sharded_edge.duckdb");
    let mut cfg = default_test_ingest_config(in_dir, out_db.clone());
    cfg.output_format = OutputFormat::ShardedParquet;
    cfg.sharded_parquet_dir = Some(tmp.join("shards"));
    cfg.resume_from_checkpoints = true;
    cfg.sheet_plans = Some(scan.sheets);

    let report = run_lossless_ingest(cfg, Arc::clone(&cancel), |_| {}).unwrap();
    assert_eq!(report.overall_status, ValidationStatus::Fail);
    assert_eq!(report.total_workbooks, 2);

    let (conn, cat) = open_dataset_connection(&out_db).unwrap();
    let sum_sheet = cat.sheets.iter().find(|s| s.sheet_name == "Summary").unwrap();
    let target = ActiveDatasetTarget::Sheet {
        sheet_id: sum_sheet.sheet_id,
        raw_mode: false,
    };
    let slice = query_dataset_slice(&conn, &cat, &target, 0, 3, &GridFilter::default(), None, 0, 10)
        .unwrap();
    assert_eq!(slice.rows.len(), 2);

    let slave_insp = query_cell_inspector(
        &conn,
        &cat,
        &target,
        4,
        &sum_sheet.columns[2],
        slice.rows[1].values[2].clone(),
        &slice.rows[1].cell_types,
    )
    .unwrap();
    assert_eq!(
        slave_insp.formula_expr.as_deref(),
        Some("Sheet2!A2+'Sales Q1'!B2")
    );
    assert_eq!(slave_insp.formula_kind.as_deref(), Some("shared_ref"));

    // Assigning and clearing optional GL roles cleanly drops gl_view_name
    update_optional_gl_roles(
        &conn,
        sum_sheet,
        &[("col_0002".to_string(), Some(CanonicalCol::Debit))],
    )
    .unwrap();
    let clear_all: Vec<(String, Option<CanonicalCol>)> = sum_sheet
        .columns
        .iter()
        .map(|c| (c.internal_id.clone(), None))
        .collect();
    update_optional_gl_roles(&conn, sum_sheet, &clear_all).unwrap();
    drop(conn);

    let (conn2, cat2) = open_dataset_connection(&out_db).unwrap();
    let sum_after = cat2
        .sheets
        .iter()
        .find(|s| s.sheet_id == sum_sheet.sheet_id)
        .unwrap();
    assert!(sum_after.gl_view_name.is_none());

    let saved_before = load_saved_audit_report(&conn2, &out_db).unwrap().unwrap();
    assert_eq!(saved_before.overall_status, ValidationStatus::Fail);
    let failed = saved_before
        .sheets
        .iter()
        .find(|s| s.validation_status == ValidationStatus::Fail)
        .unwrap()
        .clone();
    drop(conn2);

    // Repair broken sub_b/report.xlsx in sharded mode and confirm manifest + DB become WARNING/PASS (shared_formula_slave warning)
    let fixed_wb = tmp.join("fixed_sub_b.xlsx");
    {
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        ws.set_name("Fixed").unwrap();
        ws.write_string(0, 0, "CODE").unwrap();
        ws.write_string(1, 0, "OK").unwrap();
        wb.save(&fixed_wb).unwrap();
    }
    let repaired = repair_sheets_in_db(
        RepairConfig {
            db_path: out_db.clone(),
            repairs: vec![SheetRepairSpec {
                sheet_id: failed.sheet_id,
                source_path: fixed_wb,
                source_sheet_name: "Fixed".to_string(),
            }],
            perf: PerformanceConfig::default_for_32gb(),
        },
        cancel,
        |_| {},
    )
    .unwrap();
    assert_eq!(repaired.failed_sheets, 0);
    assert_ne!(repaired.overall_status, ValidationStatus::Fail);
}

#[test]
fn test_26_grid_selection_clamped_cache_and_clean_number_formatting() {
    let cols = vec![
        rustd::schema::DynamicColumn {
            col_pos: 0,
            excel_letter: "A".into(),
            internal_id: "col_0001".into(),
            original_header: Some("ID".into()),
            display_header: "ID".into(),
            multi_header_parts: vec![],
            is_blank_header: false,
            is_duplicate_header: false,
            duplicate_occurrence: 0,
            inferred_kind: ColumnKind::Text,
            dominant_num_fmt: None,
            non_empty_count: 2,
            numeric_count: 0,
            optional_gl_role: None,
        },
        rustd::schema::DynamicColumn {
            col_pos: 1,
            excel_letter: "B".into(),
            internal_id: "col_0002".into(),
            original_header: Some("AMT".into()),
            display_header: "AMT".into(),
            multi_header_parts: vec![],
            is_blank_header: false,
            is_duplicate_header: false,
            duplicate_occurrence: 0,
            inferred_kind: ColumnKind::Number,
            dominant_num_fmt: None,
            non_empty_count: 2,
            numeric_count: 2,
            optional_gl_role: None,
        },
    ];
    let rows = vec![
        GridRow {
            row_id: 6,
            excel_row: 7,
            row_kind: "data".into(),
            is_blank_row: false,
            cell_types: "sn".into(),
            source_workbook: None,
            source_sheet: None,
            values: vec![Some("12.5".into())], // col_slice_start = 1
        },
        GridRow {
            row_id: 7,
            excel_row: 8,
            row_kind: "data".into(),
            is_blank_row: false,
            cell_types: "sn".into(),
            source_workbook: None,
            source_sheet: None,
            values: vec![Some("7.25".into())],
        },
    ];

    let mut sel = GridSelection::default();
    sel.begin_row_selection(5, 2, false);
    sel.extend_row_drag(6, 2);
    sel.end_drag();
    sel.move_to(1_000_000, 1, 1_000_001, 2, true);
    let range = sel.range().unwrap();

    let stats = compute_selection_stats(range, 5, &rows, 1, &cols);
    assert!(stats.has_uncached);
    assert_eq!(stats.count, 2);
    assert_eq!(stats.numeric_count, 2);
    assert!((stats.sum - 19.75).abs() < 1e-9);

    let tsv = build_selection_tsv(range, 5, &rows, 1);
    assert_eq!(tsv, "\t12.5\n\t7.25");

    assert_eq!(format_raw_f64(4e-11), "0.00000000004");
    assert_eq!(format_clean_excel_number("1E-12"), "1E-12");
    assert_eq!(format_clean_excel_number("+00102030"), "+00102030");
    assert_eq!(format_clean_excel_number("34.98999999999999"), "34.99");
    assert_eq!(format_money(-0.001), "0.00");
}
