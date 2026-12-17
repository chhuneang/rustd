use anyhow::{anyhow, bail, Context, Result};
use calamine::{open_workbook_auto, Data, Reader};
use chrono::{Duration, NaiveDate, NaiveTime};
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesRef, Event};
use quick_xml::{Reader as XmlReader, XmlVersion};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use zip::ZipArchive;

/// Workbook epoch system (`1900` default on Windows Excel, `1904` legacy Mac Excel).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DateSystem {
    #[default]
    Date1900,
    Date1904,
}

impl DateSystem {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Date1900 => "1900",
            Self::Date1904 => "1904",
        }
    }
}

/// Lossless cell data type classification recorded per cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CellType {
    Empty,
    String,
    Number,
    Date,
    Bool,
    Error,
}

impl CellType {
    /// Compact 1-byte ASCII encoding stored in `_cell_types` column (lowercase = value, uppercase = formula cached).
    pub fn to_code(self, has_formula: bool) -> char {
        match (self, has_formula) {
            (Self::Empty, false) => '.',
            (Self::Empty, true) => 'F',
            (Self::String, false) => 's',
            (Self::String, true) => 'S',
            (Self::Number, false) => 'n',
            (Self::Number, true) => 'N',
            (Self::Date, false) => 'd',
            (Self::Date, true) => 'D',
            (Self::Bool, false) => 'b',
            (Self::Bool, true) => 'B',
            (Self::Error, false) => 'e',
            (Self::Error, true) => 'E',
        }
    }

    pub fn from_code(code: char) -> (Self, bool) {
        match code {
            '.' => (Self::Empty, false),
            'F' => (Self::Empty, true),
            's' => (Self::String, false),
            'S' => (Self::String, true),
            'n' => (Self::Number, false),
            'N' => (Self::Number, true),
            'd' => (Self::Date, false),
            'D' => (Self::Date, true),
            'b' => (Self::Bool, false),
            'B' => (Self::Bool, true),
            'e' => (Self::Error, false),
            'E' => (Self::Error, true),
            _ => (Self::Empty, false),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Empty => "Empty",
            Self::String => "Text",
            Self::Number => "Number",
            Self::Date => "Date/Time",
            Self::Bool => "Boolean",
            Self::Error => "Excel Error",
        }
    }
}

/// Formula expression and OOXML formula kind (`normal`, `shared_master`, `shared_ref`, `array`, `data_table`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormulaInfo {
    pub expr: String,
    pub kind: String,
}

/// Single parsed worksheet cell with raw string representation and metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCell {
    pub col_pos: usize,
    pub value: Option<String>,
    pub cell_type: CellType,
    pub formula: Option<FormulaInfo>,
    pub style_idx: Option<u32>,
}

/// Single streamed worksheet row preserving 1-based Excel row coordinate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRow {
    pub excel_row: u64,
    pub cells: Vec<ParsedCell>,
    pub is_blank: bool,
}

/// Merged cell range in 1-based Excel rows and 0-based column positions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedRegion {
    pub start_row: u64,
    pub start_col: usize,
    pub end_row: u64,
    pub end_col: usize,
    pub ref_str: String,
}

/// Resolved cell style / number format entry from `xl/styles.xml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StyleInfo {
    pub style_idx: u32,
    pub num_fmt_id: u32,
    pub format_code: String,
    pub is_date: bool,
    pub is_time_only: bool,
}

/// Worksheet entry from `xl/workbook.xml`.
#[derive(Debug, Clone)]
pub struct SheetDescriptor {
    pub sheet_index: usize,
    pub name: String,
    pub state: String,
    pub target_path: Option<String>,
}

/// Preview metadata & top rows collected during fast folder structure scan.
#[derive(Debug, Clone)]
pub struct SheetPreviewData {
    pub sheet_index: usize,
    pub sheet_name: String,
    pub sheet_state: String,
    pub declared_dimension: Option<String>,
    pub declared_rows: Option<u64>,
    pub declared_cols: Option<usize>,
    pub top_rows: Vec<ParsedRow>,
    pub max_col_seen_in_preview: usize,
    pub merged_cells: Vec<MergedRegion>,
    pub unsupported_features: Vec<String>,
    pub error: Option<String>,
}

/// Workbook-level preview result.
#[derive(Debug, Clone)]
pub struct WorkbookPreviewData {
    pub workbook_path: PathBuf,
    pub workbook_name: String,
    pub date_system: DateSystem,
    pub sheets: Vec<SheetPreviewData>,
    pub unsupported_features: Vec<String>,
    pub error: Option<String>,
}

/// Exact counters gathered while streaming an entire worksheet.
#[derive(Debug, Clone, Default)]
pub struct SheetStreamStats {
    pub declared_dimension: Option<String>,
    pub observed_min_row: Option<u64>,
    pub observed_max_row: Option<u64>,
    pub observed_max_col_1based: usize,
    pub total_rows_emitted: u64,
    pub blank_rows_emitted: u64,
    pub non_empty_cell_count: u64,
    pub string_cells: u64,
    pub number_cells: u64,
    pub date_cells: u64,
    pub bool_cells: u64,
    pub error_cells: u64,
    pub formula_cells: u64,
    pub merged_cells: Vec<MergedRegion>,
    pub unsupported_features: Vec<String>,
    pub conversion_warnings: Vec<String>,
}

/// Contiguous memory-efficient Shared String Table (`xl/sharedStrings.xml`).
#[derive(Debug, Clone, Default)]
pub struct SharedStringTable {
    arena: String,
    offsets: Vec<usize>,
    pub has_rich_text: bool,
}

impl SharedStringTable {
    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, idx: usize) -> Option<&str> {
        let start = *self.offsets.get(idx)?;
        let end = *self.offsets.get(idx + 1)?;
        self.arena.get(start..end)
    }

    fn push(&mut self, s: &str) {
        if self.offsets.is_empty() {
            self.offsets.push(0);
        }
        self.arena.push_str(s);
        self.offsets.push(self.arena.len());
    }
}

/// Parsed workbook context reused across all worksheets in a single workbook.
pub struct XlsxWorkbookContext {
    pub date_system: DateSystem,
    pub sheets: Vec<SheetDescriptor>,
    pub styles: Vec<StyleInfo>,
    pub shared_strings: SharedStringTable,
    pub workbook_unsupported: Vec<String>,
    zip_paths: HashMap<String, String>,
}

/// Converts a 1-based Excel column letter sequence (`"A"`, `"Z"`, `"AA"`, `"XFD"`) to 0-based index.
pub fn excel_col_to_index(col: &str) -> Option<usize> {
    if col.is_empty() || col.len() > 4 {
        return None;
    }
    let mut acc: usize = 0;
    for b in col.bytes() {
        let upper = b.to_ascii_uppercase();
        if !upper.is_ascii_uppercase() {
            return None;
        }
        acc = acc
            .checked_mul(26)?
            .checked_add((upper - b'A') as usize + 1)?;
    }
    acc.checked_sub(1)
}

/// Converts a 0-based column index (`0`, `26`, `16383`) into an Excel column letter (`"A"`, `"AA"`, `"XFD"`).
pub fn index_to_excel_col(idx: usize) -> String {
    let mut num = idx + 1;
    let mut buf = [0u8; 8];
    let mut n = 0;
    while num > 0 {
        buf[n] = b'A' + ((num - 1) % 26) as u8;
        n += 1;
        num = (num - 1) / 26;
    }
    buf[..n].reverse();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Parses an Excel cell reference like `"AB123"` or `"$AB$123"` into `(excel_row_1based, col_pos_0based)`.
pub fn parse_cell_ref(r: &str) -> Option<(u64, usize)> {
    let mut col_buf = [0u8; 8];
    let mut col_len = 0usize;
    let mut row_val: u64 = 0;
    let mut in_digits = false;

    for b in r.bytes() {
        if b == b'$' {
            continue;
        }
        if !in_digits && b.is_ascii_alphabetic() {
            if col_len >= col_buf.len() {
                return None;
            }
            col_buf[col_len] = b;
            col_len += 1;
        } else if b.is_ascii_digit() {
            in_digits = true;
            row_val = row_val.checked_mul(10)?.checked_add((b - b'0') as u64)?;
        } else {
            return None;
        }
    }

    if col_len == 0 || row_val == 0 {
        return None;
    }
    let col_str = std::str::from_utf8(&col_buf[..col_len]).ok()?;
    let col_idx = excel_col_to_index(col_str)?;
    Some((row_val, col_idx))
}

/// Parses `"A1:Z100"` or `"A1"` into `(start_row_1based, start_col_0based, end_row_1based, end_col_0based)`.
pub fn parse_range_ref(r: &str) -> Option<(u64, usize, u64, usize)> {
    let trimmed = r.trim();
    if let Some((a, b)) = trimmed.split_once(':') {
        let (r1, c1) = parse_cell_ref(a.trim())?;
        let (r2, c2) = parse_cell_ref(b.trim())?;
        Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
    } else {
        let (r1, c1) = parse_cell_ref(trimmed)?;
        Some((r1, c1, r1, c1))
    }
}

/// Checks if a file is an `.xlsx` / `.xlsm` OOXML ZIP container vs legacy `.xls` / `.xlsb` / `.ods` or encrypted CFB.
fn sniff_file_format(path: &Path) -> Result<SniffedFormat> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut magic = [0u8; 8];
    let n = f.read(&mut magic)?;
    if n < 4 {
        bail!("File is empty or truncated (< 4 bytes): {}", path.display());
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    // PK\x03\x04 or empty zip PK\x05\x06
    if &magic[0..2] == b"PK" {
        if ext == "ods" {
            return Ok(SniffedFormat::LegacyCalamine);
        }
        return Ok(SniffedFormat::OoxmlZip);
    }

    // Compound File Binary (OLE2): could be legacy .xls or encrypted .xlsx
    if n >= 8 && magic == [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1] {
        if ext == "xlsx" || ext == "xlsm" {
            bail!(
                "Workbook '{}' appears to be password-protected/encrypted (OLE2 container with .{} extension)",
                path.display(),
                ext
            );
        }
        return Ok(SniffedFormat::LegacyCalamine);
    }

    if ext == "xlsb" || ext == "xls" || ext == "ods" {
        return Ok(SniffedFormat::LegacyCalamine);
    }

    bail!(
        "Corrupted or unsupported Excel file '{}': invalid container signature",
        path.display()
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SniffedFormat {
    OoxmlZip,
    LegacyCalamine,
}

/// Opens an `.xlsx` / `.xlsm` zip archive and reads workbook metadata, styles, and shared strings once.
pub fn open_xlsx_context(
    path: &Path,
) -> Result<(ZipArchive<BufReader<File>>, XlsxWorkbookContext)> {
    let file = File::open(path).with_context(|| format!("opening workbook {}", path.display()))?;
    let reader = BufReader::with_capacity(64 * 1024, file);
    let mut zip = ZipArchive::new(reader)
        .with_context(|| format!("corrupted ZIP archive in {}", path.display()))?;

    let mut zip_paths = HashMap::with_capacity(zip.len());
    let mut unsupported_set = BTreeSet::new();
    for i in 0..zip.len() {
        let entry = zip.by_index(i).context("reading ZIP entry header")?;
        let raw_name = entry.name().context("reading ZIP entry name")?.into_owned();
        let norm = normalize_zip_path(&raw_name);
        if norm == "xl/vbaproject.bin" {
            unsupported_set.insert("vba_macros".to_string());
        } else if norm.starts_with("xl/externallinks/") {
            unsupported_set.insert("external_workbook_links".to_string());
        } else if norm.starts_with("xl/pivottables/") || norm.starts_with("xl/pivotcache/") {
            unsupported_set.insert("pivot_tables".to_string());
        } else if norm.starts_with("xl/charts/") {
            unsupported_set.insert("charts".to_string());
        } else if norm.starts_with("xl/drawings/") {
            unsupported_set.insert("drawings_or_images".to_string());
        } else if norm.starts_with("xl/comments") || norm.starts_with("xl/threadedcomments/") {
            unsupported_set.insert("comments".to_string());
        } else if norm.starts_with("xl/customxml/") {
            unsupported_set.insert("custom_xml".to_string());
        }
        zip_paths.insert(norm, raw_name);
    }

    // 1. Locate main workbook path from `_rels/.rels` (fallback `xl/workbook.xml`)
    let workbook_path = resolve_workbook_path(&mut zip, &zip_paths)?;
    let workbook_rels_path = rels_path_for(&workbook_path);
    let workbook_rels = read_relationships(&mut zip, &zip_paths, &workbook_rels_path)?;

    // 2. Parse `xl/workbook.xml` (date1904 + worksheet descriptors)
    let (date_system, mut sheets) = parse_workbook_xml(&mut zip, &zip_paths, &workbook_path)?;
    let wb_dir = zip_parent_dir(&workbook_path);
    for (sheet_idx, s) in sheets.iter_mut().enumerate() {
        let _ = sheet_idx;
        if let Some(rel_id) = s.target_path.take() {
            if let Some(target) = workbook_rels.get(&rel_id) {
                s.target_path = Some(resolve_relative_zip_path(&wb_dir, target));
            }
        }
    }

    // 3. Parse `xl/styles.xml` (if present)
    let styles = if let Some(styles_rel) = workbook_rels
        .values()
        .find(|t| t.to_ascii_lowercase().ends_with("styles.xml"))
    {
        let p = resolve_relative_zip_path(&wb_dir, styles_rel);
        parse_styles_xml(&mut zip, &zip_paths, &p)?
    } else if zip_paths.contains_key("xl/styles.xml") {
        parse_styles_xml(&mut zip, &zip_paths, "xl/styles.xml")?
    } else {
        Vec::new()
    };

    // 4. Parse `xl/sharedStrings.xml` (if present)
    let shared_strings = if let Some(sst_rel) = workbook_rels
        .values()
        .find(|t| t.to_ascii_lowercase().ends_with("sharedstrings.xml"))
    {
        let p = resolve_relative_zip_path(&wb_dir, sst_rel);
        parse_shared_strings_xml(&mut zip, &zip_paths, &p)?
    } else if zip_paths.contains_key("xl/sharedstrings.xml") {
        parse_shared_strings_xml(&mut zip, &zip_paths, "xl/sharedStrings.xml")?
    } else {
        SharedStringTable::default()
    };

    if shared_strings.has_rich_text {
        unsupported_set.insert("rich_text_formatting".to_string());
    }

    let ctx = XlsxWorkbookContext {
        date_system,
        sheets,
        styles,
        shared_strings,
        workbook_unsupported: unsupported_set.into_iter().collect(),
        zip_paths,
    };
    Ok((zip, ctx))
}

/// Scans a workbook quickly for preview UI (top `max_preview_rows` rows per sheet + dimensions + merged headers).
pub fn scan_workbook_preview(path: &Path, max_preview_rows: usize) -> WorkbookPreviewData {
    let wb_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown.xlsx")
        .to_string();

    match sniff_file_format(path) {
        Ok(SniffedFormat::OoxmlZip) => scan_ooxml_preview(path, &wb_name, max_preview_rows),
        Ok(SniffedFormat::LegacyCalamine) => {
            scan_calamine_preview(path, &wb_name, max_preview_rows)
        }
        Err(e) => WorkbookPreviewData {
            workbook_path: path.to_path_buf(),
            workbook_name: wb_name,
            date_system: DateSystem::Date1900,
            sheets: Vec::new(),
            unsupported_features: Vec::new(),
            error: Some(format!("{e:#}")),
        },
    }
}

fn scan_ooxml_preview(path: &Path, wb_name: &str, max_preview_rows: usize) -> WorkbookPreviewData {
    let (mut zip, ctx) = match open_xlsx_context(path) {
        Ok(ok) => ok,
        Err(e) => {
            return WorkbookPreviewData {
                workbook_path: path.to_path_buf(),
                workbook_name: wb_name.to_string(),
                date_system: DateSystem::Date1900,
                sheets: Vec::new(),
                unsupported_features: Vec::new(),
                error: Some(format!("{e:#}")),
            };
        }
    };

    let mut sheets_out = Vec::with_capacity(ctx.sheets.len());
    for desc in &ctx.sheets {
        let mut sheet_unsupported: BTreeSet<String> =
            ctx.workbook_unsupported.iter().cloned().collect();
        if desc.state != "visible" {
            sheet_unsupported.insert(format!("hidden_sheet ({})", desc.state));
        }

        let Some(target) = desc.target_path.as_deref() else {
            sheets_out.push(SheetPreviewData {
                sheet_index: desc.sheet_index,
                sheet_name: desc.name.clone(),
                sheet_state: desc.state.clone(),
                declared_dimension: None,
                declared_rows: None,
                declared_cols: None,
                top_rows: Vec::new(),
                max_col_seen_in_preview: 0,
                merged_cells: Vec::new(),
                unsupported_features: sheet_unsupported.into_iter().collect(),
                error: Some(format!(
                    "Worksheet '{}' has missing relationship target",
                    desc.name
                )),
            });
            continue;
        };

        let mut top_rows = Vec::new();
        let mut max_col_seen = 0usize;
        let scan_limit = max_preview_rows.max(1) as u64;
        let cancel = AtomicBool::new(false);

        let entry_size = ctx
            .zip_paths
            .get(&normalize_zip_path(target))
            .and_then(|exact| zip.by_name(exact).ok().map(|f| f.size()))
            .unwrap_or(0);
        // For moderate sheets (< 4 MB uncompressed XML), read past preview rows to capture `<mergeCells>`
        // (which sits after `<sheetData>` in ECMA-376). For huge sheets, stop immediately after `scan_limit`.
        let capture_trailing_merges = entry_size <= 4 * 1024 * 1024;

        let stream_res = stream_xlsx_worksheet_inner(
            &mut zip,
            &ctx,
            target,
            Some(scan_limit),
            capture_trailing_merges,
            &cancel,
            |row| {
                for c in &row.cells {
                    max_col_seen = max_col_seen.max(c.col_pos + 1);
                }
                if row.excel_row <= scan_limit {
                    top_rows.push(row);
                }
                Ok(true)
            },
        );

        let stats_res = match stream_res {
            Ok(st) => {
                for u in &st.unsupported_features {
                    sheet_unsupported.insert(u.clone());
                }
                Ok(st)
            }
            Err(e) => Err(e),
        };

        match stats_res {
            Ok(st) => {
                let (declared_rows, declared_cols) = st
                    .declared_dimension
                    .as_deref()
                    .and_then(parse_range_ref)
                    .map(|(_, _, r2, c2)| (Some(r2), Some(c2 + 1)))
                    .unwrap_or((None, None));
                sheets_out.push(SheetPreviewData {
                    sheet_index: desc.sheet_index,
                    sheet_name: desc.name.clone(),
                    sheet_state: desc.state.clone(),
                    declared_dimension: st.declared_dimension,
                    declared_rows,
                    declared_cols,
                    top_rows,
                    max_col_seen_in_preview: max_col_seen,
                    merged_cells: st.merged_cells,
                    unsupported_features: sheet_unsupported.into_iter().collect(),
                    error: None,
                });
            }
            Err(e) => {
                sheets_out.push(SheetPreviewData {
                    sheet_index: desc.sheet_index,
                    sheet_name: desc.name.clone(),
                    sheet_state: desc.state.clone(),
                    declared_dimension: None,
                    declared_rows: None,
                    declared_cols: None,
                    top_rows,
                    max_col_seen_in_preview: max_col_seen,
                    merged_cells: Vec::new(),
                    unsupported_features: sheet_unsupported.into_iter().collect(),
                    error: Some(format!("{e:#}")),
                });
            }
        }
    }

    WorkbookPreviewData {
        workbook_path: path.to_path_buf(),
        workbook_name: wb_name.to_string(),
        date_system: ctx.date_system,
        sheets: sheets_out,
        unsupported_features: ctx.workbook_unsupported,
        error: None,
    }
}

fn scan_calamine_preview(
    path: &Path,
    wb_name: &str,
    max_preview_rows: usize,
) -> WorkbookPreviewData {
    let legacy_note =
        "Legacy Excel format read via calamine (formulas, styles, and streaming limited)"
            .to_string();
    let mut wb = match open_workbook_auto(path) {
        Ok(w) => w,
        Err(e) => {
            return WorkbookPreviewData {
                workbook_path: path.to_path_buf(),
                workbook_name: wb_name.to_string(),
                date_system: DateSystem::Date1900,
                sheets: Vec::new(),
                unsupported_features: vec![legacy_note],
                error: Some(format!("Failed to open workbook: {e}")),
            };
        }
    };

    let sheet_names = wb.sheet_names().to_vec();
    let mut sheets_out = Vec::with_capacity(sheet_names.len());
    for (sheet_index, sheet_name) in sheet_names.into_iter().enumerate() {
        match wb.worksheet_range(&sheet_name) {
            Ok(range) => {
                let (start_r, start_c) = range.start().unwrap_or((0, 0));
                let (end_r, end_c) = range.end().unwrap_or((0, 0));
                let total_rows = if range.is_empty() {
                    0
                } else {
                    (end_r as u64) + 1
                };
                let total_cols = if range.is_empty() {
                    0
                } else {
                    (end_c as usize) + 1
                };
                let mut top_rows = Vec::new();
                // Emit leading blank rows if `start_r > 0`
                for r1 in 1..=(start_r as u64).min(max_preview_rows as u64) {
                    top_rows.push(ParsedRow {
                        excel_row: r1,
                        cells: Vec::new(),
                        is_blank: true,
                    });
                }
                let mut max_col = 0usize;
                for (offset, row_data) in range.rows().enumerate() {
                    let excel_row = (start_r as u64) + (offset as u64) + 1;
                    if top_rows.len() >= max_preview_rows || excel_row > max_preview_rows as u64 {
                        break;
                    }
                    let parsed = calamine_row_to_parsed(excel_row, start_c as usize, row_data);
                    for c in &parsed.cells {
                        max_col = max_col.max(c.col_pos + 1);
                    }
                    top_rows.push(parsed);
                }
                sheets_out.push(SheetPreviewData {
                    sheet_index,
                    sheet_name,
                    sheet_state: "visible".to_string(),
                    declared_dimension: if range.is_empty() {
                        None
                    } else {
                        Some(format!(
                            "A1:{}{}",
                            index_to_excel_col(end_c as usize),
                            end_r + 1
                        ))
                    },
                    declared_rows: Some(total_rows),
                    declared_cols: Some(total_cols),
                    top_rows,
                    max_col_seen_in_preview: max_col,
                    merged_cells: Vec::new(),
                    unsupported_features: vec![legacy_note.clone()],
                    error: None,
                });
            }
            Err(e) => {
                sheets_out.push(SheetPreviewData {
                    sheet_index,
                    sheet_name,
                    sheet_state: "visible".to_string(),
                    declared_dimension: None,
                    declared_rows: None,
                    declared_cols: None,
                    top_rows: Vec::new(),
                    max_col_seen_in_preview: 0,
                    merged_cells: Vec::new(),
                    unsupported_features: vec![legacy_note.clone()],
                    error: Some(format!("Failed to read sheet: {e}")),
                });
            }
        }
    }

    WorkbookPreviewData {
        workbook_path: path.to_path_buf(),
        workbook_name: wb_name.to_string(),
        date_system: DateSystem::Date1900,
        sheets: sheets_out,
        unsupported_features: vec![legacy_note],
        error: None,
    }
}

/// Streams a worksheet row-by-row for full lossless ingestion (supports `.xlsx`/`.xlsm` streaming and legacy fallback).
pub fn stream_workbook_worksheet<F>(
    path: &Path,
    ooxml_zip: Option<&mut ZipArchive<BufReader<File>>>,
    ooxml_ctx: Option<&XlsxWorkbookContext>,
    sheet_name: &str,
    cancel: &AtomicBool,
    on_row: F,
) -> Result<SheetStreamStats>
where
    F: FnMut(ParsedRow) -> Result<bool>,
{
    match (ooxml_zip, ooxml_ctx) {
        (Some(zip), Some(ctx)) => {
            let desc = ctx
                .sheets
                .iter()
                .find(|s| s.name == sheet_name)
                .ok_or_else(|| anyhow!("Worksheet '{}' not found in workbook", sheet_name))?;
            let target = desc.target_path.as_deref().ok_or_else(|| {
                anyhow!("Worksheet '{}' has missing relationship target", sheet_name)
            })?;
            let mut stats =
                stream_xlsx_worksheet_inner(zip, ctx, target, None, true, cancel, on_row)?;
            for u in &ctx.workbook_unsupported {
                if !stats.unsupported_features.contains(u) {
                    stats.unsupported_features.push(u.clone());
                }
            }
            if desc.state != "visible" {
                let tag = format!("hidden_sheet ({})", desc.state);
                if !stats.unsupported_features.contains(&tag) {
                    stats.unsupported_features.push(tag);
                }
            }
            Ok(stats)
        }
        _ => stream_calamine_worksheet(path, sheet_name, cancel, on_row),
    }
}

fn stream_calamine_worksheet<F>(
    path: &Path,
    sheet_name: &str,
    cancel: &AtomicBool,
    mut on_row: F,
) -> Result<SheetStreamStats>
where
    F: FnMut(ParsedRow) -> Result<bool>,
{
    let mut wb = open_workbook_auto(path)
        .with_context(|| format!("opening legacy workbook {}", path.display()))?;
    let range = wb
        .worksheet_range(sheet_name)
        .with_context(|| format!("reading sheet '{sheet_name}' from {}", path.display()))?;

    let mut stats = SheetStreamStats::default();
    stats.unsupported_features.push(
        "Legacy Excel format read via calamine (formulas, styles, and streaming limited)"
            .to_string(),
    );
    if range.is_empty() {
        return Ok(stats);
    }

    let (start_r, start_c) = range.start().unwrap_or((0, 0));
    let (end_r, end_c) = range.end().unwrap_or((0, 0));
    stats.declared_dimension = Some(format!(
        "A1:{}{}",
        index_to_excel_col(end_c as usize),
        end_r + 1
    ));

    let mut pending_blanks: Vec<u64> = Vec::new();
    let mut has_seen_populated = false;

    // Leading blank rows before `start_r + 1`
    for r1 in 1..=(start_r as u64) {
        pending_blanks.push(r1);
    }

    for (idx, row_data) in range.rows().enumerate() {
        if idx % 4096 == 0 && cancel.load(Ordering::Relaxed) {
            bail!("Import cancelled by user");
        }
        let excel_row = (start_r as u64) + (idx as u64) + 1;
        let parsed = calamine_row_to_parsed(excel_row, start_c as usize, row_data);
        if parsed.is_blank {
            pending_blanks.push(excel_row);
            continue;
        }
        has_seen_populated = true;
        for blank_r in pending_blanks.drain(..) {
            record_row_stats(&mut stats, blank_r, &[], true);
            if !on_row(ParsedRow {
                excel_row: blank_r,
                cells: Vec::new(),
                is_blank: true,
            })? {
                return Ok(stats);
            }
        }
        record_row_stats(&mut stats, parsed.excel_row, &parsed.cells, false);
        if !on_row(parsed)? {
            return Ok(stats);
        }
    }

    if !has_seen_populated {
        pending_blanks.clear();
    }

    Ok(stats)
}

fn calamine_row_to_parsed(excel_row: u64, start_col: usize, row_data: &[Data]) -> ParsedRow {
    let mut cells = Vec::new();
    for (offset, cell) in row_data.iter().enumerate() {
        let col_pos = start_col + offset;
        let (value, cell_type) = match cell {
            Data::Empty => continue,
            Data::String(s) => (Some(s.clone()), CellType::String),
            Data::Int(i) => (Some(i.to_string()), CellType::Number),
            Data::Float(f) => (Some(f.to_string()), CellType::Number),
            Data::Bool(b) => (
                Some(if *b { "TRUE" } else { "FALSE" }.to_string()),
                CellType::Bool,
            ),
            Data::DateTime(dt) => {
                let s = excel_serial_to_iso(dt.as_f64(), DateSystem::Date1900, false)
                    .unwrap_or_else(|_| dt.as_f64().to_string());
                (Some(s), CellType::Date)
            }
            Data::DateTimeIso(s) | Data::DurationIso(s) => (Some(s.clone()), CellType::Date),
            Data::Error(e) => (Some(format!("{e}")), CellType::Error),
        };
        cells.push(ParsedCell {
            col_pos,
            value,
            cell_type,
            formula: None,
            style_idx: None,
        });
    }
    let is_blank = cells.is_empty();
    ParsedRow {
        excel_row,
        cells,
        is_blank,
    }
}

fn stream_xlsx_worksheet_inner<F>(
    zip: &mut ZipArchive<BufReader<File>>,
    ctx: &XlsxWorkbookContext,
    target_path: &str,
    preview_row_cap: Option<u64>,
    read_past_preview_for_metadata: bool,
    cancel: &AtomicBool,
    mut on_row: F,
) -> Result<SheetStreamStats>
where
    F: FnMut(ParsedRow) -> Result<bool>,
{
    let entry_name = resolve_zip_entry(ctx, target_path)
        .ok_or_else(|| anyhow!("Missing worksheet XML entry '{target_path}' in ZIP"))?;
    let zf = zip
        .by_name(&entry_name)
        .with_context(|| format!("opening ZIP entry '{entry_name}'"))?;

    let mut xml = XmlReader::from_reader(BufReader::with_capacity(64 * 1024, zf));
    xml.config_mut().trim_text(false);

    let mut stats = SheetStreamStats::default();
    let mut unsupported_set = BTreeSet::<String>::new();
    let mut warning_set = BTreeSet::<String>::new();

    let mut buf = Vec::with_capacity(4096);
    let mut inner_buf = Vec::with_capacity(1024);

    // Track row & column sequencing when `r` attribute is omitted
    let mut last_excel_row: u64 = 0;
    let mut current_row_num: u64 = 0;
    let mut in_row = false;
    let mut current_cells: Vec<ParsedCell> = Vec::with_capacity(32);
    let mut next_col_pos: usize = 0;

    // Leading/interior blank rows buffered until next populated row is seen
    let mut pending_blank_start: Option<u64> = None;
    let mut pending_blank_end: u64 = 0;
    let mut emitted_any_populated = false;
    let mut stop_streaming_rows = false;

    // Shared formula templates: `si` -> (master_row, master_col, template_expr)
    let mut shared_formulas: HashMap<u32, (u64, usize, String)> = HashMap::new();
    let mut rows_visited: u64 = 0;

    loop {
        buf.clear();
        let ev = xml
            .read_event_into(&mut buf)
            .with_context(|| format!("parsing XML in '{entry_name}'"))?;
        match ev {
            Event::Eof => break,
            Event::Empty(e) => {
                let local = e.local_name();
                match local.as_ref() {
                    "dimension" => {
                        for attr in e.attributes() {
                            let attr = attr?;
                            if attr.key.local_name().as_ref() == "ref" {
                                stats.declared_dimension = Some(
                                    attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned(),
                                );
                            }
                        }
                    }
                    "mergeCell" => {
                        for attr in e.attributes() {
                            let attr = attr?;
                            if attr.key.local_name().as_ref() == "ref" {
                                let ref_str =
                                    attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned();
                                if let Some((r1, c1, r2, c2)) = parse_range_ref(&ref_str) {
                                    stats.merged_cells.push(MergedRegion {
                                        start_row: r1,
                                        start_col: c1,
                                        end_row: r2,
                                        end_col: c2,
                                        ref_str,
                                    });
                                }
                            }
                        }
                    }
                    "row" if !stop_streaming_rows => {
                        let r_num = parse_row_num_attr(&e, last_excel_row)?;
                        last_excel_row = r_num;
                        rows_visited += 1;
                        if rows_visited.is_multiple_of(4096) && cancel.load(Ordering::Relaxed) {
                            bail!("Import cancelled by user");
                        }
                        if preview_row_cap.is_some_and(|cap| r_num > cap) {
                            if !read_past_preview_for_metadata {
                                break;
                            }
                            stop_streaming_rows = true;
                        }
                    }
                    "c" if in_row && !stop_streaming_rows => {
                        // Self-closing `<c r="B2" s="1"/>` -> empty cell, advance next_col_pos
                        let mut cell_col: Option<usize> = None;
                        for attr in e.attributes() {
                            let attr = attr?;
                            if attr.key.local_name().as_ref() == "r" {
                                if let Some((_, c)) =
                                    parse_cell_ref(&attr.normalized_value(XmlVersion::Implicit1_0)?)
                                {
                                    cell_col = Some(c);
                                }
                            }
                        }
                        let col_pos = cell_col.unwrap_or(next_col_pos);
                        next_col_pos = col_pos + 1;
                    }
                    "conditionalFormatting" => {
                        unsupported_set.insert("conditional_formatting".to_string());
                    }
                    "dataValidation" | "dataValidations" => {
                        unsupported_set.insert("data_validations".to_string());
                    }
                    "hyperlink" | "hyperlinks" => {
                        unsupported_set.insert("hyperlinks".to_string());
                    }
                    "drawing" => {
                        unsupported_set.insert("drawings".to_string());
                    }
                    "legacyDrawing" => {
                        unsupported_set.insert("legacy_comments_or_controls".to_string());
                    }
                    "tablePart" | "tableParts" => {
                        unsupported_set.insert("excel_tables_metadata".to_string());
                    }
                    _ => {}
                }
            }
            Event::Start(e) => {
                let local = e.local_name();
                match local.as_ref() {
                    "row" => {
                        let r_num = parse_row_num_attr(&e, last_excel_row)?;
                        last_excel_row = r_num;
                        rows_visited += 1;
                        if rows_visited.is_multiple_of(4096) && cancel.load(Ordering::Relaxed) {
                            bail!("Import cancelled by user");
                        }
                        if preview_row_cap.is_some_and(|cap| r_num > cap) {
                            stop_streaming_rows = true;
                            if !read_past_preview_for_metadata {
                                break;
                            }
                            skip_element(&mut xml, "row", &mut inner_buf)?;
                            continue;
                        }
                        in_row = true;
                        current_row_num = r_num;
                        next_col_pos = 0;
                        current_cells.clear();
                    }
                    "c" if in_row && !stop_streaming_rows => {
                        let parsed_cell = parse_cell_element(
                            &mut xml,
                            &e,
                            current_row_num,
                            &mut next_col_pos,
                            ctx,
                            &mut shared_formulas,
                            &mut unsupported_set,
                            &mut warning_set,
                            &mut inner_buf,
                        )?;
                        if let Some(cell) = parsed_cell {
                            current_cells.push(cell);
                        }
                    }
                    "sheetData" if stop_streaming_rows && !read_past_preview_for_metadata => {
                        break;
                    }
                    "conditionalFormatting" => {
                        unsupported_set.insert("conditional_formatting".to_string());
                    }
                    "dataValidations" => {
                        unsupported_set.insert("data_validations".to_string());
                    }
                    "hyperlinks" => {
                        unsupported_set.insert("hyperlinks".to_string());
                    }
                    "drawing" => {
                        unsupported_set.insert("drawings".to_string());
                    }
                    "legacyDrawing" => {
                        unsupported_set.insert("legacy_comments_or_controls".to_string());
                    }
                    "tableParts" => {
                        unsupported_set.insert("excel_tables_metadata".to_string());
                    }
                    _ => {}
                }
            }
            Event::End(e) => {
                let local = e.local_name();
                if local.as_ref() == "row" && in_row {
                    in_row = false;
                    // Check if any cell in this row has actual content or a formula.
                    let row_has_content = current_cells
                        .iter()
                        .any(|c| c.value.is_some() || c.formula.is_some());

                    if !row_has_content {
                        // Queue blank gap (from previous emitted/queued row up to `current_row_num`).
                        extend_blank_span(
                            &mut pending_blank_start,
                            &mut pending_blank_end,
                            stats.observed_max_row.unwrap_or(0) + 1,
                            current_row_num,
                        );
                    } else {
                        // First, fill any gap rows between `last_emitted_row` and `current_row_num - 1`.
                        let gap_start = stats.observed_max_row.unwrap_or(0) + 1;
                        if current_row_num > gap_start {
                            extend_blank_span(
                                &mut pending_blank_start,
                                &mut pending_blank_end,
                                gap_start,
                                current_row_num - 1,
                            );
                        }
                        if let Some(bs) = pending_blank_start.take() {
                            for blank_r in bs..=pending_blank_end {
                                record_row_stats(&mut stats, blank_r, &[], true);
                                if !on_row(ParsedRow {
                                    excel_row: blank_r,
                                    cells: Vec::new(),
                                    is_blank: true,
                                })? {
                                    stop_streaming_rows = true;
                                    break;
                                }
                            }
                            if stop_streaming_rows && !read_past_preview_for_metadata {
                                break;
                            }
                        }

                        emitted_any_populated = true;
                        let cells = std::mem::take(&mut current_cells);
                        record_row_stats(&mut stats, current_row_num, &cells, false);
                        if !on_row(ParsedRow {
                            excel_row: current_row_num,
                            cells,
                            is_blank: false,
                        })? {
                            stop_streaming_rows = true;
                            if !read_past_preview_for_metadata {
                                break;
                            }
                        }
                    }
                } else if local.as_ref() == "sheetData" && preview_row_cap.is_some() {
                    // For preview mode, once we passed `preview_row_cap` we still flush leading blanks
                    // if there were no populated rows inside the preview window? No: empty leading blanks
                    // in a preview with no populated rows at all aren't shown unless needed, OR if
                    // `preview_row_cap` is set and `pending_blank_start` covers rows `1..=cap`, emit up to `cap`.
                    if !emitted_any_populated {
                        if let Some(bs) = pending_blank_start.take() {
                            let cap = preview_row_cap.unwrap_or(pending_blank_end);
                            for blank_r in bs..=pending_blank_end.min(cap) {
                                record_row_stats(&mut stats, blank_r, &[], true);
                                if !on_row(ParsedRow {
                                    excel_row: blank_r,
                                    cells: Vec::new(),
                                    is_blank: true,
                                })? {
                                    break;
                                }
                            }
                        }
                    }
                    if !read_past_preview_for_metadata {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    stats.unsupported_features = unsupported_set.into_iter().collect();
    stats.conversion_warnings = warning_set.into_iter().collect();
    Ok(stats)
}

fn extend_blank_span(start_opt: &mut Option<u64>, end_opt: &mut u64, from: u64, to: u64) {
    if from > to {
        return;
    }
    match start_opt {
        Some(s) => {
            *s = (*s).min(from);
            *end_opt = (*end_opt).max(to);
        }
        None => {
            *start_opt = Some(from);
            *end_opt = to;
        }
    }
}

fn record_row_stats(
    stats: &mut SheetStreamStats,
    excel_row: u64,
    cells: &[ParsedCell],
    is_blank: bool,
) {
    stats.observed_min_row = Some(
        stats
            .observed_min_row
            .map_or(excel_row, |m| m.min(excel_row)),
    );
    stats.observed_max_row = Some(
        stats
            .observed_max_row
            .map_or(excel_row, |m| m.max(excel_row)),
    );
    stats.total_rows_emitted += 1;
    if is_blank {
        stats.blank_rows_emitted += 1;
        return;
    }
    for c in cells {
        stats.observed_max_col_1based = stats.observed_max_col_1based.max(c.col_pos + 1);
        if c.formula.is_some() {
            stats.formula_cells += 1;
        }
        if c.value.is_some() {
            stats.non_empty_cell_count += 1;
        }
        match c.cell_type {
            CellType::String => stats.string_cells += 1,
            CellType::Number => stats.number_cells += 1,
            CellType::Date => stats.date_cells += 1,
            CellType::Bool => stats.bool_cells += 1,
            CellType::Error => stats.error_cells += 1,
            CellType::Empty => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_cell_element<R: std::io::BufRead>(
    xml: &mut XmlReader<R>,
    start_elem: &quick_xml::events::BytesStart<'_>,
    excel_row: u64,
    next_col_pos: &mut usize,
    ctx: &XlsxWorkbookContext,
    shared_formulas: &mut HashMap<u32, (u64, usize, String)>,
    unsupported_set: &mut BTreeSet<String>,
    warning_set: &mut BTreeSet<String>,
    buf: &mut Vec<u8>,
) -> Result<Option<ParsedCell>> {
    let mut ref_coord: Option<(u64, usize)> = None;
    let mut cell_t: Option<String> = None;
    let mut style_idx: Option<u32> = None;

    for attr in start_elem.attributes() {
        let attr = attr?;
        match attr.key.local_name().as_ref() {
            "r" => {
                let s = attr.normalized_value(XmlVersion::Implicit1_0)?;
                ref_coord = parse_cell_ref(&s);
            }
            "t" => {
                cell_t = Some(attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned());
            }
            "s" => {
                if let Ok(idx) = attr
                    .normalized_value(XmlVersion::Implicit1_0)?
                    .parse::<u32>()
                {
                    style_idx = Some(idx);
                }
            }
            _ => {}
        }
    }

    let col_pos = ref_coord.map(|(_, c)| c).unwrap_or(*next_col_pos);
    *next_col_pos = col_pos + 1;

    let mut raw_v: Option<String> = None;
    let mut inline_str: Option<String> = None;
    let mut formula_info: Option<FormulaInfo> = None;

    loop {
        buf.clear();
        match xml.read_event_into(buf)? {
            Event::End(e) if e.local_name().as_ref() == "c" => break,
            Event::Eof => bail!("Unexpected EOF inside <c> at row {excel_row}"),
            Event::Empty(e) if e.local_name().as_ref() == "f" => {
                formula_info = parse_formula_attrs(
                    &e,
                    String::new(),
                    excel_row,
                    col_pos,
                    shared_formulas,
                    unsupported_set,
                )?;
            }
            Event::Start(e) => {
                let local = e.local_name();
                match local.as_ref() {
                    "v" => {
                        raw_v = Some(read_text_until_end(xml, "v", true)?);
                    }
                    "is" => {
                        let (s, has_rich) = read_rich_text_container(xml, "is")?;
                        if has_rich {
                            unsupported_set.insert("rich_text_formatting".to_string());
                        }
                        inline_str = Some(s);
                    }
                    "f" => {
                        let expr = read_text_until_end(xml, "f", false)?;
                        formula_info = parse_formula_attrs(
                            &e,
                            expr,
                            excel_row,
                            col_pos,
                            shared_formulas,
                            unsupported_set,
                        )?;
                    }
                    other => {
                        let close_name = other.to_string();
                        let mut skip_buf = Vec::new();
                        skip_element(xml, &close_name, &mut skip_buf)?;
                    }
                }
            }
            _ => {}
        }
    }

    let t_str = cell_t.as_deref().unwrap_or("n");
    let (value, cell_type) = match t_str {
        "s" => {
            if let Some(v_raw) = raw_v {
                let idx_str = v_raw.trim();
                let idx: usize = idx_str.parse().with_context(|| {
                    format!(
                        "Invalid shared string index '{}' at {}{}",
                        v_raw,
                        index_to_excel_col(col_pos),
                        excel_row
                    )
                })?;
                let resolved = ctx.shared_strings.get(idx).ok_or_else(|| {
                    anyhow!(
                        "Shared string index {} out of bounds (table len {}) at {}{}",
                        idx,
                        ctx.shared_strings.len(),
                        index_to_excel_col(col_pos),
                        excel_row
                    )
                })?;
                (Some(resolved.to_string()), CellType::String)
            } else {
                (None, CellType::Empty)
            }
        }
        "inlineStr" => match inline_str {
            Some(s) => (Some(s), CellType::String),
            None => (None, CellType::Empty),
        },
        "str" => match raw_v {
            Some(s) => (Some(s), CellType::String),
            None => (None, CellType::Empty),
        },
        "b" => match raw_v.as_deref().map(str::trim) {
            Some("1") | Some("true") | Some("TRUE") => (Some("TRUE".to_string()), CellType::Bool),
            Some("0") | Some("false") | Some("FALSE") => {
                (Some("FALSE".to_string()), CellType::Bool)
            }
            Some(other) if !other.is_empty() => (Some(other.to_string()), CellType::Bool),
            _ => (None, CellType::Empty),
        },
        "e" => match raw_v {
            Some(s) if !s.is_empty() => (Some(s), CellType::Error),
            _ => (None, CellType::Empty),
        },
        "d" => match raw_v {
            Some(s) if !s.is_empty() => (Some(s), CellType::Date),
            _ => (None, CellType::Empty),
        },
        // Numeric (default `t="n"` or omitted)
        _ => match raw_v {
            None => (None, CellType::Empty),
            Some(v_raw) if v_raw.is_empty() => (None, CellType::Empty),
            Some(v_raw) => {
                let style = style_idx.and_then(|i| ctx.styles.get(i as usize));
                let is_date = style.is_some_and(|s| s.is_date);
                let is_time_only = style.is_some_and(|s| s.is_time_only);
                if is_date {
                    match v_raw.trim().parse::<f64>() {
                        Ok(serial) => {
                            match excel_serial_to_iso(serial, ctx.date_system, is_time_only) {
                                Ok(iso) => (Some(iso), CellType::Date),
                                Err(msg) => {
                                    warning_set.insert(format!("{msg:#}"));
                                    // Preserve raw numeric string losslessly on edge serials like 0 or 60
                                    (Some(v_raw), CellType::Number)
                                }
                            }
                        }
                        Err(_) => {
                            warning_set.insert(
                                "Non-numeric value inside date-formatted numeric cell; preserved raw text"
                                    .to_string(),
                            );
                            (Some(v_raw), CellType::Number)
                        }
                    }
                } else {
                    // Store exact `<v>` string verbatim: preserves full precision, `-0`, `0`, big numbers!
                    (Some(v_raw), CellType::Number)
                }
            }
        },
    };

    if value.is_none() && formula_info.is_none() {
        return Ok(None);
    }

    Ok(Some(ParsedCell {
        col_pos,
        value,
        cell_type,
        formula: formula_info,
        style_idx,
    }))
}

fn parse_formula_attrs(
    e: &quick_xml::events::BytesStart<'_>,
    expr: String,
    excel_row: u64,
    col_pos: usize,
    shared_formulas: &mut HashMap<u32, (u64, usize, String)>,
    unsupported_set: &mut BTreeSet<String>,
) -> Result<Option<FormulaInfo>> {
    let mut f_type = String::new();
    let mut si: Option<u32> = None;

    for attr in e.attributes() {
        let attr = attr?;
        match attr.key.local_name().as_ref() {
            "t" => f_type = attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned(),
            "si" => {
                si = attr
                    .normalized_value(XmlVersion::Implicit1_0)?
                    .parse::<u32>()
                    .ok()
            }
            _ => {}
        }
    }

    match f_type.as_str() {
        "" | "normal" => {
            if expr.is_empty() {
                Ok(None)
            } else {
                Ok(Some(FormulaInfo {
                    expr,
                    kind: "normal".to_string(),
                }))
            }
        }
        "shared" => {
            if !expr.is_empty() {
                if let Some(idx) = si {
                    shared_formulas.insert(idx, (excel_row, col_pos, expr.clone()));
                }
                Ok(Some(FormulaInfo {
                    expr,
                    kind: "shared_master".to_string(),
                }))
            } else {
                unsupported_set.insert("shared_formula_slave".to_string());
                let resolved_expr = if let Some(idx) = si {
                    if let Some((m_row, m_col, template)) = shared_formulas.get(&idx) {
                        let dr = excel_row as i64 - *m_row as i64;
                        let dc = col_pos as i64 - *m_col as i64;
                        expand_shared_formula_offset(template, dr, dc)
                    } else {
                        format!("/* shared si={idx} */")
                    }
                } else {
                    "/* shared */".to_string()
                };
                Ok(Some(FormulaInfo {
                    expr: resolved_expr,
                    kind: "shared_ref".to_string(),
                }))
            }
        }
        "array" => {
            unsupported_set.insert("array_formula".to_string());
            Ok(Some(FormulaInfo {
                expr,
                kind: "array".to_string(),
            }))
        }
        "dataTable" => {
            unsupported_set.insert("data_table_formula".to_string());
            Ok(Some(FormulaInfo {
                expr,
                kind: "data_table".to_string(),
            }))
        }
        other => Ok(Some(FormulaInfo {
            expr,
            kind: other.to_string(),
        })),
    }
}

/// Translates relative A1 references inside a shared formula template by `(row_delta, col_delta)`.
fn expand_shared_formula_offset(template: &str, row_delta: i64, col_delta: i64) -> String {
    if row_delta == 0 && col_delta == 0 {
        return template.to_string();
    }
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len() + 8);
    let mut i = 0usize;
    let mut in_double_quote = false;
    let mut in_single_quote = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            out.push('"');
            i += 1;
            continue;
        }
        if b == b'\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            out.push('\'');
            i += 1;
            continue;
        }
        if in_double_quote || in_single_quote {
            let ch = template[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'$' {
            let start = i;
            let mut end = i;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || bytes[end] == b'$'
                    || bytes[end] == b':'
                    || bytes[end] == b'.'
                    || bytes[end] == b'_')
            {
                end += 1;
            }
            let next_is_paren = end < bytes.len() && bytes[end] == b'(';
            let next_is_bang = end < bytes.len() && bytes[end] == b'!';
            let token = &template[start..end];
            if !next_is_paren && !next_is_bang {
                if let Some(translated) = offset_ref_or_range(token, row_delta, col_delta) {
                    out.push_str(&translated);
                    i = end;
                    continue;
                }
            }
            out.push_str(token);
            i = end;
        } else {
            let ch = template[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn offset_ref_or_range(token: &str, row_delta: i64, col_delta: i64) -> Option<String> {
    if let Some((a, b)) = token.split_once(':') {
        let ta = offset_single_cell_ref(a, row_delta, col_delta)?;
        let tb = offset_single_cell_ref(b, row_delta, col_delta)?;
        Some(format!("{ta}:{tb}"))
    } else {
        offset_single_cell_ref(token, row_delta, col_delta)
    }
}

fn offset_single_cell_ref(tok: &str, row_delta: i64, col_delta: i64) -> Option<String> {
    let mut s = tok;
    let abs_col = if let Some(rest) = s.strip_prefix('$') {
        s = rest;
        true
    } else {
        false
    };
    let mut col_len = 0usize;
    for b in s.bytes() {
        if b.is_ascii_alphabetic() {
            col_len += 1;
        } else {
            break;
        }
    }
    if col_len == 0 || col_len > 3 {
        return None;
    }
    let col_str = &s[..col_len];
    let mut rest = &s[col_len..];
    let abs_row = if let Some(after) = rest.strip_prefix('$') {
        rest = after;
        true
    } else {
        false
    };
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let row_1based: i64 = rest.parse().ok()?;
    let col_0based = excel_col_to_index(col_str)? as i64;
    if !(1..=1_048_576).contains(&row_1based) || col_0based >= 16_384 {
        return None;
    }

    let new_col = if abs_col {
        col_0based
    } else {
        col_0based + col_delta
    };
    let new_row = if abs_row {
        row_1based
    } else {
        row_1based + row_delta
    };
    if !(0..16_384).contains(&new_col) || !(1..=1_048_576).contains(&new_row) {
        return None;
    }

    let mut out = String::new();
    if abs_col {
        out.push('$');
    }
    out.push_str(&index_to_excel_col(new_col as usize));
    if abs_row {
        out.push('$');
    }
    out.push_str(&new_row.to_string());
    Some(out)
}

fn parse_row_num_attr(e: &quick_xml::events::BytesStart<'_>, last_excel_row: u64) -> Result<u64> {
    for attr in e.attributes() {
        let attr = attr?;
        if attr.key.local_name().as_ref() == "r" {
            if let Ok(n) = attr
                .normalized_value(XmlVersion::Implicit1_0)?
                .parse::<u64>()
            {
                if n >= 1 {
                    return Ok(n);
                }
            }
        }
    }
    Ok(last_excel_row + 1)
}

fn skip_element<R: std::io::BufRead>(
    xml: &mut XmlReader<R>,
    tag_local: &str,
    buf: &mut Vec<u8>,
) -> Result<()> {
    let mut depth = 1usize;
    loop {
        buf.clear();
        match xml.read_event_into(buf)? {
            Event::Start(e) if e.local_name().as_ref() == tag_local => depth += 1,
            Event::End(e) if e.local_name().as_ref() == tag_local => {
                depth -= 1;
                if depth == 0 {
                    return Ok(());
                }
            }
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

/// Reads exact text content of `<tag>...</tag>`, preserving leading/trailing whitespace & entities.
fn read_text_until_end<R: std::io::BufRead>(
    xml: &mut XmlReader<R>,
    end_local: &str,
    unescape_x: bool,
) -> Result<String> {
    let mut buf = Vec::with_capacity(256);
    let mut out = String::new();
    loop {
        buf.clear();
        match xml.read_event_into(&mut buf)? {
            Event::Text(t) => {
                out.push_str(&t.xml10_content());
            }
            Event::CData(c) => {
                out.push_str(&c.xml10_content());
            }
            Event::GeneralRef(r) => {
                append_general_ref(&r, &mut out)?;
            }
            Event::End(e) if e.local_name().as_ref() == end_local => break,
            Event::Eof => break,
            _ => {}
        }
    }
    if unescape_x {
        Ok(unescape_excel_x_escapes(&out).into_owned())
    } else {
        Ok(out)
    }
}

/// Reads `<si>` or `<is>` text container, concatenating `<t>` elements and skipping `<rPh>` phonetic runs.
fn read_rich_text_container<R: std::io::BufRead>(
    xml: &mut XmlReader<R>,
    end_local: &str,
) -> Result<(String, bool)> {
    let mut buf = Vec::with_capacity(256);
    let mut out = String::new();
    let mut in_rph = false;
    let mut run_count = 0usize;
    let mut has_rpr = false;

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf)? {
            Event::Start(e) => match e.local_name().as_ref() {
                "rPh" => in_rph = true,
                "r" if !in_rph => run_count += 1,
                "rPr" if !in_rph => has_rpr = true,
                "t" if !in_rph => {
                    let part = read_text_until_end(xml, "t", true)?;
                    out.push_str(&part);
                }
                _ => {}
            },
            Event::Empty(e) => match e.local_name().as_ref() {
                "rPr" if !in_rph => has_rpr = true,
                "t" => {} // empty `<t/>`
                _ => {}
            },
            Event::End(e) => {
                let local = e.local_name();
                if local.as_ref() == "rPh" {
                    in_rph = false;
                } else if local.as_ref() == end_local {
                    break;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    Ok((out, run_count > 1 || has_rpr))
}

fn append_general_ref(r: &BytesRef<'_>, out: &mut String) -> Result<()> {
    let decoded = r.as_ref();
    if let Some(ent) = resolve_xml_entity(decoded) {
        out.push_str(ent);
        return Ok(());
    }
    if let Some(ch) = r
        .resolve_char_ref()
        .map_err(|e| anyhow!("Invalid XML character reference '&{decoded};': {e}"))?
    {
        out.push(ch);
        return Ok(());
    }
    bail!("Unrecognized XML entity '&{decoded};'");
}

/// Unescapes OOXML `_xHHHH_` escapes (e.g. `_x000D_`, `_x005F_x000D_`, UTF-16 surrogates).
pub fn unescape_excel_x_escapes(original: &str) -> Cow<'_, str> {
    let Some((mut index, mut unit)) = find_x_escape(original, 0) else {
        return Cow::Borrowed(original);
    };
    let mut out = String::with_capacity(original.len());
    let mut copied = 0usize;
    loop {
        out.push_str(&original[copied..index]);
        index += 7;
        match unit {
            0xD800..=0xDBFF => match parse_x_escape_at(original, index) {
                Some(low @ 0xDC00..=0xDFFF) => {
                    let cp =
                        0x10000 + ((u32::from(unit) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
                    out.push(char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER));
                    index += 7;
                }
                _ => out.push(char::REPLACEMENT_CHARACTER),
            },
            0xDC00..=0xDFFF => out.push(char::REPLACEMENT_CHARACTER),
            _ => out.push(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER)),
        }
        copied = index;
        match find_x_escape(original, index) {
            Some((next_idx, next_unit)) => {
                index = next_idx;
                unit = next_unit;
            }
            None => break,
        }
    }
    out.push_str(&original[copied..]);
    Cow::Owned(out)
}

fn find_x_escape(s: &str, mut start: usize) -> Option<(usize, u16)> {
    while let Some(off) = s[start..].find('_') {
        let idx = start + off;
        if let Some(u) = parse_x_escape_at(s, idx) {
            return Some((idx, u));
        }
        start = idx + 1;
    }
    None
}

fn parse_x_escape_at(s: &str, idx: usize) -> Option<u16> {
    let bytes = s.as_bytes();
    if idx + 7 > bytes.len() {
        return None;
    }
    if bytes[idx] != b'_' || bytes[idx + 1] != b'x' || bytes[idx + 6] != b'_' {
        return None;
    }
    let hex = std::str::from_utf8(&bytes[idx + 2..idx + 6]).ok()?;
    u16::from_str_radix(hex, 16).ok()
}

/// Parses `xl/sharedStrings.xml` into a compact single-arena `SharedStringTable`.
fn parse_shared_strings_xml(
    zip: &mut ZipArchive<BufReader<File>>,
    zip_paths: &HashMap<String, String>,
    path: &str,
) -> Result<SharedStringTable> {
    let Some(entry_name) = zip_paths.get(&normalize_zip_path(path)) else {
        return Ok(SharedStringTable::default());
    };
    let zf = zip
        .by_name(entry_name)
        .with_context(|| format!("opening '{entry_name}'"))?;
    let mut xml = XmlReader::from_reader(BufReader::with_capacity(64 * 1024, zf));
    xml.config_mut().trim_text(false);

    let mut sst = SharedStringTable::default();
    let mut buf = Vec::with_capacity(1024);

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf)? {
            Event::Eof => break,
            Event::Start(e) if e.local_name().as_ref() == "sst" => {
                for attr in e.attributes() {
                    let attr = attr?;
                    if attr.key.local_name().as_ref() == "uniqueCount" {
                        if let Ok(n) = attr
                            .normalized_value(XmlVersion::Implicit1_0)?
                            .parse::<usize>()
                        {
                            sst.offsets.reserve(n.min(250_000) + 1);
                        }
                    }
                }
            }
            Event::Start(e) if e.local_name().as_ref() == "si" => {
                let (s, has_rich) = read_rich_text_container(&mut xml, "si")?;
                if has_rich {
                    sst.has_rich_text = true;
                }
                sst.push(&s);
            }
            Event::Empty(e) if e.local_name().as_ref() == "si" => {
                sst.push("");
            }
            _ => {}
        }
    }

    Ok(sst)
}

/// Parses `xl/styles.xml` into resolved `StyleInfo` indexed by cell style index (`s="..."`).
fn parse_styles_xml(
    zip: &mut ZipArchive<BufReader<File>>,
    zip_paths: &HashMap<String, String>,
    path: &str,
) -> Result<Vec<StyleInfo>> {
    let Some(entry_name) = zip_paths.get(&normalize_zip_path(path)) else {
        return Ok(Vec::new());
    };
    let zf = zip
        .by_name(entry_name)
        .with_context(|| format!("opening '{entry_name}'"))?;
    let mut xml = XmlReader::from_reader(BufReader::with_capacity(32 * 1024, zf));
    xml.config_mut().trim_text(false);

    let mut custom_num_fmts: HashMap<u32, String> = HashMap::new();
    let mut cell_xfs_num_fmts: Vec<u32> = Vec::new();
    let mut in_cell_xfs = false;
    let mut buf = Vec::with_capacity(1024);

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf)? {
            Event::Eof => break,
            Event::Start(e) => match e.local_name().as_ref() {
                "cellXfs" => in_cell_xfs = true,
                "numFmt" => {
                    let (id, code) = read_num_fmt_attrs(&e)?;
                    if let (Some(i), Some(c)) = (id, code) {
                        custom_num_fmts.insert(i, c);
                    }
                }
                "xf" if in_cell_xfs => {
                    cell_xfs_num_fmts.push(read_xf_num_fmt_id(&e)?);
                }
                _ => {}
            },
            Event::Empty(e) => match e.local_name().as_ref() {
                "numFmt" => {
                    let (id, code) = read_num_fmt_attrs(&e)?;
                    if let (Some(i), Some(c)) = (id, code) {
                        custom_num_fmts.insert(i, c);
                    }
                }
                "xf" if in_cell_xfs => {
                    cell_xfs_num_fmts.push(read_xf_num_fmt_id(&e)?);
                }
                _ => {}
            },
            Event::End(e) if e.local_name().as_ref() == "cellXfs" => {
                in_cell_xfs = false;
            }
            _ => {}
        }
    }

    let styles = cell_xfs_num_fmts
        .into_iter()
        .enumerate()
        .map(|(style_idx, num_fmt_id)| {
            let custom_code = custom_num_fmts.get(&num_fmt_id);
            let format_code = custom_code
                .cloned()
                .or_else(|| builtin_format_code(num_fmt_id).map(str::to_string))
                .unwrap_or_else(|| format!("fmt_{num_fmt_id}"));
            let (is_date, is_time_only) = if let Some(code) = custom_code {
                classify_format_code(code)
            } else {
                classify_builtin_fmt(num_fmt_id)
            };
            StyleInfo {
                style_idx: style_idx as u32,
                num_fmt_id,
                format_code,
                is_date,
                is_time_only,
            }
        })
        .collect();

    Ok(styles)
}

fn read_num_fmt_attrs(
    e: &quick_xml::events::BytesStart<'_>,
) -> Result<(Option<u32>, Option<String>)> {
    let mut id: Option<u32> = None;
    let mut code: Option<String> = None;
    for attr in e.attributes() {
        let attr = attr?;
        match attr.key.local_name().as_ref() {
            "numFmtId" => {
                id = attr
                    .normalized_value(XmlVersion::Implicit1_0)?
                    .parse::<u32>()
                    .ok()
            }
            "formatCode" => {
                code = Some(attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned())
            }
            _ => {}
        }
    }
    Ok((id, code))
}

fn read_xf_num_fmt_id(e: &quick_xml::events::BytesStart<'_>) -> Result<u32> {
    let mut num_fmt_id = 0u32;
    for attr in e.attributes() {
        let attr = attr?;
        if attr.key.local_name().as_ref() == "numFmtId" {
            if let Ok(v) = attr
                .normalized_value(XmlVersion::Implicit1_0)?
                .parse::<u32>()
            {
                num_fmt_id = v;
            }
        }
    }
    Ok(num_fmt_id)
}

fn classify_builtin_fmt(num_fmt_id: u32) -> (bool, bool) {
    match num_fmt_id {
        18..=21 | 45..=47 => (true, true),
        14..=17 | 22 | 27..=36 | 50..=58 | 71..=81 => (true, false),
        _ => (false, false),
    }
}

fn builtin_format_code(id: u32) -> Option<&'static str> {
    match id {
        0 => Some("General"),
        1 => Some("0"),
        2 => Some("0.00"),
        3 => Some("#,##0"),
        4 => Some("#,##0.00"),
        9 => Some("0%"),
        10 => Some("0.00%"),
        11 => Some("0.00E+00"),
        12 => Some("# ?/?"),
        13 => Some("# ??/??"),
        14 => Some("mm-dd-yy"),
        15 => Some("d-mmm-yy"),
        16 => Some("d-mmm"),
        17 => Some("mmm-yy"),
        18 => Some("h:mm AM/PM"),
        19 => Some("h:mm:ss AM/PM"),
        20 => Some("h:mm"),
        21 => Some("h:mm:ss"),
        22 => Some("m/d/yy h:mm"),
        37 => Some("#,##0 ;(#,##0)"),
        38 => Some("#,##0 ;[Red](#,##0)"),
        39 => Some("#,##0.00;(#,##0.00)"),
        40 => Some("#,##0.00;[Red](#,##0.00)"),
        45 => Some("mm:ss"),
        46 => Some("[h]:mm:ss"),
        47 => Some("mmss.0"),
        48 => Some("##0.0E+0"),
        49 => Some("@"),
        _ => None,
    }
}

/// Classifies an Excel custom `formatCode` into `(is_date_or_time, is_time_only)` safely.
/// Strips quoted literals `"..."`, bracketed color/locale tags `[...]`, and `\x`/`_x`/`*x` escapes first.
pub fn classify_format_code(code: &str) -> (bool, bool) {
    let mut escaped = false;
    let mut in_quotes = false;
    let mut bracket_depth = 0u8;
    let mut bracket_buf = String::new();

    let mut has_date_token = false;
    let mut has_time_token = false;
    let mut has_timedelta_bracket = false;

    let bytes = code.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = code[i..].chars().next().unwrap();
        let step = ch.len_utf8();

        if escaped {
            escaped = false;
            i += step;
            continue;
        }
        if in_quotes {
            if ch == '"' {
                in_quotes = false;
            }
            i += step;
            continue;
        }
        if bracket_depth > 0 {
            if ch == ']' {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    let lower_b = bracket_buf.to_ascii_lowercase();
                    if matches!(lower_b.as_str(), "h" | "hh" | "m" | "mm" | "s" | "ss") {
                        has_timedelta_bracket = true;
                        has_time_token = true;
                    }
                    bracket_buf.clear();
                }
            } else {
                bracket_buf.push(ch);
            }
            i += step;
            continue;
        }

        match ch {
            '\\' | '_' | '*' => {
                escaped = true;
            }
            '"' => {
                in_quotes = true;
            }
            '[' => {
                bracket_depth += 1;
                bracket_buf.clear();
            }
            ';' => {
                // Only inspect positive/primary section
                break;
            }
            'g' | 'G'
                if code
                    .get(i..i + 7)
                    .is_some_and(|s| s.eq_ignore_ascii_case("general")) =>
            {
                i += 7;
                continue;
            }
            'y' | 'Y' | 'd' | 'D' | 'b' | 'B' => {
                has_date_token = true;
            }
            'm' | 'M' => {
                // `m` is minute if close to `h`/`s` or after `am/pm`, otherwise month/date; both are date/time
                if has_time_token {
                    has_time_token = true;
                } else {
                    has_date_token = true;
                }
            }
            'h' | 'H' | 's' | 'S' => {
                has_time_token = true;
            }
            'e' | 'E' if !code[i + step..].starts_with(['+', '-']) => {
                has_date_token = true;
            }
            _ => {}
        }
        i += step;
    }

    if has_timedelta_bracket && !has_date_token {
        return (true, true);
    }
    let is_date = has_date_token || has_time_token;
    let is_time_only = has_time_token && !has_date_token;
    (is_date, is_time_only)
}

/// Converts an Excel serial number into ISO-8601 string (`YYYY-MM-DD`, `YYYY-MM-DD HH:MM:SS(.fff)`, or `HH:MM:SS(.fff)`).
pub fn excel_serial_to_iso(
    serial: f64,
    date_system: DateSystem,
    is_time_only: bool,
) -> Result<String> {
    if !serial.is_finite() || serial < 0.0 || serial > 2_958_465.999999 {
        bail!(
            "Excel date serial '{}' out of valid range; preserved raw value",
            serial
        );
    }

    let mut day_int = serial.floor() as i64;
    let frac = serial - (day_int as f64);
    let mut total_ms = (frac * 86_400_000.0).round() as i64;
    if total_ms >= 86_400_000 {
        day_int += 1;
        total_ms -= 86_400_000;
    }

    if is_time_only && day_int == 0 {
        let secs = (total_ms / 1000) as u32;
        let ms = (total_ms % 1000) as u32;
        let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, ms * 1_000_000)
            .ok_or_else(|| anyhow!("Invalid time serial '{serial}'"))?;
        return Ok(if ms == 0 {
            t.format("%H:%M:%S").to_string()
        } else {
            format!("{}.{:03}", t.format("%H:%M:%S"), ms)
        });
    }

    if date_system == DateSystem::Date1900 {
        if day_int == 0 && total_ms > 0 {
            let secs = (total_ms / 1000) as u32;
            let ms = (total_ms % 1000) as u32;
            let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, ms * 1_000_000)
                .ok_or_else(|| anyhow!("Invalid time serial '{serial}'"))?;
            return Ok(if ms == 0 {
                t.format("%H:%M:%S").to_string()
            } else {
                format!("{}.{:03}", t.format("%H:%M:%S"), ms)
            });
        }
        if day_int == 0 {
            bail!("Excel 1900 date serial 0 has no calendar date; preserved raw value");
        }
        if day_int == 60 {
            bail!("Excel 1900 leap-year bug serial 60 (1900-02-29); preserved raw value");
        }
    }

    let base = match date_system {
        DateSystem::Date1900 => {
            if day_int <= 59 {
                NaiveDate::from_ymd_opt(1899, 12, 31).unwrap()
            } else {
                NaiveDate::from_ymd_opt(1899, 12, 30).unwrap()
            }
        }
        DateSystem::Date1904 => NaiveDate::from_ymd_opt(1904, 1, 1).unwrap(),
    };

    let date = base
        .checked_add_signed(Duration::days(day_int))
        .ok_or_else(|| anyhow!("Excel date serial '{}' overflowed NaiveDate", serial))?;

    if total_ms == 0 {
        Ok(date.format("%Y-%m-%d").to_string())
    } else {
        let secs = (total_ms / 1000) as u32;
        let ms = (total_ms % 1000) as u32;
        let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, ms * 1_000_000)
            .ok_or_else(|| anyhow!("Invalid time component in serial '{serial}'"))?;
        if ms == 0 {
            Ok(format!(
                "{} {}",
                date.format("%Y-%m-%d"),
                t.format("%H:%M:%S")
            ))
        } else {
            Ok(format!(
                "{} {}.{:03}",
                date.format("%Y-%m-%d"),
                t.format("%H:%M:%S"),
                ms
            ))
        }
    }
}

fn normalize_zip_path(p: &str) -> String {
    p.replace('\\', "/")
        .trim_start_matches('/')
        .to_ascii_lowercase()
}

fn resolve_zip_entry(ctx: &XlsxWorkbookContext, path: &str) -> Option<String> {
    ctx.zip_paths.get(&normalize_zip_path(path)).cloned()
}

fn rels_path_for(part_path: &str) -> String {
    let norm = part_path.replace('\\', "/");
    if let Some((dir, file)) = norm.rsplit_once('/') {
        format!("{dir}/_rels/{file}.rels")
    } else {
        format!("_rels/{norm}.rels")
    }
}

fn zip_parent_dir(part_path: &str) -> String {
    let norm = part_path.replace('\\', "/");
    match norm.rsplit_once('/') {
        Some((dir, _)) => dir.to_string(),
        None => String::new(),
    }
}

fn resolve_relative_zip_path(base_dir: &str, target: &str) -> String {
    let cleaned = target.replace('\\', "/");
    if let Some(abs) = cleaned.strip_prefix('/') {
        return abs.to_string();
    }
    let mut stack: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in cleaned.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    stack.join("/")
}

fn resolve_workbook_path(
    zip: &mut ZipArchive<BufReader<File>>,
    zip_paths: &HashMap<String, String>,
) -> Result<String> {
    if let Some(entry_name) = zip_paths.get("_rels/.rels") {
        let rels = read_relationships(zip, zip_paths, entry_name)?;
        if let Some((_, target)) = rels.iter().find(|(_, v)| {
            let lv = v.to_ascii_lowercase();
            lv.ends_with("/workbook.xml") || lv == "workbook.xml"
        }) {
            let candidate = resolve_relative_zip_path("", target);
            if zip_paths.contains_key(&normalize_zip_path(&candidate)) {
                return Ok(candidate);
            }
        }
        if let Some((_, target)) = rels.iter().find(|(_, v)| {
            let lv = v.to_ascii_lowercase();
            lv.ends_with("workbook.xml") || lv.contains("workbook")
        }) {
            let candidate = resolve_relative_zip_path("", target);
            if zip_paths.contains_key(&normalize_zip_path(&candidate)) {
                return Ok(candidate);
            }
        }
    }
    if zip_paths.contains_key("xl/workbook.xml") {
        return Ok("xl/workbook.xml".to_string());
    }
    bail!("Corrupted .xlsx file: missing xl/workbook.xml")
}

fn read_relationships(
    zip: &mut ZipArchive<BufReader<File>>,
    zip_paths: &HashMap<String, String>,
    path: &str,
) -> Result<HashMap<String, String>> {
    let Some(entry_name) = zip_paths.get(&normalize_zip_path(path)) else {
        return Ok(HashMap::new());
    };
    let zf = zip
        .by_name(entry_name)
        .with_context(|| format!("opening '{entry_name}'"))?;
    let mut xml = XmlReader::from_reader(BufReader::new(zf));
    let mut map = HashMap::new();
    let mut buf = Vec::with_capacity(512);

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf)? {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == "Relationship" => {
                let mut id: Option<String> = None;
                let mut target: Option<String> = None;
                for attr in e.attributes() {
                    let attr = attr?;
                    match attr.key.local_name().as_ref() {
                        "Id" => {
                            id = Some(attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned())
                        }
                        "Target" => {
                            target =
                                Some(attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned())
                        }
                        _ => {}
                    }
                }
                if let (Some(i), Some(t)) = (id, target) {
                    map.insert(i, t);
                }
            }
            _ => {}
        }
    }
    Ok(map)
}

fn parse_workbook_xml(
    zip: &mut ZipArchive<BufReader<File>>,
    zip_paths: &HashMap<String, String>,
    path: &str,
) -> Result<(DateSystem, Vec<SheetDescriptor>)> {
    let entry_name = zip_paths
        .get(&normalize_zip_path(path))
        .ok_or_else(|| anyhow!("Missing workbook XML '{path}'"))?;
    let zf = zip
        .by_name(entry_name)
        .with_context(|| format!("opening '{entry_name}'"))?;
    let mut xml = XmlReader::from_reader(BufReader::new(zf));
    xml.config_mut().trim_text(false);

    let mut date_system = DateSystem::Date1900;
    let mut sheets = Vec::new();
    let mut buf = Vec::with_capacity(512);

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf)? {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) => match e.local_name().as_ref() {
                "workbookPr" => {
                    for attr in e.attributes() {
                        let attr = attr?;
                        if attr.key.local_name().as_ref() == "date1904" {
                            let val = attr.normalized_value(XmlVersion::Implicit1_0)?;
                            if val == "1" || val.eq_ignore_ascii_case("true") {
                                date_system = DateSystem::Date1904;
                            }
                        }
                    }
                }
                "sheet" => {
                    let mut name = String::new();
                    let mut state = "visible".to_string();
                    let mut rel_id: Option<String> = None;
                    for attr in e.attributes() {
                        let attr = attr?;
                        match attr.key.local_name().as_ref() {
                            "name" => {
                                name = attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned()
                            }
                            "state" => {
                                state = attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned()
                            }
                            "id" => {
                                rel_id = Some(
                                    attr.normalized_value(XmlVersion::Implicit1_0)?.into_owned(),
                                )
                            }
                            _ => {}
                        }
                    }
                    let idx = sheets.len();
                    sheets.push(SheetDescriptor {
                        sheet_index: idx,
                        name,
                        state,
                        target_path: rel_id,
                    });
                }
                _ => {}
            },
            _ => {}
        }
    }

    Ok((date_system, sheets))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    #[test]
    fn converts_excel_column_letters_and_refs() {
        assert_eq!(excel_col_to_index("A"), Some(0));
        assert_eq!(excel_col_to_index("Z"), Some(25));
        assert_eq!(excel_col_to_index("AA"), Some(26));
        assert_eq!(excel_col_to_index("XFD"), Some(16383));
        assert_eq!(index_to_excel_col(0), "A");
        assert_eq!(index_to_excel_col(25), "Z");
        assert_eq!(index_to_excel_col(26), "AA");
        assert_eq!(index_to_excel_col(16383), "XFD");
        assert_eq!(parse_cell_ref("AB12"), Some((12, 27)));
        assert_eq!(parse_cell_ref("$C$5"), Some((5, 2)));
        assert_eq!(parse_range_ref("A1:D10"), Some((1, 0, 10, 3)));
    }

    #[test]
    fn converts_1900_and_1904_dates_and_timestamps() {
        assert_eq!(
            excel_serial_to_iso(1.0, DateSystem::Date1900, false).unwrap(),
            "1900-01-01"
        );
        assert_eq!(
            excel_serial_to_iso(59.0, DateSystem::Date1900, false).unwrap(),
            "1900-02-28"
        );
        assert!(excel_serial_to_iso(60.0, DateSystem::Date1900, false).is_err());
        assert_eq!(
            excel_serial_to_iso(61.0, DateSystem::Date1900, false).unwrap(),
            "1900-03-01"
        );
        assert_eq!(
            excel_serial_to_iso(45731.5, DateSystem::Date1900, false).unwrap(),
            "2025-03-15 12:00:00"
        );
        assert_eq!(
            excel_serial_to_iso(0.75, DateSystem::Date1900, true).unwrap(),
            "18:00:00"
        );
        assert_eq!(
            excel_serial_to_iso(0.0, DateSystem::Date1904, false).unwrap(),
            "1904-01-01"
        );
    }

    #[test]
    fn classifies_custom_date_format_codes_safely() {
        assert_eq!(classify_format_code("General"), (false, false));
        assert_eq!(classify_format_code("#,##0.00"), (false, false));
        assert_eq!(classify_format_code("0.00E+00"), (false, false));
        assert_eq!(classify_format_code("\"USD \"#,##0.00"), (false, false));
        assert_eq!(classify_format_code("[Red](#,##0.00)"), (false, false));
        assert_eq!(classify_format_code("yyyy-mm-dd"), (true, false));
        assert_eq!(classify_format_code("dd/mm/yyyy hh:mm:ss"), (true, false));
        assert_eq!(classify_format_code("hh:mm:ss"), (true, true));
        assert_eq!(classify_format_code("[h]:mm:ss"), (true, true));
    }

    #[test]
    fn preserves_whitespace_rich_text_and_skips_phonetic_in_sst() {
        let dir = std::env::temp_dir().join(format!("rustd_sst_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let xlsx_path = dir.join("sst_test.xlsx");
        {
            let file = File::create(&xlsx_path).unwrap();
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default();

            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"></Types>"#).unwrap();
            zip.start_file("_rels/.rels", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#).unwrap();
            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#).unwrap();
            zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#).unwrap();
            zip.start_file("xl/sharedStrings.xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3" uniqueCount="3"><si><t xml:space="preserve">  00123  </t><rPh sb="0" eb="1"><t>IGNORED</t></rPh></si><si><r><rPr><b/></rPr><t>Hello &amp; </t></r><r><t>World</t></r></si><si><t>Line1_x000D__x000A_Line2</t></si></sst>"#).unwrap();
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c><c r="C1" t="s"><v>2</v></c></row></sheetData></worksheet>"#).unwrap();
            zip.finish().unwrap();
        }

        let (_, ctx) = open_xlsx_context(&xlsx_path).unwrap();
        assert_eq!(ctx.shared_strings.get(0), Some("  00123  "));
        assert_eq!(ctx.shared_strings.get(1), Some("Hello & World"));
        assert_eq!(ctx.shared_strings.get(2), Some("Line1\r\nLine2"));
        assert!(ctx.shared_strings.has_rich_text);
        assert!(ctx
            .workbook_unsupported
            .contains(&"rich_text_formatting".to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expands_shared_formula_references() {
        assert_eq!(
            expand_shared_formula_offset("A2+$B$1*C2", 3, 1),
            "B5+$B$1*D5"
        );
        assert_eq!(
            expand_shared_formula_offset("SUM(A2:A10)", 1, 2),
            "SUM(C3:C11)"
        );
        assert_eq!(
            expand_shared_formula_offset("Sheet2!A1+'Sales Q1'!B2+Q1!C3", 1, 1),
            "Sheet2!B2+'Sales Q1'!C3+Q1!D4"
        );
    }

    #[test]
    fn handles_utf8_format_codes_surrogate_x_escapes_and_formula_literals() {
        // Multi-byte UTF-8 after 'g' crossing byte offset 7 must not panic
        assert_eq!(classify_format_code("g12345é"), (false, false));
        assert_eq!(classify_format_code("g12345é yyyy-mm-dd"), (true, false));

        // Split surrogate pair and literal _x000D_ in formula
        let dir = std::env::temp_dir().join(format!("rustd_xlsx_edge_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let xlsx_path = dir.join("edge.xlsx");
        {
            let file = File::create(&xlsx_path).unwrap();
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default();

            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"></Types>"#).unwrap();
            zip.start_file("_rels/.rels", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="./xl/workbook.xml"/></Relationships>"#).unwrap();
            zip.start_file("xl/workbook.xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#).unwrap();
            zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#).unwrap();
            zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>_xD83D_<![CDATA[_xDE00_]]></t></is></c><c r="B1" t="n"><f>FIND("_x000D_",A1)</f><v>0</v></c></row></sheetData></worksheet>"#).unwrap();
            zip.finish().unwrap();
        }

        let (mut zip, ctx) = open_xlsx_context(&xlsx_path).unwrap();
        let cancel = AtomicBool::new(false);
        let mut rows = Vec::new();
        stream_workbook_worksheet(&xlsx_path, Some(&mut zip), Some(&ctx), "Sheet1", &cancel, |r| {
            rows.push(r);
            Ok(true)
        })
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cells[0].value.as_deref(), Some("😀"));
        assert_eq!(
            rows[0].cells[1].formula.as_ref().map(|f| f.expr.as_str()),
            Some(r#"FIND("_x000D_",A1)"#)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
