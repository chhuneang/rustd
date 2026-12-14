use anyhow::{bail, Context, Result};
use calamine::{open_workbook_auto, Reader};
use duckdb::{params, Appender, Connection};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Instant, UNIX_EPOCH};
use walkdir::WalkDir;

use crate::cleaner::{clean_row, detect_header_row, RowCleanStats};
use crate::db::{create_gl_table, drop_gl_entries_any};
use crate::header_mapper::SheetMappingPlan;
use crate::schema::{format_count, GlRow};

const CHUNK_SIZE: usize = 20_000;
const SHARD_ID_STRIDE: i64 = 100_000_000;

/// Output persistence format chosen by the user in Tab 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Combined DuckDB table (`gl_entries`) inside a `.duckdb` file (default).
    DuckDb,
    /// Single ZSTD-compressed `.parquet` file mounted in Grid View via `read_parquet`.
    SingleParquet,
    /// Per-workbook `.parquet` shards + manifest + unified DuckDB view (Advanced Mode).
    ShardedParquet,
}

/// Configuration for a Clean & Import batch run.
#[derive(Debug, Clone)]
pub struct IngestConfig {
    pub input_dir: PathBuf,
    pub output_path: PathBuf,
    pub output_format: OutputFormat,
    pub sharded_parquet_dir: Option<PathBuf>,
    pub incremental_skip_unchanged: bool,
    pub mapping_plans: Option<Vec<SheetMappingPlan>>,
}

/// Per-sheet ingestion and data-quality audit statistics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SheetReport {
    pub source_file: String,
    pub sheet_name: String,
    pub header_row_1based: usize,
    pub ingested_rows: u64,
    pub skipped_blank_rows: u64,
    pub unmapped_headers: Vec<String>,
    pub dirty_numeric_cells: u64,
    pub dirty_date_cells: u64,
    pub dirty_error_cells: u64,
    pub reused_cached_shard: bool,
    pub error: Option<String>,
}

/// Complete Cleaning & Audit Report returned after ingestion finishes.
#[derive(Debug, Clone)]
pub struct CleaningReport {
    pub files_scanned: usize,
    pub sheets_processed: usize,
    pub total_rows: u64,
    pub total_dirty_cells: u64,
    pub reused_shards: usize,
    pub elapsed_secs: f64,
    pub output_path: PathBuf,
    pub output_bytes: u64,
    pub output_format: OutputFormat,
    pub sharded_parquet_dir: Option<PathBuf>,
    pub variance_notes: Vec<String>,
    pub sheets: Vec<SheetReport>,
}

impl CleaningReport {
    pub fn to_plain_text(&self) -> String {
        let mut out = String::new();
        out.push_str("=== RUSTD v2 CLEANING & AUDIT REPORT ===\n");
        out.push_str(&format!(
            "Files scanned: {} | Sheets processed: {} | Total rows: {} | Dirty cells: {} | Reused shards: {} | Elapsed: {:.2}s\n",
            self.files_scanned,
            self.sheets_processed,
            format_count(self.total_rows as i64),
            format_count(self.total_dirty_cells as i64),
            self.reused_shards,
            self.elapsed_secs
        ));
        out.push_str(&format!(
            "Saved Output ({:?}): {} ({})\n",
            self.output_format,
            self.output_path.display(),
            format_file_size(self.output_bytes)
        ));
        if let Some(dir) = &self.sharded_parquet_dir {
            out.push_str(&format!("Sharded Parquet Dir: {}\n", dir.display()));
        }
        if !self.variance_notes.is_empty() {
            out.push_str("\nRow Count Variances:\n");
            for note in &self.variance_notes {
                out.push_str(&format!("  - {note}\n"));
            }
        }
        out.push_str("\nPer-Sheet Details:\n");
        for s in &self.sheets {
            let unmapped = if s.unmapped_headers.is_empty() {
                "none".to_string()
            } else {
                s.unmapped_headers.join(", ")
            };
            let shard_tag = if s.reused_cached_shard {
                " [CACHED SHARD]"
            } else {
                ""
            };
            let err_suffix = s
                .error
                .as_ref()
                .map(|e| format!(" | ERROR: {e}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  - {} :: {}{} | header row {} | rows {} | skipped blanks {} | dirty (num={}, date={}, err={}) | unmapped: [{}]{}\n",
                s.source_file,
                s.sheet_name,
                shard_tag,
                s.header_row_1based,
                format_count(s.ingested_rows as i64),
                format_count(s.skipped_blank_rows as i64),
                s.dirty_numeric_cells,
                s.dirty_date_cells,
                s.dirty_error_cells,
                unmapped,
                err_suffix
            ));
        }
        out
    }
}

/// Formats byte counts cleanly for UI save-status badges.
pub fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Progress updates streamed to the UI during parallel ingestion.
#[derive(Debug, Clone)]
pub enum IngestProgress {
    Started {
        total_files: usize,
    },
    SheetDone {
        file: String,
        sheet: String,
        rows_so_far: u64,
        sheets_done: usize,
    },
    WritingOutput,
    Finished(CleaningReport),
    Failed(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ShardManifest {
    files: HashMap<String, ShardEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ShardEntry {
    file_size: u64,
    modified_secs: u64,
    shard_file: String,
    row_count: u64,
    sheets: Vec<SheetReport>,
}

/// Discovers `.xlsx` files recursively, skipping Excel lock/temp files (`~$*`).
pub fn discover_xlsx_files(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        bail!("Input folder does not exist: {}", dir.display());
    }
    let mut files: Vec<PathBuf> = WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .filter(|p| {
            let is_xlsx = p
                .extension()
                .and_then(|s| s.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("xlsx"))
                .unwrap_or(false);
            let is_temp = p
                .file_name()
                .and_then(|s| s.to_str())
                .map(|name| name.starts_with("~$"))
                .unwrap_or(false);
            is_xlsx && !is_temp
        })
        .collect();
    files.sort();
    Ok(files)
}

/// Executes parallel `.xlsx` cleaning into DuckDB, single Parquet, or sharded Parquet + view.
pub fn run_ingest<F>(config: IngestConfig, mut on_progress: F) -> Result<CleaningReport>
where
    F: FnMut(IngestProgress) + Send + 'static,
{
    let start = Instant::now();
    let files = discover_xlsx_files(&config.input_dir)?;
    if files.is_empty() {
        bail!("No .xlsx files found inside {}", config.input_dir.display());
    }

    if let Some(parent) = config.output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating parent dir {}", parent.display()))?;
        }
    }

    on_progress(IngestProgress::Started {
        total_files: files.len(),
    });

    let plan_map: HashMap<(String, String), SheetMappingPlan> = config
        .mapping_plans
        .unwrap_or_default()
        .into_iter()
        .map(|p| ((p.source_file.clone(), p.sheet_name.clone()), p))
        .collect();

    match config.output_format {
        OutputFormat::ShardedParquet => {
            let shard_dir = config
                .sharded_parquet_dir
                .unwrap_or_else(|| PathBuf::from("./gl_parquet_shards"));
            run_sharded_parquet_ingest(
                &files,
                &config.output_path,
                &shard_dir,
                config.incremental_skip_unchanged,
                &plan_map,
                start,
                on_progress,
            )
        }
        OutputFormat::SingleParquet => run_streamed_ingest(
            &files,
            &config.output_path,
            true,
            &plan_map,
            start,
            on_progress,
        ),
        OutputFormat::DuckDb => run_streamed_ingest(
            &files,
            &config.output_path,
            false,
            &plan_map,
            start,
            on_progress,
        ),
    }
}

fn run_streamed_ingest<F>(
    files: &[PathBuf],
    output_path: &Path,
    single_parquet: bool,
    plan_map: &HashMap<(String, String), SheetMappingPlan>,
    start: Instant,
    on_progress: F,
) -> Result<CleaningReport>
where
    F: FnMut(IngestProgress) + Send + 'static,
{
    let (chunk_tx, chunk_rx) = mpsc::sync_channel::<Vec<GlRow>>(16);
    let (prog_tx, prog_rx) = mpsc::channel::<IngestProgress>();
    let out_path = output_path.to_path_buf();
    let write_prog_tx = prog_tx.clone();

    let writer_handle = thread::spawn(move || -> Result<u64> {
        let conn = if single_parquet {
            Connection::open_in_memory().context("opening in-memory DuckDB for Parquet export")?
        } else {
            Connection::open(&out_path)
                .with_context(|| format!("opening DuckDB at {}", out_path.display()))?
        };
        create_gl_table(&conn)?;
        conn.execute_batch("BEGIN TRANSACTION;")
            .context("starting DuckDB write transaction")?;

        let mut next_row_id: i64 = 1;
        {
            let mut app = conn
                .appender("gl_entries")
                .context("creating DuckDB appender")?;
            while let Ok(batch) = chunk_rx.recv() {
                for mut row in batch {
                    row.row_id = next_row_id;
                    append_gl_row(&mut app, &row)?;
                    next_row_id += 1;
                }
            }
            app.flush().context("flushing DuckDB appender")?;
        }

        conn.execute_batch("COMMIT;")
            .context("committing DuckDB write transaction")?;

        if single_parquet {
            let _ = write_prog_tx.send(IngestProgress::WritingOutput);
            let escaped = out_path.to_string_lossy().replace('\'', "''");
            conn.execute_batch(&format!(
                "COPY gl_entries TO '{escaped}' (FORMAT PARQUET, COMPRESSION ZSTD);"
            ))
            .with_context(|| format!("writing single Parquet file {}", out_path.display()))?;
        }

        Ok((next_row_id - 1) as u64)
    });

    let progress_handle = spawn_progress_relay(prog_rx, on_progress);

    let mut sheet_reports: Vec<SheetReport> = files
        .par_iter()
        .flat_map(|file_path| {
            process_workbook_with_sink(file_path, plan_map, &prog_tx, |batch| {
                chunk_tx
                    .send(batch)
                    .map_err(|_| anyhow::anyhow!("Writer channel closed unexpectedly"))
            })
        })
        .collect();

    drop(chunk_tx);
    let written_rows = writer_handle
        .join()
        .map_err(|_| anyhow::anyhow!("DuckDB writer thread panicked"))??;
    drop(prog_tx);
    let _ = progress_handle.join();

    let fmt = if single_parquet {
        OutputFormat::SingleParquet
    } else {
        OutputFormat::DuckDb
    };
    finalize_report(
        files.len(),
        &mut sheet_reports,
        written_rows,
        0,
        start.elapsed().as_secs_f64(),
        output_path.to_path_buf(),
        fmt,
        None,
    )
}

fn run_sharded_parquet_ingest<F>(
    files: &[PathBuf],
    output_db: &Path,
    shard_dir: &Path,
    skip_unchanged: bool,
    plan_map: &HashMap<(String, String), SheetMappingPlan>,
    start: Instant,
    on_progress: F,
) -> Result<CleaningReport>
where
    F: FnMut(IngestProgress) + Send + 'static,
{
    std::fs::create_dir_all(shard_dir)
        .with_context(|| format!("creating sharded parquet directory {}", shard_dir.display()))?;

    let manifest_path = shard_dir.join("manifest.json");
    let prev_manifest: ShardManifest = if skip_unchanged && manifest_path.is_file() {
        std::fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    } else {
        ShardManifest::default()
    };

    let (prog_tx, prog_rx) = mpsc::channel::<IngestProgress>();
    let progress_handle = spawn_progress_relay(prog_rx, on_progress);

    struct ShardResult {
        key: String,
        entry: Option<ShardEntry>,
        shard_path: Option<PathBuf>,
        sheets: Vec<SheetReport>,
        reused: bool,
        rows: u64,
    }

    let results: Vec<Result<ShardResult>> = files
        .par_iter()
        .enumerate()
        .map(|(file_idx, file_path)| {
            let file_name = file_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown.xlsx")
                .to_string();
            let (file_size, modified_secs) = file_fingerprint(file_path);

            if skip_unchanged {
                if let Some(prev) = prev_manifest.files.get(&file_name) {
                    let cached_path = shard_dir.join(&prev.shard_file);
                    if prev.file_size == file_size
                        && prev.modified_secs == modified_secs
                        && cached_path.is_file()
                    {
                        let mut reused_sheets = prev.sheets.clone();
                        for s in &mut reused_sheets {
                            s.reused_cached_shard = true;
                            let _ = prog_tx.send(IngestProgress::SheetDone {
                                file: s.source_file.clone(),
                                sheet: s.sheet_name.clone(),
                                rows_so_far: s.ingested_rows,
                                sheets_done: 0,
                            });
                        }
                        return Ok(ShardResult {
                            key: file_name,
                            entry: Some(prev.clone()),
                            shard_path: Some(cached_path),
                            sheets: reused_sheets,
                            reused: true,
                            rows: prev.row_count,
                        });
                    }
                }
            }

            let safe_stem: String = file_name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            let shard_file = format!("shard_{file_idx:04}_{safe_stem}.parquet");
            let shard_path = shard_dir.join(&shard_file);

            let mem_conn =
                Connection::open_in_memory().context("opening in-memory DuckDB for shard")?;
            create_gl_table(&mem_conn)?;
            mem_conn.execute_batch("BEGIN TRANSACTION;")?;

            let mut local_row_id: i64 = (file_idx as i64 + 1) * SHARD_ID_STRIDE + 1;
            let mut file_rows: u64 = 0;

            let sheets = {
                let mut app = mem_conn
                    .appender("gl_entries")
                    .context("creating shard DuckDB appender")?;
                let reports =
                    process_workbook_with_sink(file_path, plan_map, &prog_tx, |batch| {
                        for mut row in batch {
                            row.row_id = local_row_id;
                            append_gl_row(&mut app, &row)?;
                            local_row_id += 1;
                            file_rows += 1;
                        }
                        Ok(())
                    });
                app.flush().context("flushing shard appender")?;
                reports
            };

            mem_conn.execute_batch("COMMIT;")?;

            let has_data = file_rows > 0;
            if has_data {
                let escaped = shard_path.to_string_lossy().replace('\'', "''");
                mem_conn
                    .execute_batch(&format!(
                        "COPY gl_entries TO '{escaped}' (FORMAT PARQUET, COMPRESSION ZSTD);"
                    ))
                    .with_context(|| format!("writing Parquet shard {}", shard_path.display()))?;
            }

            let entry = if has_data {
                Some(ShardEntry {
                    file_size,
                    modified_secs,
                    shard_file,
                    row_count: file_rows,
                    sheets: sheets.clone(),
                })
            } else {
                None
            };

            Ok(ShardResult {
                key: file_name,
                entry,
                shard_path: if has_data { Some(shard_path) } else { None },
                sheets,
                reused: false,
                rows: file_rows,
            })
        })
        .collect();

    let mut new_manifest = ShardManifest::default();
    let mut shard_paths = Vec::new();
    let mut sheet_reports = Vec::new();
    let mut total_rows = 0u64;
    let mut reused_shards = 0usize;

    for res in results {
        let sr = res?;
        total_rows += sr.rows;
        if sr.reused {
            reused_shards += 1;
        }
        if let Some(entry) = sr.entry {
            new_manifest.files.insert(sr.key, entry);
        }
        if let Some(p) = sr.shard_path {
            shard_paths.push(p);
        }
        sheet_reports.extend(sr.sheets);
    }

    if let Ok(json) = serde_json::to_string_pretty(&new_manifest) {
        let _ = std::fs::write(&manifest_path, json);
    }

    let _ = prog_tx.send(IngestProgress::WritingOutput);
    drop(prog_tx);
    let _ = progress_handle.join();

    let db_conn = Connection::open(output_db)
        .with_context(|| format!("opening DuckDB at {}", output_db.display()))?;
    drop_gl_entries_any(&db_conn)?;

    if shard_paths.is_empty() {
        create_gl_table(&db_conn)?;
    } else {
        let abs_list: Vec<String> = shard_paths
            .iter()
            .map(|p| {
                let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
                let raw = abs.to_string_lossy();
                let cleaned = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
                format!("'{}'", cleaned.replace('\'', "''"))
            })
            .collect();
        let sql = format!(
            "CREATE VIEW gl_entries AS SELECT * FROM read_parquet([{}], union_by_name=true);",
            abs_list.join(", ")
        );
        db_conn
            .execute_batch(&sql)
            .context("mounting sharded Parquet view gl_entries")?;
    }

    finalize_report(
        files.len(),
        &mut sheet_reports,
        total_rows,
        reused_shards,
        start.elapsed().as_secs_f64(),
        output_db.to_path_buf(),
        OutputFormat::ShardedParquet,
        Some(shard_dir.to_path_buf()),
    )
}

fn spawn_progress_relay<F>(
    prog_rx: mpsc::Receiver<IngestProgress>,
    mut on_progress: F,
) -> thread::JoinHandle<()>
where
    F: FnMut(IngestProgress) + Send + 'static,
{
    thread::spawn(move || {
        let mut total_rows = 0u64;
        let mut sheets_done = 0usize;
        while let Ok(msg) = prog_rx.recv() {
            let mapped = match msg {
                IngestProgress::SheetDone {
                    file,
                    sheet,
                    rows_so_far,
                    ..
                } => {
                    total_rows += rows_so_far;
                    sheets_done += 1;
                    IngestProgress::SheetDone {
                        file,
                        sheet,
                        rows_so_far: total_rows,
                        sheets_done,
                    }
                }
                other => other,
            };
            on_progress(mapped);
        }
    })
}

fn finalize_report(
    files_scanned: usize,
    sheet_reports: &mut Vec<SheetReport>,
    total_rows: u64,
    reused_shards: usize,
    elapsed_secs: f64,
    output_path: PathBuf,
    output_format: OutputFormat,
    sharded_parquet_dir: Option<PathBuf>,
) -> Result<CleaningReport> {
    sheet_reports.sort_by(|a, b| {
        a.source_file
            .cmp(&b.source_file)
            .then_with(|| a.sheet_name.cmp(&b.sheet_name))
    });

    let total_dirty_cells: u64 = sheet_reports
        .iter()
        .map(|s| s.dirty_numeric_cells + s.dirty_date_cells + s.dirty_error_cells)
        .sum();
    let variance_notes = compute_row_variances(sheet_reports);
    let output_bytes = std::fs::metadata(&output_path)
        .map(|m| m.len())
        .unwrap_or(0);

    Ok(CleaningReport {
        files_scanned,
        sheets_processed: sheet_reports.len(),
        total_rows,
        total_dirty_cells,
        reused_shards,
        elapsed_secs,
        output_path,
        output_bytes,
        output_format,
        sharded_parquet_dir,
        variance_notes,
        sheets: std::mem::take(sheet_reports),
    })
}

fn file_fingerprint(path: &Path) -> (u64, u64) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (size, mtime)
}

fn append_gl_row(app: &mut Appender<'_>, row: &GlRow) -> Result<()> {
    app.append_row(params![
        row.row_id,
        row.posting_date,
        row.journal_id,
        row.account_code,
        row.account_name,
        row.cost_center,
        row.currency,
        row.debit,
        row.credit,
        row.fx_rate,
        row.memo,
        row.source_file,
        row.sheet_name,
        row.row_num,
    ])
    .context("appending GL row to DuckDB")
}

fn process_workbook_with_sink<S>(
    file_path: &Path,
    plan_map: &HashMap<(String, String), SheetMappingPlan>,
    prog_tx: &mpsc::Sender<IngestProgress>,
    mut sink: S,
) -> Vec<SheetReport>
where
    S: FnMut(Vec<GlRow>) -> Result<()>,
{
    let file_name = file_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown.xlsx")
        .to_string();

    let mut wb = match open_workbook_auto(file_path) {
        Ok(w) => w,
        Err(e) => {
            return vec![SheetReport {
                source_file: file_name,
                sheet_name: "(workbook)".to_string(),
                header_row_1based: 0,
                ingested_rows: 0,
                skipped_blank_rows: 0,
                unmapped_headers: Vec::new(),
                dirty_numeric_cells: 0,
                dirty_date_cells: 0,
                dirty_error_cells: 0,
                reused_cached_shard: false,
                error: Some(format!("Failed to open workbook: {e}")),
            }];
        }
    };

    let sheet_names = wb.sheet_names().to_vec();
    let mut reports = Vec::with_capacity(sheet_names.len());

    for sheet_name in sheet_names {
        let range = match wb.worksheet_range(&sheet_name) {
            Ok(r) => r,
            Err(e) => {
                reports.push(SheetReport {
                    source_file: file_name.clone(),
                    sheet_name: sheet_name.clone(),
                    header_row_1based: 0,
                    ingested_rows: 0,
                    skipped_blank_rows: 0,
                    unmapped_headers: Vec::new(),
                    dirty_numeric_cells: 0,
                    dirty_date_cells: 0,
                    dirty_error_cells: 0,
                    reused_cached_shard: false,
                    error: Some(format!("Failed to read sheet: {e}")),
                });
                continue;
            }
        };

        if range.height() == 0 {
            reports.push(SheetReport {
                source_file: file_name.clone(),
                sheet_name,
                header_row_1based: 0,
                ingested_rows: 0,
                skipped_blank_rows: 0,
                unmapped_headers: Vec::new(),
                dirty_numeric_cells: 0,
                dirty_date_cells: 0,
                dirty_error_cells: 0,
                reused_cached_shard: false,
                error: None,
            });
            continue;
        }

        let range_start_row = range.start().map(|(r, _)| r as usize).unwrap_or(0);
        let (abs_header_row_idx, rel_header_row_idx, col_map, unmapped_headers) =
            if let Some(plan) = plan_map.get(&(file_name.clone(), sheet_name.clone())) {
                (
                    plan.header_row_idx,
                    plan.header_row_idx.saturating_sub(range_start_row),
                    plan.col_map.clone(),
                    plan.unmapped_headers.clone(),
                )
            } else {
                let det = detect_header_row(&range, 25);
                (
                    range_start_row + det.header_row_idx,
                    det.header_row_idx,
                    det.col_map,
                    det.unmapped_headers,
                )
            };

        let mut stats = RowCleanStats::default();
        let mut batch = Vec::with_capacity(CHUNK_SIZE.min(range.height()));
        let mut send_err: Option<String> = None;

        for (r_idx, row) in range.rows().enumerate().skip(rel_header_row_idx + 1) {
            if let Some(gl) = clean_row(
                row,
                &col_map,
                &file_name,
                &sheet_name,
                (range_start_row + r_idx + 1) as i64,
                &mut stats,
            ) {
                batch.push(gl);
                if batch.len() >= CHUNK_SIZE {
                    let to_send = std::mem::replace(&mut batch, Vec::with_capacity(CHUNK_SIZE));
                    if let Err(e) = sink(to_send) {
                        send_err = Some(e.to_string());
                        break;
                    }
                }
            }
        }

        if send_err.is_none() && !batch.is_empty() {
            if let Err(e) = sink(batch) {
                send_err = Some(e.to_string());
            }
        }

        let _ = prog_tx.send(IngestProgress::SheetDone {
            file: file_name.clone(),
            sheet: sheet_name.clone(),
            rows_so_far: stats.ingested_rows,
            sheets_done: 0,
        });

        reports.push(SheetReport {
            source_file: file_name.clone(),
            sheet_name,
            header_row_1based: abs_header_row_idx + 1,
            ingested_rows: stats.ingested_rows,
            skipped_blank_rows: stats.skipped_blank_rows,
            unmapped_headers,
            dirty_numeric_cells: stats.dirty_numeric_cells,
            dirty_date_cells: stats.dirty_date_cells,
            dirty_error_cells: stats.dirty_error_cells,
            reused_cached_shard: false,
            error: send_err,
        });
    }

    reports
}

/// Identifies row count mismatches across sheets for the audit report.
fn compute_row_variances(sheets: &[SheetReport]) -> Vec<String> {
    let valid: Vec<&SheetReport> = sheets.iter().filter(|s| s.error.is_none()).collect();
    if valid.len() <= 1 {
        return Vec::new();
    }

    let mut freq: HashMap<u64, usize> = HashMap::new();
    let mut min_rows = u64::MAX;
    let mut max_rows = 0u64;
    for s in &valid {
        *freq.entry(s.ingested_rows).or_insert(0) += 1;
        min_rows = min_rows.min(s.ingested_rows);
        max_rows = max_rows.max(s.ingested_rows);
    }

    if min_rows == max_rows {
        return Vec::new();
    }

    let modal_count = freq
        .into_iter()
        .max_by_key(|&(_, count)| count)
        .map(|(rows, _)| rows)
        .unwrap_or(max_rows);

    let mut notes = vec![format!(
        "Sheet row counts vary from {} to {} (most common: {}).",
        format_count(min_rows as i64),
        format_count(max_rows as i64),
        format_count(modal_count as i64),
    )];

    for s in valid {
        if s.ingested_rows != modal_count {
            let diff = s.ingested_rows as i64 - modal_count as i64;
            notes.push(format!(
                "{} :: {} has {} rows ({:+} vs mode {}).",
                s.source_file,
                s.sheet_name,
                format_count(s.ingested_rows as i64),
                diff,
                format_count(modal_count as i64)
            ));
        }
    }

    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        apply_cell_edits, export_filtered_csv, export_filtered_xlsx, is_writable_table,
        open_dataset_connection, query_distinct_values, query_range_stats, query_slice,
        query_summary, CellEdit, ColumnFilter, GridFilter, SortSpec,
    };
    use crate::grid_selection::CellRange;
    use crate::header_mapper::{build_ingestion_plans, scan_folder_headers, DEFAULT_SCAN_ROWS};
    use crate::sample_gen::generate_sample_dataset;
    use crate::schema::GridColumn;

    #[test]
    fn end_to_end_ingest_query_filters_paste_and_export() {
        let base = std::env::temp_dir().join(format!("rustd_e2e_v2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let xlsx_dir = base.join("xlsx");
        let db_path = base.join("gl.duckdb");
        let csv_path = base.join("out.csv");
        let out_xlsx = base.join("out.xlsx");

        generate_sample_dataset(&xlsx_dir, 20).expect("sample generation");

        let report = run_ingest(
            IngestConfig {
                input_dir: xlsx_dir,
                output_path: db_path.clone(),
                output_format: OutputFormat::DuckDb,
                sharded_parquet_dir: None,
                incremental_skip_unchanged: false,
                mapping_plans: None,
            },
            |_| {},
        )
        .expect("run_ingest");

        assert_eq!(report.files_scanned, 2);
        assert_eq!(report.sheets_processed, 3);
        assert_eq!(report.total_rows, 63);
        assert!(report.output_bytes > 0);
        assert!(report.total_dirty_cells > 0);
        assert!(!report.variance_notes.is_empty());

        let conn = open_dataset_connection(&db_path).expect("open db");
        assert!(is_writable_table(&conn));

        let all_stats = query_summary(&conn, &GridFilter::default()).expect("summary all");
        assert_eq!(all_stats.stats.row_count, 63);

        // Excel checklist column filter on Currency = ["GBP"]
        let mut gbp_filter = GridFilter::default();
        gbp_filter.columns.insert(
            GridColumn::Currency,
            ColumnFilter {
                selected_values: Some(vec!["GBP".into()]),
                include_blanks: false,
                ..Default::default()
            },
        );
        let gbp_stats = query_summary(&conn, &gbp_filter).expect("summary gbp");
        assert_eq!(gbp_stats.stats.row_count, 20);
        assert!((gbp_stats.stats.sum_credit - 20.0 * 890.0).abs() < 1e-6);

        // Distinct values for Currency with no filter
        let distinct_ccy =
            query_distinct_values(&conn, &GridFilter::default(), GridColumn::Currency, "", 50)
                .expect("distinct ccy");
        assert!(distinct_ccy.iter().any(|d| d.value.as_deref() == Some("GBP") && d.count == 20));

        let slice = query_slice(
            &conn,
            &gbp_filter,
            Some(SortSpec {
                col: GridColumn::JournalId,
                ascending: false,
            }),
            0,
            5,
        )
        .expect("query_slice");
        assert_eq!(slice.rows.len(), 5);
        assert_eq!(slice.rows[0].journal_id.as_deref(), Some("SAP-000020"));

        // Exact out-of-cache range stats across all 20 GBP rows (Credit col = 8)
        let rstats = query_range_stats(
            &conn,
            &gbp_filter,
            None,
            CellRange {
                r_min: 0,
                r_max: 19,
                c_min: 8,
                c_max: 8,
            },
        )
        .expect("range stats");
        assert_eq!(rstats.count, 20);
        assert_eq!(rstats.numeric_count, 20);
        assert!((rstats.sum - 20.0 * 890.0).abs() < 1e-6);

        // Ctrl+V paste edit + verify updated sum in DuckDB
        let target_id = slice.rows[0].row_id;
        let updated = apply_cell_edits(
            &conn,
            &[CellEdit {
                row_id: target_id,
                col: GridColumn::Credit,
                old_raw: "890".into(),
                new_raw: "1000.25".into(),
            }],
        )
        .expect("apply edit");
        assert_eq!(updated, 1);

        let gbp_after = query_summary(&conn, &gbp_filter).expect("summary after edit");
        assert!((gbp_after.stats.sum_credit - (19.0 * 890.0 + 1000.25)).abs() < 1e-6);

        let csv_rows =
            export_filtered_csv(&conn, &gbp_filter, None, &csv_path).expect("export csv");
        assert_eq!(csv_rows, 20);
        assert!(csv_path.exists());

        let (xlsx_rows, truncated) =
            export_filtered_xlsx(&conn, &gbp_filter, None, &out_xlsx).expect("export xlsx");
        assert_eq!(xlsx_rows, 20);
        assert!(!truncated);
        assert!(out_xlsx.exists());

        drop(conn);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn single_parquet_and_sharded_parquet_incremental() {
        let base = std::env::temp_dir().join(format!("rustd_pq_v2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let xlsx_dir = base.join("xlsx");
        let single_pq = base.join("single.parquet");
        let shard_dir = base.join("shards");
        let db_path = base.join("unified.duckdb");

        generate_sample_dataset(&xlsx_dir, 15).expect("sample generation");

        // 1. Single Parquet mode (Simple Mode Parquet option)
        let pq_report = run_ingest(
            IngestConfig {
                input_dir: xlsx_dir.clone(),
                output_path: single_pq.clone(),
                output_format: OutputFormat::SingleParquet,
                sharded_parquet_dir: None,
                incremental_skip_unchanged: false,
                mapping_plans: None,
            },
            |_| {},
        )
        .expect("single parquet ingest");
        assert_eq!(pq_report.total_rows, 48);
        assert!(pq_report.output_bytes > 0);
        let pq_conn = open_dataset_connection(&single_pq).expect("open single parquet");
        assert!(!is_writable_table(&pq_conn));
        let pq_summary = query_summary(&pq_conn, &GridFilter::default()).expect("pq summary");
        assert_eq!(pq_summary.stats.row_count, 48);
        drop(pq_conn);

        // 2. Sharded Parquet incremental mode (Advanced Mode)
        let scan = scan_folder_headers(&xlsx_dir, DEFAULT_SCAN_ROWS).expect("scan headers");
        let plans = build_ingestion_plans(&scan);

        let first = run_ingest(
            IngestConfig {
                input_dir: xlsx_dir.clone(),
                output_path: db_path.clone(),
                output_format: OutputFormat::ShardedParquet,
                sharded_parquet_dir: Some(shard_dir.clone()),
                incremental_skip_unchanged: true,
                mapping_plans: Some(plans.clone()),
            },
            |_| {},
        )
        .expect("first sharded ingest");
        assert_eq!(first.total_rows, 48);
        assert_eq!(first.reused_shards, 0);

        let second = run_ingest(
            IngestConfig {
                input_dir: xlsx_dir,
                output_path: db_path.clone(),
                output_format: OutputFormat::ShardedParquet,
                sharded_parquet_dir: Some(shard_dir),
                incremental_skip_unchanged: true,
                mapping_plans: Some(plans),
            },
            |_| {},
        )
        .expect("second incremental ingest");
        assert_eq!(second.total_rows, 48);
        assert_eq!(second.reused_shards, 2);

        let conn = open_dataset_connection(&db_path).expect("open unified view");
        let summary = query_summary(&conn, &GridFilter::default()).expect("summary view");
        assert_eq!(summary.stats.row_count, 48);

        drop(conn);
        let _ = std::fs::remove_dir_all(&base);
    }
}
