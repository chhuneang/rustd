use anyhow::{Context, Result};
use calamine::{open_workbook, open_workbook_auto, Data, DataRef, Reader, Xlsx};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use crate::cleaner::{cell_raw_header_str, clean_text, detect_header_from_slices};
use crate::ingest::discover_xlsx_files;
use crate::schema::{map_header, normalize_header_token, CanonicalCol};

pub const DEFAULT_SCAN_ROWS: usize = 25;

/// Origin of a column's canonical target mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingSource {
    Auto,
    Profile,
    Manual,
    Unmapped,
}

impl MappingSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Profile => "Profile",
            Self::Manual => "Manual",
            Self::Unmapped => "Unmapped",
        }
    }
}

/// Reusable JSON mapping profile saved under `./mapping_profiles/*.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MappingProfile {
    pub profile_name: String,
    #[serde(default = "default_scan_rows")]
    pub header_scan_rows: usize,
    #[serde(default)]
    pub mappings: HashMap<CanonicalCol, Vec<String>>,
    #[serde(default)]
    pub explicit_overrides: HashMap<String, CanonicalCol>,
    #[serde(default)]
    pub ignored_headers: Vec<String>,
}

fn default_scan_rows() -> usize {
    DEFAULT_SCAN_ROWS
}

impl MappingProfile {
    pub fn resolve_header(&self, raw_header: &str) -> Option<Option<CanonicalCol>> {
        let norm = normalize_header_token(raw_header);
        if norm.is_empty() {
            return None;
        }
        if self
            .ignored_headers
            .iter()
            .any(|h| normalize_header_token(h) == norm)
        {
            return Some(None);
        }
        if let Some(&target) = self.explicit_overrides.get(&norm) {
            return Some(Some(target));
        }
        for (raw_k, &target) in &self.explicit_overrides {
            if normalize_header_token(raw_k) == norm {
                return Some(Some(target));
            }
        }
        for (&canonical, aliases) in &self.mappings {
            if aliases.iter().any(|a| normalize_header_token(a) == norm) {
                return Some(Some(canonical));
            }
        }
        None
    }
}

/// One detected header column inside a scanned worksheet.
#[derive(Debug, Clone)]
pub struct ScannedColumn {
    pub col_idx: usize,
    pub raw_header: String,
    pub normalized_header: String,
    pub sample_values: Vec<String>,
    pub mapped_target: Option<CanonicalCol>,
    pub source: MappingSource,
}

/// One scanned worksheet with detected header row and sample data.
#[derive(Debug, Clone)]
pub struct ScannedSheet {
    pub source_file: String,
    pub sheet_name: String,
    pub header_row_idx: usize,
    pub columns: Vec<ScannedColumn>,
    pub error: Option<String>,
}

/// Complete pre-flight scan across all `.xlsx` files in a folder.
#[derive(Debug, Clone)]
pub struct HeaderScanResult {
    pub input_dir: PathBuf,
    pub scan_rows: usize,
    pub sheets: Vec<ScannedSheet>,
}

/// Resolved ingestion plan passed directly from Tab 1 to parallel Rayon workers.
#[derive(Debug, Clone)]
pub struct SheetMappingPlan {
    pub source_file: String,
    pub sheet_name: String,
    pub header_row_idx: usize,
    pub col_map: HashMap<CanonicalCol, usize>,
    pub unmapped_headers: Vec<String>,
}

pub fn default_profiles_dir() -> PathBuf {
    PathBuf::from("./mapping_profiles")
}

/// Loads all valid `*.json` mapping profiles from `dir`, ignoring unreadable/invalid files.
pub fn load_profiles(dir: &Path) -> Vec<MappingProfile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut profiles = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_json = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if !is_json || !path.is_file() {
            continue;
        }
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(profile) = serde_json::from_str::<MappingProfile>(&raw) {
                profiles.push(profile);
            }
        }
    }
    profiles.sort_by(|a, b| a.profile_name.cmp(&b.profile_name));
    profiles
}

/// Saves a `MappingProfile` as sanitized JSON under `dir/<profile>.json`.
pub fn save_profile(dir: &Path, profile: &MappingProfile) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating profiles directory {}", dir.display()))?;
    let slug: String = profile
        .profile_name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let file_stem = if slug.trim_matches('_').is_empty() {
        "custom_profile"
    } else {
        slug.trim_matches('_')
    };
    let path = dir.join(format!("{file_stem}.json"));
    let json = serde_json::to_string_pretty(profile).context("serializing mapping profile")?;
    std::fs::write(&path, json).with_context(|| format!("writing profile {}", path.display()))?;
    Ok(path)
}

/// Picks the best-matching saved profile for the scanned headers (requires >= 2 profile hits).
pub fn auto_match_profile<'a>(
    profiles: &'a [MappingProfile],
    scan: &HeaderScanResult,
) -> Option<&'a MappingProfile> {
    let mut best: Option<(usize, &'a MappingProfile)> = None;
    for prof in profiles {
        let mut hits = 0usize;
        for sheet in &scan.sheets {
            for col in &sheet.columns {
                if matches!(prof.resolve_header(&col.raw_header), Some(Some(_))) {
                    hits += 1;
                }
            }
        }
        if hits >= 2 {
            match best {
                Some((best_hits, _)) if hits <= best_hits => {}
                _ => best = Some((hits, prof)),
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Performs a fast header-only scan across all `.xlsx` files in `input_dir` using streaming reads.
pub fn scan_folder_headers(input_dir: &Path, scan_rows: usize) -> Result<HeaderScanResult> {
    let files = discover_xlsx_files(input_dir)?;
    if files.is_empty() {
        anyhow::bail!("No .xlsx files found inside {}", input_dir.display());
    }

    let max_read_rows = scan_rows.saturating_add(15);
    let mut sheets: Vec<ScannedSheet> = files
        .par_iter()
        .flat_map(|file_path| scan_single_workbook(file_path, scan_rows, max_read_rows))
        .collect();

    sheets.sort_by(|a, b| {
        a.source_file
            .cmp(&b.source_file)
            .then_with(|| a.sheet_name.cmp(&b.sheet_name))
    });

    Ok(HeaderScanResult {
        input_dir: input_dir.to_path_buf(),
        scan_rows,
        sheets,
    })
}

fn scan_single_workbook(
    file_path: &Path,
    scan_rows: usize,
    max_read_rows: usize,
) -> Vec<ScannedSheet> {
    let file_name = file_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown.xlsx")
        .to_string();

    if let Ok(mut xlsx) = open_workbook::<Xlsx<BufReader<File>>, _>(file_path) {
        let sheet_names = xlsx.sheet_names().to_vec();
        let mut out = Vec::with_capacity(sheet_names.len());
        for sheet_name in sheet_names {
            match read_top_rows_streaming(&mut xlsx, &sheet_name, max_read_rows) {
                Ok(top_rows) => {
                    out.push(build_scanned_sheet(
                        &file_name,
                        &sheet_name,
                        &top_rows,
                        scan_rows,
                    ));
                }
                Err(e) => out.push(ScannedSheet {
                    source_file: file_name.clone(),
                    sheet_name,
                    header_row_idx: 0,
                    columns: Vec::new(),
                    error: Some(e.to_string()),
                }),
            }
        }
        return out;
    }

    // Fallback for non-XLSX workbooks if any appear.
    let mut wb = match open_workbook_auto(file_path) {
        Ok(w) => w,
        Err(e) => {
            return vec![ScannedSheet {
                source_file: file_name,
                sheet_name: "(workbook)".to_string(),
                header_row_idx: 0,
                columns: Vec::new(),
                error: Some(format!("Failed to open workbook: {e}")),
            }];
        }
    };

    let sheet_names = wb.sheet_names().to_vec();
    let mut out = Vec::with_capacity(sheet_names.len());
    for sheet_name in sheet_names {
        match wb.worksheet_range(&sheet_name) {
            Ok(range) => {
                let start_row = range.start().map(|(r, _)| r as usize).unwrap_or(0);
                let top_rows: Vec<Vec<Data>> =
                    range.rows().take(max_read_rows).map(|r| r.to_vec()).collect();
                let mut sheet =
                    build_scanned_sheet(&file_name, &sheet_name, &top_rows, scan_rows);
                sheet.header_row_idx += start_row;
                out.push(sheet);
            }
            Err(e) => out.push(ScannedSheet {
                source_file: file_name.clone(),
                sheet_name,
                header_row_idx: 0,
                columns: Vec::new(),
                error: Some(format!("Failed to read sheet: {e}")),
            }),
        }
    }
    out
}

fn read_top_rows_streaming(
    xlsx: &mut Xlsx<BufReader<File>>,
    sheet_name: &str,
    max_rows: usize,
) -> Result<Vec<Vec<Data>>> {
    let mut reader = xlsx
        .worksheet_cells_reader(sheet_name)
        .with_context(|| format!("opening streaming reader for {sheet_name}"))?;
    let mut rows: Vec<Vec<Data>> = Vec::new();
    while let Some(cell) = reader.next_cell()? {
        let (r_u32, c_u32) = cell.get_position();
        let r = r_u32 as usize;
        if r >= max_rows {
            break;
        }
        let c = c_u32 as usize;
        if rows.len() <= r {
            rows.resize_with(r + 1, Vec::new);
        }
        if rows[r].len() <= c {
            rows[r].resize(c + 1, Data::Empty);
        }
        rows[r][c] = data_from_ref(cell.get_value());
    }
    Ok(rows)
}

fn data_from_ref(val: &DataRef<'_>) -> Data {
    match val {
        DataRef::Int(i) => Data::Int(*i),
        DataRef::Float(f) => Data::Float(*f),
        DataRef::String(s) => Data::String(s.clone()),
        DataRef::SharedString(s) => Data::String((*s).to_string()),
        DataRef::Bool(b) => Data::Bool(*b),
        DataRef::DateTime(dt) => Data::DateTime(*dt),
        DataRef::DateTimeIso(s) => Data::DateTimeIso(s.clone()),
        DataRef::DurationIso(s) => Data::DurationIso(s.clone()),
        DataRef::Error(e) => Data::Error(e.clone()),
        DataRef::Empty => Data::Empty,
    }
}

fn build_scanned_sheet(
    file_name: &str,
    sheet_name: &str,
    top_rows: &[Vec<Data>],
    scan_rows: usize,
) -> ScannedSheet {
    if top_rows.is_empty() {
        return ScannedSheet {
            source_file: file_name.to_string(),
            sheet_name: sheet_name.to_string(),
            header_row_idx: 0,
            columns: Vec::new(),
            error: None,
        };
    }

    let scan_count = top_rows.len().min(scan_rows);
    let slices: Vec<&[Data]> = top_rows[..scan_count].iter().map(Vec::as_slice).collect();
    let detection = detect_header_from_slices(&slices);

    let Some(header_row) = top_rows.get(detection.header_row_idx) else {
        return ScannedSheet {
            source_file: file_name.to_string(),
            sheet_name: sheet_name.to_string(),
            header_row_idx: 0,
            columns: Vec::new(),
            error: None,
        };
    };

    let data_rows = &top_rows[(detection.header_row_idx + 1).min(top_rows.len())..];
    let mut seen_targets = HashSet::new();
    let mut columns = Vec::new();

    for (col_idx, cell) in header_row.iter().enumerate() {
        let raw_header = cell_raw_header_str(cell);
        if raw_header.is_empty() {
            continue;
        }
        let normalized_header = normalize_header_token(&raw_header);
        let mut samples = Vec::new();
        for data_row in data_rows {
            if samples.len() >= 3 {
                break;
            }
            if let Some(sample_cell) = data_row.get(col_idx) {
                let (txt, _) = clean_text(sample_cell, false);
                if let Some(s) = txt {
                    if !samples.contains(&s) {
                        samples.push(s);
                    }
                }
            }
        }

        let (mapped_target, source) = match map_header(&raw_header) {
            Some(c) if seen_targets.insert(c) => (Some(c), MappingSource::Auto),
            _ => (None, MappingSource::Unmapped),
        };

        columns.push(ScannedColumn {
            col_idx,
            raw_header,
            normalized_header,
            sample_values: samples,
            mapped_target,
            source,
        });
    }

    ScannedSheet {
        source_file: file_name.to_string(),
        sheet_name: sheet_name.to_string(),
        header_row_idx: detection.header_row_idx,
        columns,
        error: None,
    }
}

/// Applies an optional `MappingProfile` over scanned sheets while keeping unique targets per sheet.
/// Pass 1 applies explicit profile overrides/ignores first so they take priority over built-in aliases.
pub fn apply_profile(scan: &mut HeaderScanResult, profile: Option<&MappingProfile>) {
    for sheet in &mut scan.sheets {
        let mut used = HashSet::new();
        let mut resolved_by_profile = vec![false; sheet.columns.len()];

        if let Some(prof) = profile {
            for (idx, col) in sheet.columns.iter_mut().enumerate() {
                if let Some(override_result) = prof.resolve_header(&col.raw_header) {
                    resolved_by_profile[idx] = true;
                    match override_result {
                        Some(target) if used.insert(target) => {
                            col.mapped_target = Some(target);
                            col.source = MappingSource::Profile;
                        }
                        _ => {
                            col.mapped_target = None;
                            col.source = MappingSource::Unmapped;
                        }
                    }
                }
            }
        }

        for (idx, col) in sheet.columns.iter_mut().enumerate() {
            if resolved_by_profile[idx] {
                continue;
            }
            match map_header(&col.raw_header) {
                Some(target) if used.insert(target) => {
                    col.mapped_target = Some(target);
                    col.source = MappingSource::Auto;
                }
                _ => {
                    col.mapped_target = None;
                    col.source = MappingSource::Unmapped;
                }
            }
        }
    }
}

/// Sets a manual dropdown override on a single sheet column, keeping canonical targets unique.
pub fn set_manual_mapping(
    sheet: &mut ScannedSheet,
    col_idx: usize,
    target: Option<CanonicalCol>,
) {
    if let Some(new_target) = target {
        for other in &mut sheet.columns {
            if other.col_idx != col_idx && other.mapped_target == Some(new_target) {
                other.mapped_target = None;
                other.source = MappingSource::Unmapped;
            }
        }
    }
    if let Some(col) = sheet.columns.iter_mut().find(|c| c.col_idx == col_idx) {
        col.mapped_target = target;
        col.source = MappingSource::Manual;
    }
}

/// Captures the current preview mappings into a saveable `MappingProfile`.
pub fn build_profile_from_scan(
    profile_name: String,
    header_scan_rows: usize,
    scan: &HeaderScanResult,
) -> MappingProfile {
    let mut mappings: HashMap<CanonicalCol, Vec<String>> = HashMap::new();
    let mut explicit_overrides: HashMap<String, CanonicalCol> = HashMap::new();
    let mut ignored_headers: Vec<String> = Vec::new();

    for sheet in &scan.sheets {
        for col in &sheet.columns {
            let norm = col.normalized_header.clone();
            if norm.is_empty() {
                continue;
            }
            match col.mapped_target {
                Some(target) => {
                    let list = mappings.entry(target).or_default();
                    if !list.iter().any(|existing| existing == &norm) {
                        list.push(norm.clone());
                    }
                    if col.source == MappingSource::Manual || col.source == MappingSource::Profile {
                        explicit_overrides.insert(norm, target);
                    }
                }
                None => {
                    if col.source == MappingSource::Manual
                        && !ignored_headers.iter().any(|h| h == &norm)
                    {
                        ignored_headers.push(norm);
                    }
                }
            }
        }
    }

    MappingProfile {
        profile_name,
        header_scan_rows,
        mappings,
        explicit_overrides,
        ignored_headers,
    }
}

/// Converts the user-confirmed preview into per-sheet ingestion plans for Rayon workers.
pub fn build_ingestion_plans(scan: &HeaderScanResult) -> Vec<SheetMappingPlan> {
    scan.sheets
        .iter()
        .filter(|s| s.error.is_none() && !s.columns.is_empty())
        .map(|s| {
            let mut col_map = HashMap::new();
            let mut unmapped_headers = Vec::new();
            for col in &s.columns {
                match col.mapped_target {
                    Some(target) => {
                        col_map.entry(target).or_insert(col.col_idx);
                    }
                    None => unmapped_headers.push(col.raw_header.clone()),
                }
            }
            SheetMappingPlan {
                source_file: s.source_file.clone(),
                sheet_name: s.sheet_name.clone(),
                header_row_idx: s.header_row_idx,
                col_map,
                unmapped_headers,
            }
        })
        .collect()
}

/// Returns sheets missing any core GL field (`posting_date`, `debit`, `credit`) for UI warnings.
pub fn missing_core_fields_by_sheet(scan: &HeaderScanResult) -> Vec<(String, Vec<CanonicalCol>)> {
    let mut warnings = Vec::new();
    for sheet in &scan.sheets {
        if sheet.error.is_some() || sheet.columns.is_empty() {
            continue;
        }
        let mapped: HashSet<CanonicalCol> = sheet
            .columns
            .iter()
            .filter_map(|c| c.mapped_target)
            .collect();
        let missing: Vec<CanonicalCol> = CanonicalCol::ALL
            .iter()
            .copied()
            .filter(|c| c.is_core_field() && !mapped.contains(c))
            .collect();
        if !missing.is_empty() {
            warnings.push((
                format!("{} :: {}", sheet.source_file, sheet.sheet_name),
                missing,
            ));
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample_gen::generate_sample_dataset;

    #[test]
    fn scans_headers_extracts_samples_and_persists_profiles() {
        let base = std::env::temp_dir().join(format!("rustd_mapper_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let xlsx_dir = base.join("xlsx");
        let prof_dir = base.join("profiles");

        generate_sample_dataset(&xlsx_dir, 10).expect("sample gen");

        let mut scan = scan_folder_headers(&xlsx_dir, DEFAULT_SCAN_ROWS).expect("scan headers");
        assert_eq!(scan.sheets.len(), 3);

        let jan = scan
            .sheets
            .iter_mut()
            .find(|s| s.sheet_name == "Jan_GL")
            .expect("Jan_GL");
        assert_eq!(jan.header_row_idx, 3);
        let extra = jan
            .columns
            .iter()
            .find(|c| c.raw_header == "Extra Flag")
            .expect("Extra Flag column");
        assert_eq!(extra.mapped_target, None);
        assert_eq!(extra.sample_values, vec!["REVIEW"]);

        // Manually map Extra Flag -> Memo (clears Narration from Memo cleanly)
        let extra_idx = extra.col_idx;
        set_manual_mapping(jan, extra_idx, Some(CanonicalCol::Memo));
        assert!(missing_core_fields_by_sheet(&scan).is_empty());

        let profile = build_profile_from_scan("Acme Client".into(), 25, &scan);
        save_profile(&prof_dir, &profile).expect("save profile");
        let loaded = load_profiles(&prof_dir);
        assert_eq!(loaded.len(), 1);

        // Fresh scan + auto-match + apply profile restores the manual override.
        let mut fresh = scan_folder_headers(&xlsx_dir, DEFAULT_SCAN_ROWS).expect("rescan");
        let matched = auto_match_profile(&loaded, &fresh).expect("auto match");
        apply_profile(&mut fresh, Some(matched));
        let jan2 = fresh
            .sheets
            .iter()
            .find(|s| s.sheet_name == "Jan_GL")
            .expect("Jan_GL rescan");
        let extra2 = jan2
            .columns
            .iter()
            .find(|c| c.raw_header == "Extra Flag")
            .expect("Extra Flag");
        assert_eq!(extra2.mapped_target, Some(CanonicalCol::Memo));
        assert_eq!(extra2.source, MappingSource::Profile);

        let _ = std::fs::remove_dir_all(&base);
    }
}
