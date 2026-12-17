use anyhow::{bail, Context, Result};
use duckdb::{appender_params_from_iter, params, types::Value as DuckValue, Connection};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};
use zip::ZipArchive;

use crate::audit::{
    reconcile_sheet, AuditSchemaGroupSummary, CellSampleCheck, ImportAuditReport, SheetAuditRecord,
    SheetReconcileInput, ValidationStatus,
};
use crate::header_detect::{
    build_sheet_import_plan, compute_header_signature, discover_excel_files,
    scan_folder_structures, DetectedColumn, HeaderSelection, OptionalRoleSource, SheetImportPlan,
    DEFAULT_PREVIEW_ROWS,
};
use crate::mem_info::current_rss_bytes;
use crate::schema::{format_count, CanonicalCol, ColumnKind};
use crate::xlsx_stream::{
    index_to_excel_col, open_xlsx_context, scan_workbook_preview, stream_workbook_worksheet,
    CellType, DateSystem, MergedRegion, ParsedRow, StyleInfo, XlsxWorkbookContext,
};

static PARQUET_READY: Mutex<bool> = Mutex::new(false);

/// Pre-loads (or installs once) DuckDB's Parquet extension on a single thread so
/// parallel Rayon workers never race on `duckdb/extensions/...` autoload file moves.
pub fn ensure_parquet_extension_ready() -> Result<()> {
    let mut guard = PARQUET_READY.lock().unwrap_or_else(|e| e.into_inner());
    if *guard {
        return Ok(());
    }
    let conn = Connection::open_in_memory()
        .context("opening DuckDB connection to prepare parquet extension")?;
    if conn.execute_batch("LOAD parquet;").is_err() {
        conn.execute_batch("INSTALL parquet; LOAD parquet;")
            .context("installing and loading DuckDB parquet extension")?;
    }
    *guard = true;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputFormat {
    DuckDb,
    ShardedParquet,
}

impl OutputFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DuckDb => "duckdb",
            Self::ShardedParquet => "sharded_parquet",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParquetCompression {
    Zstd,
    Snappy,
    Uncompressed,
}

impl ParquetCompression {
    pub fn sql_name(self) -> &'static str {
        match self {
            Self::Zstd => "ZSTD",
            Self::Snappy => "SNAPPY",
            Self::Uncompressed => "UNCOMPRESSED",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Zstd => "ZSTD (Compact)",
            Self::Snappy => "Snappy (Fast)",
            Self::Uncompressed => "Uncompressed",
        }
    }
}

/// Tunable performance and bounded-memory settings (defaults tuned for 32 GB Windows 11 laptops).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformanceConfig {
    pub max_workers: usize,
    pub batch_size: usize,
    pub parquet_chunk_rows: usize,
    pub duckdb_memory_limit_mb: usize,
    pub compression: ParquetCompression,
    pub parquet_row_group_size: usize,
    pub use_parquet_staging_for_duckdb: bool,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self::default_for_32gb()
    }
}

impl PerformanceConfig {
    pub fn default_for_32gb() -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        Self {
            max_workers: cpus.clamp(2, 4),
            batch_size: 25_000,
            parquet_chunk_rows: 250_000,
            duckdb_memory_limit_mb: 4096,
            compression: ParquetCompression::Zstd,
            parquet_row_group_size: 122_880,
            use_parquet_staging_for_duckdb: true,
        }
    }
}

/// Configuration for a lossless import run.
#[derive(Debug, Clone)]
pub struct IngestConfig {
    pub input_dir: PathBuf,
    pub output_path: PathBuf,
    pub output_format: OutputFormat,
    pub sharded_parquet_dir: Option<PathBuf>,
    pub resume_from_checkpoints: bool,
    pub sheet_plans: Option<Vec<SheetImportPlan>>,
    pub perf: PerformanceConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportStage {
    ScanningWorkbooks,
    DetectingStructures,
    ReadingExcelData,
    WritingDataBatches,
    FinalizingStorage,
    ValidatingData,
    Completed,
    Cancelled,
    Failed,
}

impl ImportStage {
    pub fn step_number(self) -> usize {
        match self {
            Self::ScanningWorkbooks => 1,
            Self::DetectingStructures => 2,
            Self::ReadingExcelData => 3,
            Self::WritingDataBatches => 4,
            Self::FinalizingStorage => 5,
            Self::ValidatingData => 6,
            Self::Completed | Self::Cancelled | Self::Failed => 7,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ScanningWorkbooks => "1. Scanning workbooks",
            Self::DetectingStructures => "2. Detecting worksheet structures",
            Self::ReadingExcelData => "3. Reading Excel data",
            Self::WritingDataBatches => "4. Writing data batches",
            Self::FinalizingStorage => "5. Finalizing DuckDB/Parquet",
            Self::ValidatingData => "6. Validating imported data",
            Self::Completed => "7. Completed",
            Self::Cancelled => "Cancelled",
            Self::Failed => "Failed",
        }
    }
}

/// Detailed progress snapshot streamed cleanly to the UI / CLI.
#[derive(Debug, Clone)]
pub struct ProgressSnapshot {
    pub stage: ImportStage,
    pub total_workbooks: usize,
    pub completed_workbooks: usize,
    pub total_worksheets: usize,
    pub completed_worksheets: usize,
    pub current_workbook: String,
    pub current_worksheet: String,
    pub rows_processed: u64,
    pub estimated_total_rows: Option<u64>,
    pub rows_per_sec: f64,
    pub elapsed_secs: f64,
    pub eta_secs: Option<f64>,
    pub memory_rss_bytes: Option<u64>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ColumnStatSummary {
    dominant_num_fmt: Option<String>,
    non_empty_count: u64,
    numeric_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SheetCheckpoint {
    workbook_name: String,
    #[serde(default)]
    workbook_path: Option<String>,
    sheet_name: String,
    sheet_index: usize,
    file_size: u64,
    modified_secs: u64,
    header_signature: String,
    has_header_row: bool,
    header_start_row: Option<u64>,
    header_end_row: Option<u64>,
    data_start_row: u64,
    part_files: Vec<String>,
    formula_part_files: Vec<String>,
    reconcile_input: SheetReconcileInput,
    final_columns: Vec<DetectedColumn>,
    merged_cells: Vec<MergedRegion>,
    observed_rows: u64,
    data_rows: u64,
    #[serde(default)]
    col_stats: Vec<ColumnStatSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ShardedManifest {
    format_version: String,
    created_at_unix: u64,
    output_db: String,
    sheets: Vec<SheetAuditRecord>,
}

/// Formats byte counts cleanly for UI badges and audit logs.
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

pub fn duckdb_path_literal(path: &Path) -> String {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    let normalized = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        local.to_string()
    } else {
        raw.into_owned()
    };
    normalized.replace('\\', "/").replace('\'', "''")
}

struct AtomicProgressTracker {
    start: Instant,
    stage: Mutex<ImportStage>,
    current_workbook: Mutex<String>,
    current_worksheet: Mutex<String>,
    message: Mutex<String>,
    total_workbooks: AtomicUsize,
    completed_workbooks: AtomicUsize,
    total_worksheets: AtomicUsize,
    completed_worksheets: AtomicUsize,
    rows_processed: AtomicU64,
    peak_rss_bytes: AtomicU64,
    estimated_total_rows: Mutex<Option<u64>>,
}

impl AtomicProgressTracker {
    fn new(start: Instant) -> Self {
        Self {
            start,
            stage: Mutex::new(ImportStage::ScanningWorkbooks),
            current_workbook: Mutex::new(String::new()),
            current_worksheet: Mutex::new(String::new()),
            message: Mutex::new("Scanning workbooks...".to_string()),
            total_workbooks: AtomicUsize::new(0),
            completed_workbooks: AtomicUsize::new(0),
            total_worksheets: AtomicUsize::new(0),
            completed_worksheets: AtomicUsize::new(0),
            rows_processed: AtomicU64::new(0),
            peak_rss_bytes: AtomicU64::new(0),
            estimated_total_rows: Mutex::new(None),
        }
    }

    fn set_stage(&self, stage: ImportStage, msg: impl Into<String>) {
        *self.stage.lock().unwrap_or_else(|e| e.into_inner()) = stage;
        *self.message.lock().unwrap_or_else(|e| e.into_inner()) = msg.into();
    }

    fn set_current(&self, wb: &str, ws: &str) {
        *self
            .current_workbook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = wb.to_string();
        *self
            .current_worksheet
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = ws.to_string();
    }

    fn snapshot(&self) -> ProgressSnapshot {
        let elapsed = self.start.elapsed().as_secs_f64().max(0.001);
        let rows = self.rows_processed.load(Ordering::Relaxed);
        let rate = (rows as f64) / elapsed;
        let est_total = *self
            .estimated_total_rows
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let eta = match est_total {
            Some(total) if total > rows && rate > 1.0 => Some(((total - rows) as f64) / rate),
            _ => None,
        };
        let rss = current_rss_bytes();
        if let Some(r) = rss {
            self.peak_rss_bytes.fetch_max(r, Ordering::Relaxed);
        }
        ProgressSnapshot {
            stage: *self.stage.lock().unwrap_or_else(|e| e.into_inner()),
            total_workbooks: self.total_workbooks.load(Ordering::Relaxed),
            completed_workbooks: self.completed_workbooks.load(Ordering::Relaxed),
            total_worksheets: self.total_worksheets.load(Ordering::Relaxed),
            completed_worksheets: self.completed_worksheets.load(Ordering::Relaxed),
            current_workbook: self
                .current_workbook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            current_worksheet: self
                .current_worksheet
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            rows_processed: rows,
            estimated_total_rows: est_total,
            rows_per_sec: rate,
            elapsed_secs: elapsed,
            eta_secs: eta,
            memory_rss_bytes: rss,
            message: self
                .message
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }
}

/// Runs the full 7-stage lossless import, reconciliation, and atomic commit pipeline.
pub fn run_lossless_ingest<F>(
    config: IngestConfig,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<ImportAuditReport>
where
    F: FnMut(ProgressSnapshot) + Send + 'static,
{
    let start = Instant::now();
    let tracker = Arc::new(AtomicProgressTracker::new(start));

    let log_path = derive_log_path(&config.output_path);
    if let Some(parent) = config.output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating output directory {}", parent.display()))?;
        }
    }

    // Spawn throttled progress emitter (~100ms cadence)
    let stop_emitter = Arc::new(AtomicBool::new(false));
    let (prog_tx, prog_rx) = std::sync::mpsc::channel::<ProgressSnapshot>();
    let relay_handle = std::thread::spawn(move || {
        while let Ok(snap) = prog_rx.recv() {
            on_progress(snap);
        }
    });

    let ticker_stop = Arc::clone(&stop_emitter);
    let ticker_tracker = Arc::clone(&tracker);
    let ticker_tx = prog_tx.clone();
    let ticker_handle = std::thread::spawn(move || {
        while !ticker_stop.load(Ordering::Relaxed) {
            let _ = ticker_tx.send(ticker_tracker.snapshot());
            std::thread::sleep(Duration::from_millis(100));
        }
    });

    let res = execute_ingest_pipeline(&config, &cancel, &tracker, &prog_tx, &log_path);

    stop_emitter.store(true, Ordering::Relaxed);
    let _ = ticker_handle.join();
    if let Ok(ref report) = res {
        tracker.set_stage(
            if report.cancelled {
                ImportStage::Cancelled
            } else {
                ImportStage::Completed
            },
            format!(
                "{}: {} rows across {} sheets ({:.2}s)",
                report.overall_status.as_str(),
                format_count(report.total_rows as i64),
                report.total_sheets,
                report.elapsed_secs
            ),
        );
        let _ = prog_tx.send(tracker.snapshot());
    } else if let Err(ref err) = res {
        tracker.set_stage(
            if cancel.load(Ordering::Relaxed) {
                ImportStage::Cancelled
            } else {
                ImportStage::Failed
            },
            format!("{err:#}"),
        );
        let _ = prog_tx.send(tracker.snapshot());
    }
    drop(prog_tx);
    let _ = relay_handle.join();

    res
}

fn execute_ingest_pipeline(
    config: &IngestConfig,
    cancel: &Arc<AtomicBool>,
    tracker: &Arc<AtomicProgressTracker>,
    prog_tx: &std::sync::mpsc::Sender<ProgressSnapshot>,
    log_path: &Path,
) -> Result<ImportAuditReport> {
    let mut diag_log = Vec::<String>::new();
    diag_log.push(format!(
        "Start lossless import | input={} | output={} | format={:?}",
        config.input_dir.display(),
        config.output_path.display(),
        config.output_format
    ));

    // Stage 1: ScanningWorkbooks
    tracker.set_stage(
        ImportStage::ScanningWorkbooks,
        "Discovering Excel workbooks...",
    );
    let _ = prog_tx.send(tracker.snapshot());
    let files = discover_excel_files(&config.input_dir)?;
    if files.is_empty() {
        bail!(
            "No Excel files (.xlsx/.xlsm/.xls/.xlsb/.ods) found inside {}",
            config.input_dir.display()
        );
    }
    tracker
        .total_workbooks
        .store(files.len(), Ordering::Relaxed);
    diag_log.push(format!("Discovered {} workbook(s)", files.len()));

    if cancel.load(Ordering::Relaxed) {
        write_diag_log(log_path, &diag_log);
        bail!("Import cancelled by user");
    }

    // Stage 2: DetectingStructures
    tracker.set_stage(
        ImportStage::DetectingStructures,
        "Detecting worksheet structures and headers...",
    );
    let _ = prog_tx.send(tracker.snapshot());

    let plans: Vec<SheetImportPlan> = if let Some(user_plans) = &config.sheet_plans {
        user_plans.clone()
    } else {
        let scan = scan_folder_structures(
            &config.input_dir,
            DEFAULT_PREVIEW_ROWS,
            config.perf.max_workers,
            cancel,
            |done, total, wb| {
                tracker.set_current(wb, "");
                tracker.set_stage(
                    ImportStage::DetectingStructures,
                    format!("Scanned structure {done}/{total}: {wb}"),
                );
            },
        )?;
        scan.sheets
    };

    if plans.is_empty() {
        bail!("No worksheets discovered across input workbooks");
    }
    tracker
        .total_worksheets
        .store(plans.len(), Ordering::Relaxed);
    let est_rows = if plans
        .iter()
        .all(|p| p.error.is_none() && p.declared_rows.is_some())
    {
        Some(plans.iter().filter_map(|p| p.declared_rows).sum())
    } else {
        None
    };
    *tracker
        .estimated_total_rows
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = est_rows;

    // Assign deterministic workbook_id & sheet_id grouped by workbook_path
    let mut wb_order: Vec<PathBuf> = Vec::new();
    let mut wb_plans: HashMap<PathBuf, Vec<(i64, SheetImportPlan)>> = HashMap::new();
    for (idx, p) in plans.into_iter().enumerate() {
        let sheet_id = (idx as i64) + 1;
        if !wb_plans.contains_key(&p.workbook_path) {
            wb_order.push(p.workbook_path.clone());
        }
        wb_plans
            .entry(p.workbook_path.clone())
            .or_default()
            .push((sheet_id, p));
    }
    tracker
        .total_workbooks
        .store(wb_order.len(), Ordering::Relaxed);

    // Prepare storage root (temporary staging dir for DuckDb mode, or persistent shard dir for ShardedParquet)
    let temp_stage_dir = if config.output_format == OutputFormat::DuckDb
        && config.perf.use_parquet_staging_for_duckdb
    {
        let parent = config
            .output_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stage = parent.join(format!(
            ".rustd_stage_{}_{}",
            std::process::id(),
            unix_now_secs()
        ));
        std::fs::create_dir_all(&stage)?;
        Some(stage)
    } else {
        None
    };
    let _temp_stage_guard = TempStageGuard(temp_stage_dir.clone());

    let shard_root = match config.output_format {
        OutputFormat::ShardedParquet => {
            let dir = config
                .sharded_parquet_dir
                .clone()
                .unwrap_or_else(|| default_sharded_dir_for(&config.output_path));
            std::fs::create_dir_all(dir.join("sheets"))?;
            dir
        }
        OutputFormat::DuckDb => temp_stage_dir.clone().unwrap_or_else(|| PathBuf::from(".")),
    };

    let tmp_db_path = temp_db_path_for(&config.output_path);
    let _ = remove_duckdb_pair(&tmp_db_path);

    let pipeline_res = if config.output_format == OutputFormat::DuckDb
        && !config.perf.use_parquet_staging_for_duckdb
    {
        run_direct_duckdb_ingest(
            config,
            &wb_order,
            &wb_plans,
            &tmp_db_path,
            cancel,
            tracker,
            prog_tx,
            &mut diag_log,
        )
    } else {
        run_parquet_chunked_ingest(
            config,
            &wb_order,
            &wb_plans,
            &shard_root,
            &tmp_db_path,
            cancel,
            tracker,
            prog_tx,
            &mut diag_log,
        )
    };

    // Clean up temporary staging dir in DuckDb mode regardless of outcome
    drop(_temp_stage_guard);

    let (report, _) = match pipeline_res {
        Ok(ok) => ok,
        Err(err) => {
            let _ = remove_duckdb_pair(&tmp_db_path);
            diag_log.push(format!("ERROR: {err:#}"));
            write_diag_log(log_path, &diag_log);
            return Err(err);
        }
    };

    // Atomically move temp DuckDB database into `config.output_path`
    if let Err(err) = replace_duckdb_file(&tmp_db_path, &config.output_path) {
        let _ = remove_duckdb_pair(&tmp_db_path);
        diag_log.push(format!("ERROR: {err:#}"));
        write_diag_log(log_path, &diag_log);
        return Err(err);
    }
    let final_bytes = compute_output_bytes(config, &shard_root);

    let mut final_report = report;
    final_report.output_path = config.output_path.clone();
    final_report.output_bytes = final_bytes;
    final_report.log_path = log_path.to_path_buf();

    if config.output_format == OutputFormat::ShardedParquet {
        write_sharded_manifest(&shard_root, &config.output_path, &final_report.sheets);
    }

    diag_log.push(final_report.to_plain_text());
    write_diag_log(log_path, &diag_log);

    Ok(final_report)
}

struct WorkbookWorkerOutput {
    workbook_id: i64,
    workbook_name: String,
    workbook_path: PathBuf,
    file_size: u64,
    modified_secs: u64,
    date_system: DateSystem,
    styles: Vec<StyleInfo>,
    sheets: Vec<SheetChunkResult>,
}

struct SheetChunkResult {
    sheet_id: i64,
    workbook_id: i64,
    plan: SheetImportPlan,
    final_columns: Vec<DetectedColumn>,
    merged_cells: Vec<MergedRegion>,
    part_files: Vec<PathBuf>,
    formula_part_files: Vec<PathBuf>,
    reconcile_input: SheetReconcileInput,
    observed_rows: u64,
    data_rows: u64,
    col_stats: Vec<ColumnStatSummary>,
}

#[allow(clippy::too_many_arguments)]
fn run_parquet_chunked_ingest(
    config: &IngestConfig,
    wb_order: &[PathBuf],
    wb_plans: &HashMap<PathBuf, Vec<(i64, SheetImportPlan)>>,
    shard_root: &Path,
    tmp_db_path: &Path,
    cancel: &Arc<AtomicBool>,
    tracker: &Arc<AtomicProgressTracker>,
    prog_tx: &std::sync::mpsc::Sender<ProgressSnapshot>,
    diag_log: &mut Vec<String>,
) -> Result<(ImportAuditReport, ())> {
    ensure_parquet_extension_ready()?;

    tracker.set_stage(
        ImportStage::ReadingExcelData,
        "Streaming Excel worksheets into bounded Parquet chunks...",
    );
    let _ = prog_tx.send(tracker.snapshot());

    let workers = config
        .perf
        .max_workers
        .clamp(1, 8)
        .min(wb_order.len().max(1));
    let pool = if workers > 1 {
        rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .ok()
    } else {
        None
    };

    type WorkbookSheetPlan = (i64, PathBuf, Vec<(i64, SheetImportPlan)>);
    let wb_items: Vec<WorkbookSheetPlan> = wb_order
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let wb_id = (i as i64) + 1;
            let list = wb_plans.get(p).cloned().unwrap_or_default();
            (wb_id, p.clone(), list)
        })
        .collect();

    let resume_enabled =
        config.output_format == OutputFormat::ShardedParquet && config.resume_from_checkpoints;
    let shard_sheets_dir = shard_root.join("sheets");
    let _ = std::fs::create_dir_all(&shard_sheets_dir);

    if config.output_format == OutputFormat::ShardedParquet && !resume_enabled {
        let valid_dir_names: BTreeSet<String> = wb_items
            .iter()
            .flat_map(|(_, _, list)| list.iter().map(|(sid, _)| format!("sheet_{sid:06}")))
            .collect();
        if let Ok(entries) = std::fs::read_dir(&shard_sheets_dir) {
            for e in entries.flatten() {
                if let Some(name) = e.file_name().to_str() {
                    if name.starts_with("sheet_") && !valid_dir_names.contains(name) {
                        let _ = std::fs::remove_dir_all(e.path());
                    }
                }
            }
        }
    }

    let wb_outputs: Vec<Result<WorkbookWorkerOutput>> = match pool {
        Some(pool) => pool.install(|| {
            wb_items
                .par_iter()
                .map(|(wb_id, wb_path, sheet_list)| {
                    process_workbook_to_parquet_chunks(
                        *wb_id,
                        wb_path,
                        sheet_list,
                        &shard_sheets_dir,
                        resume_enabled,
                        &config.perf,
                        cancel,
                        tracker,
                    )
                })
                .collect()
        }),
        None => wb_items
            .iter()
            .map(|(wb_id, wb_path, sheet_list)| {
                process_workbook_to_parquet_chunks(
                    *wb_id,
                    wb_path,
                    sheet_list,
                    &shard_sheets_dir,
                    resume_enabled,
                    &config.perf,
                    cancel,
                    tracker,
                )
            })
            .collect(),
    };

    if cancel.load(Ordering::Relaxed) {
        bail!("Import cancelled by user");
    }

    let mut collected_wbs = Vec::with_capacity(wb_outputs.len());
    for res in wb_outputs {
        collected_wbs.push(res?);
    }
    collected_wbs.sort_by_key(|w| w.workbook_id);

    // Stage 5: FinalizingStorage
    tracker.set_stage(
        ImportStage::FinalizingStorage,
        "Building DuckDB catalog, raw tables, and views...",
    );
    let _ = prog_tx.send(tracker.snapshot());

    let conn = Connection::open(tmp_db_path)
        .with_context(|| format!("creating staging DuckDB {}", tmp_db_path.display()))?;
    configure_duckdb_conn(&conn, &config.perf)?;
    create_catalog_tables(&conn)?;

    conn.execute(
        "INSERT INTO _rustd_meta VALUES ('format_version', '3'), ('import_status', 'IN_PROGRESS'), ('output_format', ?), ('created_at_unix', ?)",
        params![config.output_format.as_str(), unix_now_secs().to_string()],
    )?;
    if config.output_format == OutputFormat::ShardedParquet {
        conn.execute(
            "INSERT OR REPLACE INTO _rustd_meta VALUES ('sharded_parquet_dir', ?)",
            params![shard_root.display().to_string()],
        )?;
    }

    let mut all_sheets_meta: Vec<(SheetChunkResult, String)> = Vec::new();
    for wb in &collected_wbs {
        conn.execute(
            "INSERT INTO _rustd_workbooks VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                wb.workbook_id,
                wb.workbook_name,
                wb.workbook_path.display().to_string(),
                wb.file_size as i64,
                wb.modified_secs as i64,
                wb.date_system.as_str(),
                wb.sheets.len() as i64,
            ],
        )?;

        if !wb.styles.is_empty() {
            let mut app = conn.appender("_rustd_styles")?;
            for st in &wb.styles {
                app.append_row(params![
                    wb.workbook_id,
                    st.style_idx as i64,
                    st.num_fmt_id as i64,
                    st.format_code,
                    st.is_date,
                ])?;
            }
            app.flush()?;
        }
    }

    for wb in collected_wbs {
        for mut sh in wb.sheets {
            if cancel.load(Ordering::Relaxed) {
                bail!("Import cancelled by user");
            }
            let raw_name = format!("raw_sheet_{:06}", sh.sheet_id);
            let data_view_name = format!("v_sheet_{:06}", sh.sheet_id);
            let mut parquet_glob: Option<String> = None;

            if sh.reconcile_input.import_error.is_none() {
                if sh.part_files.is_empty() {
                    create_empty_raw_sheet_table(&conn, &raw_name, &sh.final_columns)?;
                } else {
                    let file_list_sql = sh
                        .part_files
                        .iter()
                        .map(|p| format!("'{}'", duckdb_path_literal(p)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    if config.output_format == OutputFormat::ShardedParquet {
                        parquet_glob = Some(format!("[{file_list_sql}]"));
                        conn.execute_batch(&format!(
                            "CREATE VIEW \"{raw_name}\" AS SELECT * FROM read_parquet([{file_list_sql}], union_by_name=true);"
                        ))
                        .with_context(|| format!("mounting Parquet view {raw_name}"))?;
                    } else {
                        conn.execute_batch(&format!(
                            "CREATE TABLE \"{raw_name}\" AS SELECT * FROM read_parquet([{file_list_sql}], union_by_name=true) ORDER BY _row_id;"
                        ))
                        .with_context(|| format!("loading staged Parquet into {raw_name}"))?;
                    }
                }

                if !sh.formula_part_files.is_empty() {
                    let f_list_sql = sh
                        .formula_part_files
                        .iter()
                        .map(|p| format!("'{}'", duckdb_path_literal(p)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    conn.execute_batch(&format!(
                        "INSERT INTO _rustd_formulas \
                         SELECT {}::BIGINT AS sheet_id, excel_row, col_pos, formula_expr, formula_kind, cached_value, cached_type \
                         FROM read_parquet([{f_list_sql}]);",
                        sh.sheet_id
                    ))
                    .context("loading staged formulas")?;
                }

                if !sh.merged_cells.is_empty() {
                    let mut mapp = conn.appender("_rustd_merged_cells")?;
                    for m in &sh.merged_cells {
                        mapp.append_row(params![
                            sh.sheet_id,
                            m.start_row as i64,
                            m.start_col as i64,
                            m.end_row as i64,
                            m.end_col as i64,
                            m.ref_str,
                        ])?;
                    }
                    mapp.flush()?;
                }

                conn.execute_batch(&format!(
                    "CREATE VIEW \"{data_view_name}\" AS SELECT * FROM \"{raw_name}\" WHERE _row_kind = 'data';"
                ))?;
            } else {
                create_empty_raw_sheet_table(&conn, &raw_name, &sh.final_columns)?;
                conn.execute_batch(&format!(
                    "CREATE VIEW \"{data_view_name}\" AS SELECT * FROM \"{raw_name}\" WHERE _row_kind = 'data';"
                ))?;
            }

            // Recompute final signature after any dynamic column widening
            sh.plan.header_signature = compute_header_signature(
                sh.plan.header_selection.has_header_row,
                &sh.final_columns,
            );

            let gl_view_name = create_optional_gl_view_if_mapped(
                &conn,
                sh.sheet_id,
                &data_view_name,
                &sh.final_columns,
            )?;

            insert_sheet_and_column_metadata(
                &conn,
                &sh,
                &raw_name,
                &data_view_name,
                gl_view_name.as_deref(),
                parquet_glob.as_deref(),
            )?;

            all_sheets_meta.push((sh, raw_name));
        }
    }

    // Create optional combined views ONLY for sheets with identical ordered header sequences
    let schema_groups = create_combined_schema_views(&conn, &all_sheets_meta)?;

    // Stage 6: ValidatingData
    tracker.set_stage(
        ImportStage::ValidatingData,
        "Running source-to-import completeness reconciliation...",
    );
    let _ = prog_tx.send(tracker.snapshot());

    let mut audit_records = Vec::with_capacity(all_sheets_meta.len());
    for (sh, _) in &all_sheets_meta {
        let rec = reconcile_sheet(&conn, &sh.reconcile_input)?;
        persist_audit_record(&conn, &rec)?;
        conn.execute(
            "UPDATE _rustd_sheets SET validation_status = ? WHERE sheet_id = ?",
            params![rec.validation_status.as_str(), rec.sheet_id],
        )?;
        if let Some(ref err) = rec.import_error {
            diag_log.push(format!(
                "FAIL {} :: {}: {}",
                rec.workbook_name, rec.sheet_name, err
            ));
        }
        audit_records.push(rec);
    }
    audit_records.sort_by_key(|r| r.sheet_id);

    audit_records.sort_by_key(|r| r.sheet_id);

    let peak_rss = {
        let p = tracker.peak_rss_bytes.load(Ordering::Relaxed);
        let cur = current_rss_bytes().unwrap_or(0);
        let m = p.max(cur);
        if m > 0 {
            Some(m)
        } else {
            None
        }
    };
    let report = build_final_audit_report(
        config,
        tracker.start.elapsed().as_secs_f64(),
        audit_records,
        schema_groups,
        false,
        None,
        peak_rss,
    );

    let meta_status = match report.overall_status {
        ValidationStatus::Pass => "COMPLETE",
        ValidationStatus::Warning => "COMPLETE_WITH_WARNINGS",
        ValidationStatus::Fail => "COMPLETE_WITH_ERRORS",
    };
    conn.execute(
        "INSERT OR REPLACE INTO _rustd_meta VALUES ('import_status', ?)",
        params![meta_status],
    )?;
    conn.execute_batch("CHECKPOINT;")?;
    drop(conn);

    Ok((report, ()))
}

#[allow(clippy::too_many_arguments)]
fn process_workbook_to_parquet_chunks(
    workbook_id: i64,
    wb_path: &Path,
    sheet_list: &[(i64, SheetImportPlan)],
    shard_sheets_dir: &Path,
    resume_enabled: bool,
    perf: &PerformanceConfig,
    cancel: &Arc<AtomicBool>,
    tracker: &Arc<AtomicProgressTracker>,
) -> Result<WorkbookWorkerOutput> {
    let wb_name = wb_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown.xlsx")
        .to_string();
    let (file_size, modified_secs) = file_fingerprint(wb_path);

    let mut open_error: Option<String> = None;
    let mut ooxml_zip: Option<ZipArchive<BufReader<File>>> = None;
    let mut ooxml_ctx: Option<XlsxWorkbookContext> = None;

    let is_ooxml = wb_path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "xlsx" | "xlsm"));

    if is_ooxml {
        match open_xlsx_context(wb_path) {
            Ok((zip, ctx)) => {
                ooxml_zip = Some(zip);
                ooxml_ctx = Some(ctx);
            }
            Err(e) => {
                open_error = Some(format!("{e:#}"));
            }
        }
    }

    let date_system = ooxml_ctx
        .as_ref()
        .map(|c| c.date_system)
        .unwrap_or_else(|| {
            sheet_list
                .first()
                .map(|(_, p)| p.date_system)
                .unwrap_or(DateSystem::Date1900)
        });
    let styles = ooxml_ctx
        .as_ref()
        .map(|c| c.styles.clone())
        .unwrap_or_default();

    let mut out_sheets = Vec::with_capacity(sheet_list.len());

    for (sheet_id, plan) in sheet_list {
        if cancel.load(Ordering::Relaxed) {
            bail!("Import cancelled by user");
        }
        tracker.set_current(&wb_name, &plan.sheet_name);

        let sheet_dir = shard_sheets_dir.join(format!("sheet_{sheet_id:06}"));
        std::fs::create_dir_all(&sheet_dir)?;
        let ckpt_path = sheet_dir.join(".checkpoint.json");

        // Check if valid atomic checkpoint exists for safe resume
        if resume_enabled && ckpt_path.is_file() {
            if let Some(resumed) = try_resume_checkpoint(
                &ckpt_path,
                &sheet_dir,
                *sheet_id,
                workbook_id,
                plan,
                file_size,
                modified_secs,
            ) {
                tracker
                    .rows_processed
                    .fetch_add(resumed.observed_rows, Ordering::Relaxed);
                tracker.completed_worksheets.fetch_add(1, Ordering::Relaxed);
                out_sheets.push(resumed);
                continue;
            }
        }

        // Clean any leftover partial `.tmp` or old parts before writing fresh chunks
        clean_sheet_dir_files(&sheet_dir);

        if let Some(ref err_msg) = open_error.clone().or_else(|| plan.error.clone()) {
            let rec_in = SheetReconcileInput {
                sheet_id: *sheet_id,
                workbook_name: wb_name.clone(),
                workbook_path: Some(wb_path.to_path_buf()),
                sheet_name: plan.sheet_name.clone(),
                sheet_index: plan.sheet_index,
                raw_table_name: format!("raw_sheet_{sheet_id:06}"),
                declared_dimension: plan.declared_dimension.clone(),
                observed_dimension: None,
                original_row_count: 0,
                data_row_count: 0,
                original_col_count: plan.columns.len(),
                original_non_empty_cells: 0,
                original_string_cells: 0,
                original_number_cells: 0,
                original_date_cells: 0,
                original_bool_cells: 0,
                original_error_cells: 0,
                original_formula_cells: 0,
                col_internal_ids: Vec::new(),
                sample_checks: Vec::new(),
                unsupported_features: plan.unsupported_features.clone(),
                conversion_warnings: Vec::new(),
                import_error: Some(err_msg.clone()),
                reused_cached_shard: false,
            };
            tracker.completed_worksheets.fetch_add(1, Ordering::Relaxed);
            out_sheets.push(SheetChunkResult {
                sheet_id: *sheet_id,
                workbook_id,
                plan: plan.clone(),
                final_columns: plan.columns.clone(),
                merged_cells: Vec::new(),
                part_files: Vec::new(),
                formula_part_files: Vec::new(),
                reconcile_input: rec_in,
                observed_rows: 0,
                data_rows: 0,
                col_stats: Vec::new(),
            });
            continue;
        }

        let sh_res = stream_sheet_into_parquet_chunks(
            *sheet_id,
            workbook_id,
            wb_path,
            &wb_name,
            plan,
            ooxml_zip.as_mut(),
            ooxml_ctx.as_ref(),
            &styles,
            &sheet_dir,
            perf,
            cancel,
            tracker,
        );

        match sh_res {
            Ok(res) => {
                // Save atomic checkpoint in ShardedParquet mode for safe resume
                if resume_enabled {
                    let ckpt = SheetCheckpoint {
                        workbook_name: wb_name.clone(),
                        workbook_path: Some(wb_path.display().to_string()),
                        sheet_name: plan.sheet_name.clone(),
                        sheet_index: plan.sheet_index,
                        file_size,
                        modified_secs,
                        header_signature: plan.header_signature.clone(),
                        has_header_row: plan.header_selection.has_header_row,
                        header_start_row: plan.header_selection.header_start_row,
                        header_end_row: plan.header_selection.header_end_row,
                        data_start_row: plan.header_selection.data_start_row,
                        part_files: res
                            .part_files
                            .iter()
                            .filter_map(|p| {
                                p.file_name().and_then(|s| s.to_str()).map(str::to_string)
                            })
                            .collect(),
                        formula_part_files: res
                            .formula_part_files
                            .iter()
                            .filter_map(|p| {
                                p.file_name().and_then(|s| s.to_str()).map(str::to_string)
                            })
                            .collect(),
                        reconcile_input: res.reconcile_input.clone(),
                        final_columns: res.final_columns.clone(),
                        merged_cells: res.merged_cells.clone(),
                        observed_rows: res.observed_rows,
                        data_rows: res.data_rows,
                        col_stats: res.col_stats.clone(),
                    };
                    if let Ok(json) = serde_json::to_string(&ckpt) {
                        let tmp_c = sheet_dir.join(".checkpoint.json.tmp");
                        if std::fs::write(&tmp_c, json).is_ok() {
                            let _ = std::fs::rename(&tmp_c, &ckpt_path);
                        }
                    }
                }
                tracker.completed_worksheets.fetch_add(1, Ordering::Relaxed);
                out_sheets.push(res);
            }
            Err(e) => {
                if cancel.load(Ordering::Relaxed) {
                    clean_sheet_dir_files(&sheet_dir);
                    return Err(e);
                }
                clean_sheet_dir_files(&sheet_dir);
                let err_str = format!("{e:#}");
                let rec_in = SheetReconcileInput {
                    sheet_id: *sheet_id,
                    workbook_name: wb_name.clone(),
                    workbook_path: Some(wb_path.to_path_buf()),
                    sheet_name: plan.sheet_name.clone(),
                    sheet_index: plan.sheet_index,
                    raw_table_name: format!("raw_sheet_{sheet_id:06}"),
                    declared_dimension: plan.declared_dimension.clone(),
                    observed_dimension: None,
                    original_row_count: 0,
                    data_row_count: 0,
                    original_col_count: plan.columns.len(),
                    original_non_empty_cells: 0,
                    original_string_cells: 0,
                    original_number_cells: 0,
                    original_date_cells: 0,
                    original_bool_cells: 0,
                    original_error_cells: 0,
                    original_formula_cells: 0,
                    col_internal_ids: Vec::new(),
                    sample_checks: Vec::new(),
                    unsupported_features: plan.unsupported_features.clone(),
                    conversion_warnings: Vec::new(),
                    import_error: Some(err_str),
                    reused_cached_shard: false,
                };
                tracker.completed_worksheets.fetch_add(1, Ordering::Relaxed);
                out_sheets.push(SheetChunkResult {
                    sheet_id: *sheet_id,
                    workbook_id,
                    plan: plan.clone(),
                    final_columns: plan.columns.clone(),
                    merged_cells: Vec::new(),
                    part_files: Vec::new(),
                    formula_part_files: Vec::new(),
                    reconcile_input: rec_in,
                    observed_rows: 0,
                    data_rows: 0,
                    col_stats: Vec::new(),
                });
            }
        }
    }

    tracker.completed_workbooks.fetch_add(1, Ordering::Relaxed);
    Ok(WorkbookWorkerOutput {
        workbook_id,
        workbook_name: wb_name,
        workbook_path: wb_path.to_path_buf(),
        file_size,
        modified_secs,
        date_system,
        styles,
        sheets: out_sheets,
    })
}

fn try_resume_checkpoint(
    ckpt_path: &Path,
    sheet_dir: &Path,
    sheet_id: i64,
    workbook_id: i64,
    plan: &SheetImportPlan,
    file_size: u64,
    modified_secs: u64,
) -> Option<SheetChunkResult> {
    let raw = std::fs::read_to_string(ckpt_path).ok()?;
    let mut ckpt: SheetCheckpoint = serde_json::from_str(&raw).ok()?;
    if ckpt.workbook_name != plan.workbook_name
        || ckpt.sheet_name != plan.sheet_name
        || ckpt.sheet_index != plan.sheet_index
        || ckpt
            .workbook_path
            .as_deref()
            .is_some_and(|p| Path::new(p) != plan.workbook_path)
        || ckpt.file_size != file_size
        || ckpt.modified_secs != modified_secs
        || ckpt.header_signature != plan.header_signature
        || ckpt.has_header_row != plan.header_selection.has_header_row
        || ckpt.header_start_row != plan.header_selection.header_start_row
        || ckpt.header_end_row != plan.header_selection.header_end_row
        || ckpt.data_start_row != plan.header_selection.data_start_row
    {
        return None;
    }

    let mut part_files = Vec::with_capacity(ckpt.part_files.len());
    for f in &ckpt.part_files {
        let p = sheet_dir.join(f);
        if !p.is_file() {
            return None;
        }
        part_files.push(p);
    }
    let mut formula_part_files = Vec::with_capacity(ckpt.formula_part_files.len());
    for f in &ckpt.formula_part_files {
        let p = sheet_dir.join(f);
        if !p.is_file() {
            return None;
        }
        formula_part_files.push(p);
    }

    ckpt.reconcile_input.sheet_id = sheet_id;
    ckpt.reconcile_input.raw_table_name = format!("raw_sheet_{sheet_id:06}");
    ckpt.reconcile_input.reused_cached_shard = true;

    Some(SheetChunkResult {
        sheet_id,
        workbook_id,
        plan: plan.clone(),
        final_columns: ckpt.final_columns,
        merged_cells: ckpt.merged_cells,
        part_files,
        formula_part_files,
        reconcile_input: ckpt.reconcile_input,
        observed_rows: ckpt.observed_rows,
        data_rows: ckpt.data_rows,
        col_stats: ckpt.col_stats,
    })
}

struct ChunkWriterState {
    conn: Connection,
    current_width: usize,
    rows_in_chunk: usize,
    formulas_in_chunk: usize,
    chunk_idx: usize,
}

impl ChunkWriterState {
    fn open_new(chunk_idx: usize, width: usize, mem_limit_mb: usize) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(&format!(
            "SET threads = 1; SET memory_limit = '{}MB';",
            mem_limit_mb.max(256)
        ))?;
        create_chunk_tables(&conn, width)?;
        Ok(Self {
            conn,
            current_width: width,
            rows_in_chunk: 0,
            formulas_in_chunk: 0,
            chunk_idx,
        })
    }

    fn flush_to_parquet(
        self,
        sheet_dir: &Path,
        perf: &PerformanceConfig,
        part_files: &mut Vec<PathBuf>,
        formula_part_files: &mut Vec<PathBuf>,
    ) -> Result<()> {
        if self.rows_in_chunk > 0 {
            let final_p = sheet_dir.join(format!("part_{:04}.parquet", self.chunk_idx));
            let tmp_p = sheet_dir.join(format!("part_{:04}.parquet.tmp", self.chunk_idx));
            let escaped = duckdb_path_literal(&tmp_p);
            self.conn.execute_batch(&format!(
                "COPY chunk_rows TO '{escaped}' (FORMAT PARQUET, COMPRESSION {}, ROW_GROUP_SIZE {});",
                perf.compression.sql_name(),
                perf.parquet_row_group_size.max(10_000)
            ))?;
            std::fs::rename(&tmp_p, &final_p)?;
            part_files.push(final_p);
        }
        if self.formulas_in_chunk > 0 {
            let final_f = sheet_dir.join(format!("formulas_part_{:04}.parquet", self.chunk_idx));
            let tmp_f = sheet_dir.join(format!("formulas_part_{:04}.parquet.tmp", self.chunk_idx));
            let escaped = duckdb_path_literal(&tmp_f);
            self.conn.execute_batch(&format!(
                "COPY chunk_formulas TO '{escaped}' (FORMAT PARQUET, COMPRESSION {});",
                perf.compression.sql_name()
            ))?;
            std::fs::rename(&tmp_f, &final_f)?;
            formula_part_files.push(final_f);
        }
        Ok(())
    }
}

fn create_chunk_tables(conn: &Connection, width: usize) -> Result<()> {
    let mut cols_sql = String::from(
        "_row_id BIGINT NOT NULL, _excel_row BIGINT NOT NULL, _row_kind VARCHAR NOT NULL, _is_blank_row BOOLEAN NOT NULL, _cell_types VARCHAR NOT NULL",
    );
    for i in 0..width {
        cols_sql.push_str(&format!(", \"col_{:04}\" VARCHAR", i + 1));
    }
    conn.execute_batch(&format!(
        "CREATE TABLE chunk_rows ({cols_sql}); \
         CREATE TABLE chunk_formulas (sheet_id BIGINT, excel_row BIGINT, col_pos BIGINT, formula_expr VARCHAR, formula_kind VARCHAR, cached_value VARCHAR, cached_type VARCHAR);"
    ))?;
    Ok(())
}

/// Keeps deterministic bounded sample checks (all cells if small, or first 500 + stride + last 500).
struct SampleCollector {
    head: Vec<CellSampleCheck>,
    tail: std::collections::VecDeque<CellSampleCheck>,
    stride_samples: Vec<CellSampleCheck>,
    seen: u64,
}

impl SampleCollector {
    fn new() -> Self {
        Self {
            head: Vec::with_capacity(500),
            tail: std::collections::VecDeque::with_capacity(500),
            stride_samples: Vec::with_capacity(500),
            seen: 0,
        }
    }

    fn record(&mut self, check: CellSampleCheck) {
        self.seen += 1;
        if self.head.len() < 500 {
            self.head.push(check);
            return;
        }
        if self.seen.is_multiple_of(500) && self.stride_samples.len() < 1000 {
            self.stride_samples.push(check.clone());
        }
        if self.tail.len() == 500 {
            self.tail.pop_front();
        }
        self.tail.push_back(check);
    }

    fn finish(mut self) -> Vec<CellSampleCheck> {
        let mut seen_coords = HashMap::<(u64, usize), ()>::new();
        let mut out =
            Vec::with_capacity(self.head.len() + self.stride_samples.len() + self.tail.len());
        for c in self
            .head
            .drain(..)
            .chain(self.stride_samples.drain(..))
            .chain(self.tail.drain(..))
        {
            if seen_coords.insert((c.excel_row, c.col_pos), ()).is_none() {
                out.push(c);
            }
        }
        out
    }
}

#[derive(Default, Clone)]
struct ColAccumulator {
    non_empty: u64,
    num: u64,
    date: u64,
    bool_cnt: u64,
    text: u64,
    style_freq: HashMap<u32, u64>,
}

#[allow(clippy::too_many_arguments)]
fn stream_sheet_into_parquet_chunks(
    sheet_id: i64,
    workbook_id: i64,
    wb_path: &Path,
    wb_name: &str,
    plan: &SheetImportPlan,
    ooxml_zip: Option<&mut ZipArchive<BufReader<File>>>,
    ooxml_ctx: Option<&XlsxWorkbookContext>,
    styles: &[StyleInfo],
    sheet_dir: &Path,
    perf: &PerformanceConfig,
    cancel: &Arc<AtomicBool>,
    tracker: &Arc<AtomicProgressTracker>,
) -> Result<SheetChunkResult> {
    let mut final_cols = plan.columns.clone();
    let initial_width = final_cols.len();
    let mut col_accs = vec![ColAccumulator::default(); initial_width];

    let chunk_mem_mb = (perf.duckdb_memory_limit_mb / perf.max_workers.max(1)).max(256);
    let mut state = ChunkWriterState::open_new(0, initial_width, chunk_mem_mb)?;
    let mut part_files = Vec::new();
    let mut formula_part_files = Vec::new();

    let mut next_row_id: i64 = 1;
    let mut data_rows: u64 = 0;
    let mut samples = SampleCollector::new();
    let mut row_vals_buf: Vec<DuckValue> = Vec::with_capacity(5 + initial_width);
    let mut cell_types_buf = String::with_capacity(initial_width.max(16));
    let batch_cap = perf.batch_size.clamp(512, 16_384);
    let mut mini_batch: Vec<ParsedRow> = Vec::with_capacity(batch_cap);
    let mut streamed_batch_rows: u64 = 0;

    let stream_stats = stream_workbook_worksheet(
        wb_path,
        ooxml_zip,
        ooxml_ctx,
        &plan.sheet_name,
        cancel,
        |parsed_row: ParsedRow| {
            mini_batch.push(parsed_row);
            streamed_batch_rows += 1;
            if streamed_batch_rows.is_multiple_of(1024) {
                tracker.rows_processed.fetch_add(1024, Ordering::Relaxed);
            }
            if mini_batch.len() >= batch_cap {
                flush_chunk_mini_batch(
                    sheet_id,
                    plan,
                    sheet_dir,
                    perf,
                    chunk_mem_mb,
                    &mut state,
                    &mut final_cols,
                    &mut col_accs,
                    &mut mini_batch,
                    &mut next_row_id,
                    &mut data_rows,
                    &mut samples,
                    &mut row_vals_buf,
                    &mut cell_types_buf,
                    &mut part_files,
                    &mut formula_part_files,
                )?;
            }
            Ok(true)
        },
    )?;

    let rem_rows = streamed_batch_rows % 1024;
    if rem_rows > 0 {
        tracker
            .rows_processed
            .fetch_add(rem_rows, Ordering::Relaxed);
    }

    if !mini_batch.is_empty() {
        flush_chunk_mini_batch(
            sheet_id,
            plan,
            sheet_dir,
            perf,
            chunk_mem_mb,
            &mut state,
            &mut final_cols,
            &mut col_accs,
            &mut mini_batch,
            &mut next_row_id,
            &mut data_rows,
            &mut samples,
            &mut row_vals_buf,
            &mut cell_types_buf,
            &mut part_files,
            &mut formula_part_files,
        )?;
    }

    state.flush_to_parquet(sheet_dir, perf, &mut part_files, &mut formula_part_files)?;

    // Update final per-column full-sheet stats & inferred kinds
    let col_stats = build_column_stats_and_kinds(&mut final_cols, &col_accs, styles);

    let observed_dim = match (
        stream_stats.observed_min_row,
        stream_stats.observed_max_row,
        stream_stats.observed_max_col_1based,
    ) {
        (Some(r1), Some(r2), max_c) if max_c > 0 => {
            Some(format!("A{r1}:{}{r2}", index_to_excel_col(max_c - 1)))
        }
        (Some(r1), Some(r2), _) => Some(format!("A{r1}:A{r2}")),
        _ => None,
    };

    let mut all_unsupported: BTreeSet<String> = plan.unsupported_features.iter().cloned().collect();
    for u in stream_stats.unsupported_features {
        all_unsupported.insert(u);
    }

    let col_ids: Vec<String> = final_cols.iter().map(|c| c.internal_id.clone()).collect();
    let reconcile_input = SheetReconcileInput {
        sheet_id,
        workbook_name: wb_name.to_string(),
        workbook_path: Some(wb_path.to_path_buf()),
        sheet_name: plan.sheet_name.clone(),
        sheet_index: plan.sheet_index,
        raw_table_name: format!("raw_sheet_{sheet_id:06}"),
        declared_dimension: stream_stats
            .declared_dimension
            .or_else(|| plan.declared_dimension.clone()),
        observed_dimension: observed_dim,
        original_row_count: stream_stats.total_rows_emitted,
        data_row_count: data_rows,
        original_col_count: final_cols.len(),
        original_non_empty_cells: stream_stats.non_empty_cell_count,
        original_string_cells: stream_stats.string_cells,
        original_number_cells: stream_stats.number_cells,
        original_date_cells: stream_stats.date_cells,
        original_bool_cells: stream_stats.bool_cells,
        original_error_cells: stream_stats.error_cells,
        original_formula_cells: stream_stats.formula_cells,
        col_internal_ids: col_ids,
        sample_checks: samples.finish(),
        unsupported_features: all_unsupported.into_iter().collect(),
        conversion_warnings: stream_stats.conversion_warnings,
        import_error: None,
        reused_cached_shard: false,
    };

    Ok(SheetChunkResult {
        sheet_id,
        workbook_id,
        plan: plan.clone(),
        final_columns: final_cols,
        merged_cells: stream_stats.merged_cells,
        part_files,
        formula_part_files,
        reconcile_input,
        observed_rows: stream_stats.total_rows_emitted,
        data_rows,
        col_stats,
    })
}

#[allow(clippy::too_many_arguments)]
fn flush_chunk_mini_batch(
    sheet_id: i64,
    plan: &SheetImportPlan,
    sheet_dir: &Path,
    perf: &PerformanceConfig,
    chunk_mem_mb: usize,
    state: &mut ChunkWriterState,
    final_cols: &mut Vec<DetectedColumn>,
    col_accs: &mut Vec<ColAccumulator>,
    mini_batch: &mut Vec<ParsedRow>,
    next_row_id: &mut i64,
    data_rows: &mut u64,
    samples: &mut SampleCollector,
    row_vals_buf: &mut Vec<DuckValue>,
    cell_types_buf: &mut String,
    part_files: &mut Vec<PathBuf>,
    formula_part_files: &mut Vec<PathBuf>,
) -> Result<()> {
    if mini_batch.is_empty() {
        return Ok(());
    }

    let max_col_in_batch = mini_batch
        .iter()
        .flat_map(|r| r.cells.iter().map(|c| c.col_pos + 1))
        .max()
        .unwrap_or(0);
    if max_col_in_batch > state.current_width {
        for c in state.current_width..max_col_in_batch {
            let col_name = format!("col_{:04}", c + 1);
            state.conn.execute_batch(&format!(
                "ALTER TABLE chunk_rows ADD COLUMN \"{col_name}\" VARCHAR;"
            ))?;
            if c >= final_cols.len() {
                final_cols.push(DetectedColumn {
                    col_pos: c,
                    excel_letter: index_to_excel_col(c),
                    internal_id: col_name,
                    original_header: None,
                    display_header: if plan.header_selection.has_header_row {
                        "[Blank]".to_string()
                    } else {
                        index_to_excel_col(c)
                    },
                    multi_header_parts: Vec::new(),
                    is_blank_header: true,
                    is_duplicate_header: false,
                    duplicate_occurrence: 0,
                    sample_values: Vec::new(),
                    inferred_kind: ColumnKind::Empty,
                    optional_gl_role: None,
                    optional_role_source: OptionalRoleSource::None,
                });
            }
            if col_accs.len() <= c {
                col_accs.resize_with(c + 1, ColAccumulator::default);
            }
        }
        state.current_width = max_col_in_batch;
    }

    let width = state.current_width;
    let mut type_chars = vec![b'.'; width];
    {
        let mut app_rows = state.conn.appender("chunk_rows")?;
        let mut app_formulas: Option<duckdb::Appender<'_>> = None;

        for parsed_row in mini_batch.drain(..) {
            let row_kind = classify_row_kind(parsed_row.excel_row, &plan.header_selection);
            if row_kind == "data" {
                *data_rows += 1;
            }

            row_vals_buf.clear();
            row_vals_buf.resize(5 + width, DuckValue::Null);
            row_vals_buf[0] = DuckValue::BigInt(*next_row_id);
            row_vals_buf[1] = DuckValue::BigInt(parsed_row.excel_row as i64);
            row_vals_buf[2] = DuckValue::Text(row_kind.to_string());
            row_vals_buf[3] = DuckValue::Boolean(parsed_row.is_blank);

            type_chars.fill(b'.');
            for cell in &parsed_row.cells {
                let cp = cell.col_pos;
                let has_f = cell.formula.is_some();
                if cp < width {
                    type_chars[cp] = cell.cell_type.to_code(has_f) as u8;
                    if let Some(ref val) = cell.value {
                        row_vals_buf[5 + cp] = DuckValue::Text(val.clone());
                    }
                }
                if cell.value.is_some() && cp < col_accs.len() {
                    let acc = &mut col_accs[cp];
                    acc.non_empty += 1;
                    match cell.cell_type {
                        CellType::Number => acc.num += 1,
                        CellType::Date => acc.date += 1,
                        CellType::Bool => acc.bool_cnt += 1,
                        CellType::String | CellType::Error => acc.text += 1,
                        CellType::Empty => {}
                    }
                    if let Some(st_idx) = cell.style_idx {
                        if acc.style_freq.len() < 16 || acc.style_freq.contains_key(&st_idx) {
                            *acc.style_freq.entry(st_idx).or_insert(0) += 1;
                        }
                    }
                }

                if let Some(ref f) = cell.formula {
                    let af = match app_formulas {
                        Some(ref mut af) => af,
                        None => app_formulas.insert(state.conn.appender("chunk_formulas")?),
                    };
                    let ct_code = cell.cell_type.to_code(true).to_string();
                    af.append_row(params![
                        sheet_id,
                        parsed_row.excel_row as i64,
                        cp as i64,
                        f.expr,
                        f.kind,
                        cell.value,
                        ct_code,
                    ])?;
                    state.formulas_in_chunk += 1;
                }

                if cell.value.is_some() || cell.formula.is_some() {
                    samples.record(CellSampleCheck {
                        excel_row: parsed_row.excel_row,
                        col_pos: cp,
                        expected_value: cell.value.clone(),
                        expected_type_char: cell.cell_type.to_code(has_f),
                        expected_formula: cell.formula.as_ref().map(|f| f.expr.clone()),
                    });
                }
            }

            cell_types_buf.clear();
            cell_types_buf.push_str(std::str::from_utf8(&type_chars).unwrap_or(""));
            row_vals_buf[4] = DuckValue::Text(cell_types_buf.clone());
            app_rows.append_row(appender_params_from_iter(row_vals_buf.iter()))?;
            state.rows_in_chunk += 1;
            *next_row_id += 1;
        }

        app_rows.flush()?;
        if let Some(mut af) = app_formulas {
            af.flush()?;
        }
    }

    if state.rows_in_chunk >= perf.parquet_chunk_rows {
        let prev_idx = state.chunk_idx;
        let width_now = final_cols.len();
        let finished = std::mem::replace(
            state,
            ChunkWriterState::open_new(prev_idx + 1, width_now, chunk_mem_mb)?,
        );
        finished.flush_to_parquet(sheet_dir, perf, part_files, formula_part_files)?;
    }

    Ok(())
}

/// Alternative direct single-writer DuckDB ingestion mode (used for benchmarking vs Parquet staging).
#[allow(clippy::too_many_arguments)]
fn run_direct_duckdb_ingest(
    config: &IngestConfig,
    wb_order: &[PathBuf],
    wb_plans: &HashMap<PathBuf, Vec<(i64, SheetImportPlan)>>,
    tmp_db_path: &Path,
    cancel: &Arc<AtomicBool>,
    tracker: &Arc<AtomicProgressTracker>,
    prog_tx: &std::sync::mpsc::Sender<ProgressSnapshot>,
    diag_log: &mut Vec<String>,
) -> Result<(ImportAuditReport, ())> {
    tracker.set_stage(
        ImportStage::WritingDataBatches,
        "Streaming Excel worksheets directly into DuckDB...",
    );
    let _ = prog_tx.send(tracker.snapshot());

    let conn = Connection::open(tmp_db_path)?;
    configure_duckdb_conn(&conn, &config.perf)?;
    create_catalog_tables(&conn)?;
    conn.execute(
        "INSERT INTO _rustd_meta VALUES ('format_version', '3'), ('import_status', 'IN_PROGRESS'), ('output_format', 'duckdb'), ('created_at_unix', ?)",
        params![unix_now_secs().to_string()],
    )?;

    let mut all_sheets_meta: Vec<(SheetChunkResult, String)> = Vec::new();

    for (idx, wb_path) in wb_order.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            bail!("Import cancelled by user");
        }
        let wb_id = (idx as i64) + 1;
        let wb_name = wb_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown.xlsx")
            .to_string();
        let (file_size, modified_secs) = file_fingerprint(wb_path);
        let sheet_list = wb_plans.get(wb_path).cloned().unwrap_or_default();

        let is_ooxml = wb_path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "xlsx" | "xlsm"));

        let mut open_error: Option<String> = None;
        let mut ooxml_zip = None;
        let mut ooxml_ctx = None;
        if is_ooxml {
            match open_xlsx_context(wb_path) {
                Ok((z, c)) => {
                    ooxml_zip = Some(z);
                    ooxml_ctx = Some(c);
                }
                Err(e) => open_error = Some(format!("{e:#}")),
            }
        }
        let date_system = ooxml_ctx
            .as_ref()
            .map(|c| c.date_system)
            .unwrap_or(DateSystem::Date1900);
        let styles = ooxml_ctx
            .as_ref()
            .map(|c| c.styles.clone())
            .unwrap_or_default();

        conn.execute(
            "INSERT INTO _rustd_workbooks VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                wb_id,
                wb_name,
                wb_path.display().to_string(),
                file_size as i64,
                modified_secs as i64,
                date_system.as_str(),
                sheet_list.len() as i64,
            ],
        )?;

        if !styles.is_empty() {
            let mut sapp = conn.appender("_rustd_styles")?;
            for st in &styles {
                sapp.append_row(params![
                    wb_id,
                    st.style_idx as i64,
                    st.num_fmt_id as i64,
                    st.format_code,
                    st.is_date,
                ])?;
            }
            sapp.flush()?;
        }

        for (sheet_id, mut plan) in sheet_list {
            if cancel.load(Ordering::Relaxed) {
                bail!("Import cancelled by user");
            }
            tracker.set_current(&wb_name, &plan.sheet_name);

            let raw_name = format!("raw_sheet_{sheet_id:06}");
            let data_view_name = format!("v_sheet_{sheet_id:06}");
            let mut final_cols = plan.columns.clone();
            create_empty_raw_sheet_table(&conn, &raw_name, &final_cols)?;

            if let Some(ref err_msg) = open_error.clone().or_else(|| plan.error.clone()) {
                conn.execute_batch(&format!(
                    "CREATE VIEW \"{data_view_name}\" AS SELECT * FROM \"{raw_name}\" WHERE _row_kind = 'data';"
                ))?;
                let rec_in = SheetReconcileInput {
                    sheet_id,
                    workbook_name: wb_name.clone(),
                    workbook_path: Some(wb_path.to_path_buf()),
                    sheet_name: plan.sheet_name.clone(),
                    sheet_index: plan.sheet_index,
                    raw_table_name: raw_name.clone(),
                    declared_dimension: plan.declared_dimension.clone(),
                    observed_dimension: None,
                    original_row_count: 0,
                    data_row_count: 0,
                    original_col_count: final_cols.len(),
                    original_non_empty_cells: 0,
                    original_string_cells: 0,
                    original_number_cells: 0,
                    original_date_cells: 0,
                    original_bool_cells: 0,
                    original_error_cells: 0,
                    original_formula_cells: 0,
                    col_internal_ids: Vec::new(),
                    sample_checks: Vec::new(),
                    unsupported_features: plan.unsupported_features.clone(),
                    conversion_warnings: Vec::new(),
                    import_error: Some(err_msg.clone()),
                    reused_cached_shard: false,
                };
                let sh = SheetChunkResult {
                    sheet_id,
                    workbook_id: wb_id,
                    plan,
                    final_columns: final_cols,
                    merged_cells: Vec::new(),
                    part_files: Vec::new(),
                    formula_part_files: Vec::new(),
                    reconcile_input: rec_in,
                    observed_rows: 0,
                    data_rows: 0,
                    col_stats: Vec::new(),
                };
                insert_sheet_and_column_metadata(
                    &conn,
                    &sh,
                    &raw_name,
                    &data_view_name,
                    None,
                    None,
                )?;
                all_sheets_meta.push((sh, raw_name));
                tracker.completed_worksheets.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            conn.execute_batch("BEGIN TRANSACTION;")?;
            let mut current_width = final_cols.len();
            let mut col_accs = vec![ColAccumulator::default(); current_width];
            let mut next_row_id: i64 = 1;
            let mut data_rows: u64 = 0;
            let mut samples = SampleCollector::new();
            let mut row_vals_buf: Vec<DuckValue> = Vec::with_capacity(5 + current_width);
            let mut cell_types_buf = String::with_capacity(current_width.max(16));
            let batch_cap = config.perf.batch_size.clamp(512, 16_384);
            let mut mini_batch: Vec<ParsedRow> = Vec::with_capacity(batch_cap);
            let mut streamed_batch_rows: u64 = 0;

            let stream_res = stream_workbook_worksheet(
                wb_path,
                ooxml_zip.as_mut(),
                ooxml_ctx.as_ref(),
                &plan.sheet_name,
                cancel,
                |parsed_row| {
                    mini_batch.push(parsed_row);
                    streamed_batch_rows += 1;
                    if streamed_batch_rows.is_multiple_of(1024) {
                        tracker.rows_processed.fetch_add(1024, Ordering::Relaxed);
                    }
                    if mini_batch.len() >= batch_cap {
                        flush_direct_mini_batch(
                            &conn,
                            sheet_id,
                            &raw_name,
                            &plan.header_selection,
                            &mut mini_batch,
                            &mut current_width,
                            &mut final_cols,
                            &mut col_accs,
                            &mut next_row_id,
                            &mut data_rows,
                            &mut samples,
                            &mut row_vals_buf,
                            &mut cell_types_buf,
                        )?;
                    }
                    Ok(true)
                },
            );

            let rem = streamed_batch_rows % 1024;
            if rem > 0 {
                tracker.rows_processed.fetch_add(rem, Ordering::Relaxed);
            }

            let final_res = match stream_res {
                Ok(st) => {
                    if !mini_batch.is_empty() {
                        flush_direct_mini_batch(
                            &conn,
                            sheet_id,
                            &raw_name,
                            &plan.header_selection,
                            &mut mini_batch,
                            &mut current_width,
                            &mut final_cols,
                            &mut col_accs,
                            &mut next_row_id,
                            &mut data_rows,
                            &mut samples,
                            &mut row_vals_buf,
                            &mut cell_types_buf,
                        )?;
                    }
                    Ok(st)
                }
                Err(e) => Err(e),
            };

            match final_res {
                Ok(st) => {
                    if !st.merged_cells.is_empty() {
                        let mut mapp = conn.appender("_rustd_merged_cells")?;
                        for m in &st.merged_cells {
                            mapp.append_row(params![
                                sheet_id,
                                m.start_row as i64,
                                m.start_col as i64,
                                m.end_row as i64,
                                m.end_col as i64,
                                m.ref_str,
                            ])?;
                        }
                        mapp.flush()?;
                    }
                    conn.execute_batch("COMMIT;")?;
                    conn.execute_batch(&format!(
                        "CREATE VIEW \"{data_view_name}\" AS SELECT * FROM \"{raw_name}\" WHERE _row_kind = 'data';"
                    ))?;
                    let col_stats =
                        build_column_stats_and_kinds(&mut final_cols, &col_accs, &styles);
                    let observed_dim = match (
                        st.observed_min_row,
                        st.observed_max_row,
                        st.observed_max_col_1based,
                    ) {
                        (Some(r1), Some(r2), max_c) if max_c > 0 => {
                            Some(format!("A{r1}:{}{r2}", index_to_excel_col(max_c - 1)))
                        }
                        (Some(r1), Some(r2), _) => Some(format!("A{r1}:A{r2}")),
                        _ => None,
                    };
                    plan.header_signature =
                        compute_header_signature(plan.header_selection.has_header_row, &final_cols);
                    let gl_view_name = create_optional_gl_view_if_mapped(
                        &conn,
                        sheet_id,
                        &data_view_name,
                        &final_cols,
                    )?;
                    let col_ids: Vec<String> =
                        final_cols.iter().map(|c| c.internal_id.clone()).collect();
                    let mut all_unsup: BTreeSet<String> =
                        plan.unsupported_features.iter().cloned().collect();
                    for u in st.unsupported_features {
                        all_unsup.insert(u);
                    }
                    let rec_in = SheetReconcileInput {
                        sheet_id,
                        workbook_name: wb_name.clone(),
                        workbook_path: Some(wb_path.to_path_buf()),
                        sheet_name: plan.sheet_name.clone(),
                        sheet_index: plan.sheet_index,
                        raw_table_name: raw_name.clone(),
                        declared_dimension: st
                            .declared_dimension
                            .or_else(|| plan.declared_dimension.clone()),
                        observed_dimension: observed_dim,
                        original_row_count: st.total_rows_emitted,
                        data_row_count: data_rows,
                        original_col_count: final_cols.len(),
                        original_non_empty_cells: st.non_empty_cell_count,
                        original_string_cells: st.string_cells,
                        original_number_cells: st.number_cells,
                        original_date_cells: st.date_cells,
                        original_bool_cells: st.bool_cells,
                        original_error_cells: st.error_cells,
                        original_formula_cells: st.formula_cells,
                        col_internal_ids: col_ids,
                        sample_checks: samples.finish(),
                        unsupported_features: all_unsup.into_iter().collect(),
                        conversion_warnings: st.conversion_warnings,
                        import_error: None,
                        reused_cached_shard: false,
                    };
                    let sh = SheetChunkResult {
                        sheet_id,
                        workbook_id: wb_id,
                        plan,
                        final_columns: final_cols,
                        merged_cells: st.merged_cells,
                        part_files: Vec::new(),
                        formula_part_files: Vec::new(),
                        reconcile_input: rec_in,
                        observed_rows: st.total_rows_emitted,
                        data_rows,
                        col_stats,
                    };
                    insert_sheet_and_column_metadata(
                        &conn,
                        &sh,
                        &raw_name,
                        &data_view_name,
                        gl_view_name.as_deref(),
                        None,
                    )?;
                    all_sheets_meta.push((sh, raw_name));
                }
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    if cancel.load(Ordering::Relaxed) {
                        return Err(e);
                    }
                    conn.execute_batch(&format!(
                        "CREATE VIEW \"{data_view_name}\" AS SELECT * FROM \"{raw_name}\" WHERE _row_kind = 'data';"
                    ))?;
                    let rec_in = SheetReconcileInput {
                        sheet_id,
                        workbook_name: wb_name.clone(),
                        workbook_path: Some(wb_path.to_path_buf()),
                        sheet_name: plan.sheet_name.clone(),
                        sheet_index: plan.sheet_index,
                        raw_table_name: raw_name.clone(),
                        declared_dimension: plan.declared_dimension.clone(),
                        observed_dimension: None,
                        original_row_count: 0,
                        data_row_count: 0,
                        original_col_count: final_cols.len(),
                        original_non_empty_cells: 0,
                        original_string_cells: 0,
                        original_number_cells: 0,
                        original_date_cells: 0,
                        original_bool_cells: 0,
                        original_error_cells: 0,
                        original_formula_cells: 0,
                        col_internal_ids: Vec::new(),
                        sample_checks: Vec::new(),
                        unsupported_features: plan.unsupported_features.clone(),
                        conversion_warnings: Vec::new(),
                        import_error: Some(format!("{e:#}")),
                        reused_cached_shard: false,
                    };
                    let sh = SheetChunkResult {
                        sheet_id,
                        workbook_id: wb_id,
                        plan,
                        final_columns: final_cols,
                        merged_cells: Vec::new(),
                        part_files: Vec::new(),
                        formula_part_files: Vec::new(),
                        reconcile_input: rec_in,
                        observed_rows: 0,
                        data_rows: 0,
                        col_stats: Vec::new(),
                    };
                    insert_sheet_and_column_metadata(
                        &conn,
                        &sh,
                        &raw_name,
                        &data_view_name,
                        None,
                        None,
                    )?;
                    all_sheets_meta.push((sh, raw_name));
                }
            }
            tracker.completed_worksheets.fetch_add(1, Ordering::Relaxed);
        }
        tracker.completed_workbooks.fetch_add(1, Ordering::Relaxed);
    }

    let schema_groups = create_combined_schema_views(&conn, &all_sheets_meta)?;

    tracker.set_stage(
        ImportStage::ValidatingData,
        "Running source-to-import completeness reconciliation...",
    );
    let _ = prog_tx.send(tracker.snapshot());

    let mut audit_records = Vec::with_capacity(all_sheets_meta.len());
    for (sh, _) in &all_sheets_meta {
        let rec = reconcile_sheet(&conn, &sh.reconcile_input)?;
        persist_audit_record(&conn, &rec)?;
        conn.execute(
            "UPDATE _rustd_sheets SET validation_status = ? WHERE sheet_id = ?",
            params![rec.validation_status.as_str(), rec.sheet_id],
        )?;
        if let Some(ref err) = rec.import_error {
            diag_log.push(format!(
                "FAIL {} :: {}: {}",
                rec.workbook_name, rec.sheet_name, err
            ));
        }
        audit_records.push(rec);
    }
    audit_records.sort_by_key(|r| r.sheet_id);

    audit_records.sort_by_key(|r| r.sheet_id);

    let peak_rss = {
        let p = tracker.peak_rss_bytes.load(Ordering::Relaxed);
        let cur = current_rss_bytes().unwrap_or(0);
        let m = p.max(cur);
        if m > 0 {
            Some(m)
        } else {
            None
        }
    };
    let report = build_final_audit_report(
        config,
        tracker.start.elapsed().as_secs_f64(),
        audit_records,
        schema_groups,
        false,
        None,
        peak_rss,
    );
    let meta_status = match report.overall_status {
        ValidationStatus::Pass => "COMPLETE",
        ValidationStatus::Warning => "COMPLETE_WITH_WARNINGS",
        ValidationStatus::Fail => "COMPLETE_WITH_ERRORS",
    };
    conn.execute(
        "INSERT OR REPLACE INTO _rustd_meta VALUES ('import_status', ?)",
        params![meta_status],
    )?;
    conn.execute_batch("CHECKPOINT;")?;
    drop(conn);

    Ok((report, ()))
}

#[allow(clippy::too_many_arguments)]
fn flush_direct_mini_batch(
    conn: &Connection,
    sheet_id: i64,
    raw_name: &str,
    header_selection: &HeaderSelection,
    mini_batch: &mut Vec<ParsedRow>,
    current_width: &mut usize,
    final_cols: &mut Vec<DetectedColumn>,
    col_accs: &mut Vec<ColAccumulator>,
    next_row_id: &mut i64,
    data_rows: &mut u64,
    samples: &mut SampleCollector,
    row_vals_buf: &mut Vec<DuckValue>,
    cell_types_buf: &mut String,
) -> Result<()> {
    if mini_batch.is_empty() {
        return Ok(());
    }
    let max_col_in_batch = mini_batch
        .iter()
        .flat_map(|r| r.cells.iter().map(|c| c.col_pos + 1))
        .max()
        .unwrap_or(0);
    if max_col_in_batch > *current_width {
        for c in *current_width..max_col_in_batch {
            let col_name = format!("col_{:04}", c + 1);
            conn.execute_batch(&format!(
                "ALTER TABLE \"{raw_name}\" ADD COLUMN \"{col_name}\" VARCHAR;"
            ))?;
            if c >= final_cols.len() {
                final_cols.push(DetectedColumn {
                    col_pos: c,
                    excel_letter: index_to_excel_col(c),
                    internal_id: col_name,
                    original_header: None,
                    display_header: if header_selection.has_header_row {
                        "[Blank]".to_string()
                    } else {
                        index_to_excel_col(c)
                    },
                    multi_header_parts: Vec::new(),
                    is_blank_header: true,
                    is_duplicate_header: false,
                    duplicate_occurrence: 0,
                    sample_values: Vec::new(),
                    inferred_kind: ColumnKind::Empty,
                    optional_gl_role: None,
                    optional_role_source: OptionalRoleSource::None,
                });
            }
            if col_accs.len() <= c {
                col_accs.resize_with(c + 1, ColAccumulator::default);
            }
        }
        *current_width = max_col_in_batch;
    }

    let width = *current_width;
    let mut type_chars = vec![b'.'; width];
    let mut app_rows = conn.appender(raw_name)?;
    let mut app_formulas: Option<duckdb::Appender<'_>> = None;

    for parsed_row in mini_batch.drain(..) {
        let row_kind = classify_row_kind(parsed_row.excel_row, header_selection);
        if row_kind == "data" {
            *data_rows += 1;
        }
        row_vals_buf.clear();
        row_vals_buf.resize(5 + width, DuckValue::Null);
        row_vals_buf[0] = DuckValue::BigInt(*next_row_id);
        row_vals_buf[1] = DuckValue::BigInt(parsed_row.excel_row as i64);
        row_vals_buf[2] = DuckValue::Text(row_kind.to_string());
        row_vals_buf[3] = DuckValue::Boolean(parsed_row.is_blank);

        type_chars.fill(b'.');
        for cell in &parsed_row.cells {
            let cp = cell.col_pos;
            let has_f = cell.formula.is_some();
            if cp < width {
                type_chars[cp] = cell.cell_type.to_code(has_f) as u8;
                if let Some(ref val) = cell.value {
                    row_vals_buf[5 + cp] = DuckValue::Text(val.clone());
                }
            }
            if cell.value.is_some() && cp < col_accs.len() {
                let acc = &mut col_accs[cp];
                acc.non_empty += 1;
                match cell.cell_type {
                    CellType::Number => acc.num += 1,
                    CellType::Date => acc.date += 1,
                    CellType::Bool => acc.bool_cnt += 1,
                    CellType::String | CellType::Error => acc.text += 1,
                    CellType::Empty => {}
                }
                if let Some(st_idx) = cell.style_idx {
                    if acc.style_freq.len() < 16 || acc.style_freq.contains_key(&st_idx) {
                        *acc.style_freq.entry(st_idx).or_insert(0) += 1;
                    }
                }
            }
            if let Some(ref f) = cell.formula {
                let af = match app_formulas {
                    Some(ref mut af) => af,
                    None => app_formulas.insert(conn.appender("_rustd_formulas")?),
                };
                af.append_row(params![
                    sheet_id,
                    parsed_row.excel_row as i64,
                    cp as i64,
                    f.expr,
                    f.kind,
                    cell.value,
                    cell.cell_type.to_code(true).to_string(),
                ])?;
            }
            if cell.value.is_some() || cell.formula.is_some() {
                samples.record(CellSampleCheck {
                    excel_row: parsed_row.excel_row,
                    col_pos: cp,
                    expected_value: cell.value.clone(),
                    expected_type_char: cell.cell_type.to_code(has_f),
                    expected_formula: cell.formula.as_ref().map(|f| f.expr.clone()),
                });
            }
        }
        cell_types_buf.clear();
        cell_types_buf.push_str(std::str::from_utf8(&type_chars).unwrap_or(""));
        row_vals_buf[4] = DuckValue::Text(cell_types_buf.clone());
        app_rows.append_row(appender_params_from_iter(row_vals_buf.iter()))?;
        *next_row_id += 1;
    }

    app_rows.flush()?;
    if let Some(mut af) = app_formulas {
        af.flush()?;
    }
    Ok(())
}

fn build_column_stats_and_kinds(
    final_cols: &mut [DetectedColumn],
    col_accs: &[ColAccumulator],
    styles: &[StyleInfo],
) -> Vec<ColumnStatSummary> {
    let mut col_stats = Vec::with_capacity(final_cols.len());
    for (idx, col) in final_cols.iter_mut().enumerate() {
        if let Some(acc) = col_accs.get(idx) {
            if acc.non_empty > 0 {
                col.inferred_kind = if acc.num == acc.non_empty {
                    ColumnKind::Number
                } else if acc.date == acc.non_empty {
                    ColumnKind::Date
                } else if acc.bool_cnt == acc.non_empty {
                    ColumnKind::Boolean
                } else if acc.text == acc.non_empty {
                    ColumnKind::Text
                } else if acc.num * 10 >= acc.non_empty * 8 {
                    ColumnKind::Number
                } else if acc.date * 10 >= acc.non_empty * 8 {
                    ColumnKind::Date
                } else {
                    ColumnKind::Mixed
                };
            }
            let dom_fmt = acc
                .style_freq
                .iter()
                .max_by_key(|(_, cnt)| *cnt)
                .and_then(|(st_idx, _)| styles.get(*st_idx as usize))
                .and_then(|st| {
                    if st.format_code.is_empty() {
                        None
                    } else {
                        Some(st.format_code.clone())
                    }
                });
            col_stats.push(ColumnStatSummary {
                dominant_num_fmt: dom_fmt,
                non_empty_count: acc.non_empty,
                numeric_count: acc.num,
            });
        } else {
            col_stats.push(ColumnStatSummary::default());
        }
    }
    col_stats
}

fn classify_row_kind(excel_row: u64, sel: &HeaderSelection) -> &'static str {
    if !sel.has_header_row {
        return "data";
    }
    let hs = sel.header_start_row.unwrap_or(1);
    let he = sel.header_end_row.unwrap_or(hs);
    if excel_row < hs {
        "pre_header"
    } else if excel_row <= he {
        "header"
    } else {
        "data"
    }
}

fn configure_duckdb_conn(conn: &Connection, perf: &PerformanceConfig) -> Result<()> {
    conn.execute_batch(&format!(
        "SET memory_limit = '{}MB'; SET preserve_insertion_order = true;",
        perf.duckdb_memory_limit_mb.max(512)
    ))?;
    Ok(())
}

fn create_catalog_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE _rustd_meta (key VARCHAR PRIMARY KEY, value VARCHAR);
         CREATE TABLE _rustd_workbooks (
             workbook_id BIGINT PRIMARY KEY,
             filename VARCHAR NOT NULL,
             file_path VARCHAR NOT NULL,
             file_size BIGINT NOT NULL,
             modified_secs BIGINT NOT NULL,
             date_system VARCHAR NOT NULL,
             sheet_count BIGINT NOT NULL
         );
         CREATE TABLE _rustd_sheets (
             sheet_id BIGINT PRIMARY KEY,
             workbook_id BIGINT NOT NULL,
             workbook_name VARCHAR NOT NULL,
             sheet_name VARCHAR NOT NULL,
             sheet_index BIGINT NOT NULL,
             sheet_state VARCHAR NOT NULL,
             has_header_row BOOLEAN NOT NULL,
             header_start_row BIGINT,
             header_end_row BIGINT,
             data_start_row BIGINT NOT NULL,
             raw_table_name VARCHAR NOT NULL,
             data_view_name VARCHAR NOT NULL,
             gl_view_name VARCHAR,
             parquet_glob VARCHAR,
             declared_dimension VARCHAR,
             observed_rows BIGINT NOT NULL,
             data_rows BIGINT NOT NULL,
             column_count BIGINT NOT NULL,
             non_empty_cell_count BIGINT NOT NULL,
             validation_status VARCHAR NOT NULL,
             unsupported_features_json VARCHAR NOT NULL,
             header_signature VARCHAR NOT NULL,
             import_error VARCHAR
         );
         CREATE TABLE _rustd_columns (
             sheet_id BIGINT NOT NULL,
             col_pos BIGINT NOT NULL,
             excel_letter VARCHAR NOT NULL,
             internal_id VARCHAR NOT NULL,
             original_header VARCHAR,
             display_header VARCHAR NOT NULL,
             multi_header_json VARCHAR NOT NULL,
             is_blank_header BOOLEAN NOT NULL,
             is_duplicate_header BOOLEAN NOT NULL,
             duplicate_occurrence BIGINT NOT NULL,
             inferred_kind VARCHAR NOT NULL,
             dominant_num_fmt VARCHAR,
             non_empty_count BIGINT NOT NULL,
             numeric_count BIGINT NOT NULL,
             optional_gl_role VARCHAR
         );
         CREATE TABLE _rustd_formulas (
             sheet_id BIGINT NOT NULL,
             excel_row BIGINT NOT NULL,
             col_pos BIGINT NOT NULL,
             formula_expr VARCHAR NOT NULL,
             formula_kind VARCHAR NOT NULL,
             cached_value VARCHAR,
             cached_type VARCHAR NOT NULL
         );
         CREATE TABLE _rustd_merged_cells (
             sheet_id BIGINT NOT NULL,
             start_row BIGINT NOT NULL,
             start_col BIGINT NOT NULL,
             end_row BIGINT NOT NULL,
             end_col BIGINT NOT NULL,
             ref_str VARCHAR NOT NULL
         );
         CREATE TABLE _rustd_styles (
             workbook_id BIGINT NOT NULL,
             style_idx BIGINT NOT NULL,
             num_fmt_id BIGINT NOT NULL,
             format_code VARCHAR NOT NULL,
             is_date_fmt BOOLEAN NOT NULL
         );
         CREATE TABLE _rustd_schema_groups (
             group_id BIGINT PRIMARY KEY,
             group_name VARCHAR NOT NULL,
             header_signature VARCHAR NOT NULL,
             sheet_ids_json VARCHAR NOT NULL,
             sheet_count BIGINT NOT NULL,
             column_count BIGINT NOT NULL,
             view_name VARCHAR NOT NULL
         );
         CREATE TABLE _rustd_audit_sheets (
             sheet_id BIGINT PRIMARY KEY,
             workbook_name VARCHAR NOT NULL,
             sheet_name VARCHAR NOT NULL,
             declared_dimension VARCHAR,
             observed_dimension VARCHAR,
             original_row_count BIGINT NOT NULL,
             imported_row_count BIGINT NOT NULL,
             original_col_count BIGINT NOT NULL,
             imported_col_count BIGINT NOT NULL,
             original_non_empty_cells BIGINT NOT NULL,
             imported_non_empty_cells BIGINT NOT NULL,
             original_formula_cells BIGINT NOT NULL,
             imported_formula_cells BIGINT NOT NULL,
             error_cell_count BIGINT NOT NULL,
             cells_verified BIGINT NOT NULL,
             mismatches_json VARCHAR NOT NULL,
             unsupported_features_json VARCHAR NOT NULL,
             conversion_warnings_json VARCHAR NOT NULL,
             import_error VARCHAR,
             validation_status VARCHAR NOT NULL
         );",
    )?;
    Ok(())
}

fn create_empty_raw_sheet_table(
    conn: &Connection,
    raw_name: &str,
    cols: &[DetectedColumn],
) -> Result<()> {
    let mut cols_sql = String::from(
        "_row_id BIGINT NOT NULL, _excel_row BIGINT NOT NULL, _row_kind VARCHAR NOT NULL, _is_blank_row BOOLEAN NOT NULL, _cell_types VARCHAR NOT NULL",
    );
    for c in cols {
        cols_sql.push_str(&format!(", \"{}\" VARCHAR", c.internal_id));
    }
    conn.execute_batch(&format!("CREATE TABLE \"{raw_name}\" ({cols_sql});"))?;
    Ok(())
}

fn insert_sheet_and_column_metadata(
    conn: &Connection,
    sh: &SheetChunkResult,
    raw_name: &str,
    data_view_name: &str,
    gl_view_name: Option<&str>,
    parquet_glob: Option<&str>,
) -> Result<()> {
    let unsup_json =
        serde_json::to_string(&sh.reconcile_input.unsupported_features).unwrap_or("[]".into());
    conn.execute(
        "INSERT INTO _rustd_sheets VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            sh.sheet_id,
            sh.workbook_id,
            sh.plan.workbook_name,
            sh.plan.sheet_name,
            sh.plan.sheet_index as i64,
            sh.plan.sheet_state,
            sh.plan.header_selection.has_header_row,
            sh.plan.header_selection.header_start_row.map(|v| v as i64),
            sh.plan.header_selection.header_end_row.map(|v| v as i64),
            sh.plan.header_selection.data_start_row as i64,
            raw_name,
            data_view_name,
            gl_view_name,
            parquet_glob,
            sh.reconcile_input.declared_dimension,
            sh.observed_rows as i64,
            sh.data_rows as i64,
            sh.final_columns.len() as i64,
            sh.reconcile_input.original_non_empty_cells as i64,
            "PENDING",
            unsup_json,
            sh.plan.header_signature,
            sh.reconcile_input.import_error,
        ],
    )?;

    if !sh.final_columns.is_empty() {
        let mut app = conn.appender("_rustd_columns")?;
        for (idx, c) in sh.final_columns.iter().enumerate() {
            let multi_json =
                serde_json::to_string(&c.multi_header_parts).unwrap_or_else(|_| "[]".to_string());
            let stat = sh.col_stats.get(idx);
            let dom_fmt = stat.and_then(|s| s.dominant_num_fmt.clone());
            let non_empty = stat.map(|s| s.non_empty_count as i64).unwrap_or(0);
            let num_cnt = stat.map(|s| s.numeric_count as i64).unwrap_or(0);
            app.append_row(params![
                sh.sheet_id,
                c.col_pos as i64,
                c.excel_letter,
                c.internal_id,
                c.original_header,
                c.display_header,
                multi_json,
                c.is_blank_header,
                c.is_duplicate_header,
                c.duplicate_occurrence as i64,
                c.inferred_kind.as_str(),
                dom_fmt,
                non_empty,
                num_cnt,
                c.optional_gl_role.map(|r| r.sql_name().to_string()),
            ])?;
        }
        app.flush()?;
    }

    Ok(())
}

/// Creates an optional derived GL view ONLY if the user/auto-hint mapped at least one optional GL role.
pub fn create_optional_gl_view_if_mapped(
    conn: &Connection,
    sheet_id: i64,
    data_view_name: &str,
    cols: &[DetectedColumn],
) -> Result<Option<String>> {
    let mut role_exprs = Vec::new();
    for role in CanonicalCol::ALL {
        if let Some(col) = cols.iter().find(|c| c.optional_gl_role == Some(role)) {
            let esc_id = col.internal_id.replace('"', "\"\"");
            let ident = format!("\"{esc_id}\"");
            let expr = match role {
                CanonicalCol::Debit | CanonicalCol::Credit | CanonicalCol::FxRate => {
                    format!(
                        "TRY_CAST(REPLACE(REPLACE(REPLACE({ident}, ',', ''), '$', ''), ' ', '') AS DOUBLE) AS \"{}\"",
                        role.sql_name()
                    )
                }
                _ => format!("{ident} AS \"{}\"", role.sql_name()),
            };
            role_exprs.push(expr);
        }
    }
    if role_exprs.is_empty() {
        return Ok(None);
    }
    let view_name = format!("v_gl_analysis_sheet_{sheet_id:06}");
    let esc_data_view = data_view_name.replace('"', "\"\"");
    conn.execute_batch(&format!(
        "CREATE OR REPLACE VIEW \"{view_name}\" AS SELECT _row_id, _excel_row, {} FROM \"{esc_data_view}\";",
        role_exprs.join(", ")
    ))?;
    Ok(Some(view_name))
}

fn create_combined_schema_views(
    conn: &Connection,
    sheets: &[(SheetChunkResult, String)],
) -> Result<Vec<AuditSchemaGroupSummary>> {
    let mut order = Vec::<String>::new();
    let mut groups: HashMap<String, Vec<&SheetChunkResult>> = HashMap::new();

    for (sh, _) in sheets {
        if sh.reconcile_input.import_error.is_some()
            || !sh.plan.header_selection.has_header_row
            || sh.final_columns.is_empty()
        {
            continue;
        }
        let sig = &sh.plan.header_signature;
        if !groups.contains_key(sig) {
            order.push(sig.clone());
        }
        groups.entry(sig.clone()).or_default().push(sh);
    }

    let mut summaries = Vec::new();
    for sig in order {
        let Some(members) = groups.get(&sig) else {
            continue;
        };
        if members.len() < 2 {
            continue;
        }
        let group_id = (summaries.len() as i64) + 1;
        let first = members[0];
        let view_name = format!("v_combined_{group_id:04}");

        let col_list = first
            .final_columns
            .iter()
            .map(|c| format!("\"{}\"", c.internal_id.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");

        let select_parts: Vec<String> = members
            .iter()
            .map(|m| {
                let wb_lit = m.plan.workbook_name.replace('\'', "''");
                let sh_lit = m.plan.sheet_name.replace('\'', "''");
                let v_name = format!("v_sheet_{:06}", m.sheet_id);
                format!(
                    "SELECT '{wb_lit}' AS _workbook, '{sh_lit}' AS _sheet_name, _row_id, _excel_row, _row_kind, _is_blank_row, _cell_types, {col_list} FROM \"{v_name}\""
                )
            })
            .collect();

        conn.execute_batch(&format!(
            "CREATE OR REPLACE VIEW \"{view_name}\" AS {};",
            select_parts.join(" UNION ALL ")
        ))?;

        let preview_cols = first
            .final_columns
            .iter()
            .take(3)
            .map(|c| c.display_header.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if first.final_columns.len() > 3 {
            ", ..."
        } else {
            ""
        };
        let group_name = format!(
            "Schema #{group_id} ({} sheets, {} cols: {preview_cols}{suffix})",
            members.len(),
            first.final_columns.len()
        );
        let sheet_ids: Vec<i64> = members.iter().map(|m| m.sheet_id).collect();
        let sheet_ids_json = serde_json::to_string(&sheet_ids).unwrap_or("[]".into());

        conn.execute(
            "INSERT INTO _rustd_schema_groups VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                group_id,
                group_name,
                sig,
                sheet_ids_json,
                members.len() as i64,
                first.final_columns.len() as i64,
                view_name,
            ],
        )?;

        summaries.push(AuditSchemaGroupSummary {
            group_id,
            group_name,
            view_name,
            sheet_count: members.len(),
            column_count: first.final_columns.len(),
        });
    }

    Ok(summaries)
}

fn persist_audit_record(conn: &Connection, rec: &SheetAuditRecord) -> Result<()> {
    let mis_json = serde_json::to_string(&rec.mismatches).unwrap_or("[]".into());
    let unsup_json = serde_json::to_string(&rec.unsupported_features).unwrap_or("[]".into());
    let warn_json = serde_json::to_string(&rec.conversion_warnings).unwrap_or("[]".into());

    conn.execute(
        "INSERT INTO _rustd_audit_sheets VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            rec.sheet_id,
            rec.workbook_name,
            rec.sheet_name,
            rec.declared_dimension,
            rec.observed_dimension,
            rec.original_row_count as i64,
            rec.imported_row_count as i64,
            rec.original_col_count as i64,
            rec.imported_col_count as i64,
            rec.original_non_empty_cells as i64,
            rec.imported_non_empty_cells as i64,
            rec.original_formula_cells as i64,
            rec.imported_formula_cells as i64,
            rec.error_cell_count as i64,
            rec.cells_verified as i64,
            mis_json,
            unsup_json,
            warn_json,
            rec.import_error,
            rec.validation_status.as_str(),
        ],
    )?;
    Ok(())
}

fn build_final_audit_report(
    config: &IngestConfig,
    elapsed_secs: f64,
    sheets: Vec<SheetAuditRecord>,
    schema_groups: Vec<AuditSchemaGroupSummary>,
    cancelled: bool,
    fatal_error: Option<String>,
    peak_rss_bytes: Option<u64>,
) -> ImportAuditReport {
    let mut passed = 0usize;
    let mut warned = 0usize;
    let mut failed = 0usize;
    let mut total_rows = 0u64;
    let mut total_data_rows = 0u64;
    let mut total_cells = 0u64;
    let mut total_formulas = 0u64;
    let mut total_errors = 0u64;
    let mut reused_shards = 0usize;
    let mut wb_keys = BTreeSet::new();

    for s in &sheets {
        let wb_key = s
            .workbook_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| s.workbook_name.clone());
        wb_keys.insert(wb_key);
        match s.validation_status {
            ValidationStatus::Pass => passed += 1,
            ValidationStatus::Warning => warned += 1,
            ValidationStatus::Fail => failed += 1,
        }
        total_rows += s.imported_row_count;
        total_data_rows += s.data_row_count;
        total_cells += s.imported_non_empty_cells;
        total_formulas += s.imported_formula_cells;
        total_errors += s.error_cell_count;
        if s.reused_cached_shard {
            reused_shards += 1;
        }
    }

    let overall_status = if cancelled || fatal_error.is_some() || failed > 0 {
        ValidationStatus::Fail
    } else if warned > 0 {
        ValidationStatus::Warning
    } else {
        ValidationStatus::Pass
    };

    let rows_per_sec = if elapsed_secs > 0.0 {
        (total_rows as f64) / elapsed_secs
    } else {
        0.0
    };

    ImportAuditReport {
        overall_status,
        cancelled,
        fatal_error,
        total_workbooks: wb_keys.len(),
        total_sheets: sheets.len(),
        passed_sheets: passed,
        warning_sheets: warned,
        failed_sheets: failed,
        total_rows,
        total_data_rows,
        total_non_empty_cells: total_cells,
        total_formula_cells: total_formulas,
        total_error_cells: total_errors,
        reused_shards,
        elapsed_secs,
        rows_per_sec,
        peak_rss_bytes: peak_rss_bytes.or_else(current_rss_bytes),
        output_path: config.output_path.clone(),
        output_bytes: 0,
        output_format: config.output_format.as_str().to_string(),
        sharded_parquet_dir: if config.output_format == OutputFormat::ShardedParquet {
            Some(
                config
                    .sharded_parquet_dir
                    .clone()
                    .unwrap_or_else(|| default_sharded_dir_for(&config.output_path)),
            )
        } else {
            None
        },
        log_path: derive_log_path(&config.output_path),
        sheets,
        schema_groups,
    }
}

pub fn default_sharded_dir_for(output_db: &Path) -> PathBuf {
    let parent = output_db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = output_db
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("rustd_dataset");
    parent.join(format!("{stem}_shards"))
}

pub fn derive_log_path(output_path: &Path) -> PathBuf {
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("rustd");
    parent.join(format!("{stem}_import.log"))
}

fn temp_db_path_for(output_path: &Path) -> PathBuf {
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = output_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("dataset.duckdb");
    parent.join(format!(".{name}.rustd_tmp_{}.duckdb", std::process::id()))
}

fn remove_duckdb_pair(db_path: &Path) -> Result<()> {
    if db_path.exists() {
        let _ = std::fs::remove_file(db_path);
    }
    let wal = PathBuf::from(format!("{}.wal", db_path.display()));
    if wal.exists() {
        let _ = std::fs::remove_file(wal);
    }
    Ok(())
}

fn rename_with_windows_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..5 {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let retryable = matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::AlreadyExists
                );
                last_err = Some(e);
                if !retryable || attempt == 4 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(40 * (attempt as u64 + 1)));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

fn replace_duckdb_file(tmp_db: &Path, final_db: &Path) -> Result<()> {
    let final_wal = PathBuf::from(format!("{}.wal", final_db.display()));
    let bak_db = PathBuf::from(format!(
        "{}.rustd_bak_{}",
        final_db.display(),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&bak_db);

    let had_existing = final_db.exists();
    if had_existing {
        rename_with_windows_retry(final_db, &bak_db).with_context(|| {
            format!(
                "backing up existing DB {} before replacement (is it open in another process?)",
                final_db.display()
            )
        })?;
    }

    if let Err(err) = rename_with_windows_retry(tmp_db, final_db) {
        if had_existing && bak_db.exists() {
            let _ = rename_with_windows_retry(&bak_db, final_db);
        }
        return Err(err).with_context(|| {
            format!(
                "moving staging DB {} -> {}",
                tmp_db.display(),
                final_db.display()
            )
        });
    }

    if had_existing {
        let _ = std::fs::remove_file(&bak_db);
    }
    let _ = std::fs::remove_file(&final_wal);
    let tmp_wal = PathBuf::from(format!("{}.wal", tmp_db.display()));
    let _ = std::fs::remove_file(tmp_wal);
    Ok(())
}

fn write_sharded_manifest(shard_root: &Path, output_db: &Path, sheets: &[SheetAuditRecord]) {
    let manifest = ShardedManifest {
        format_version: "3".to_string(),
        created_at_unix: unix_now_secs(),
        output_db: output_db.display().to_string(),
        sheets: sheets.to_vec(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&manifest) {
        let mtmp = shard_root.join("manifest.json.tmp");
        let mfinal = shard_root.join("manifest.json");
        if std::fs::write(&mtmp, json).is_ok() {
            let _ = rename_with_windows_retry(&mtmp, &mfinal);
        }
    }
}

fn compute_output_bytes(config: &IngestConfig, shard_root: &Path) -> u64 {
    let mut total = std::fs::metadata(&config.output_path)
        .map(|m| m.len())
        .unwrap_or(0);
    if config.output_format == OutputFormat::ShardedParquet {
        for entry in walkdir::WalkDir::new(shard_root).into_iter().flatten() {
            if entry.file_type().is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

fn clean_sheet_dir_files(sheet_dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(sheet_dir) {
        for e in entries.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn write_diag_log(path: &Path, lines: &[String]) {
    let content = lines.join("\n");
    let _ = std::fs::write(path, content);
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

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Specification for repairing a single sheet in-place inside an existing database.
#[derive(Debug, Clone)]
pub struct SheetRepairSpec {
    pub sheet_id: i64,
    pub source_path: PathBuf,
    pub source_sheet_name: String,
}

/// Configuration for an in-place failed-sheet repair run.
#[derive(Debug, Clone)]
pub struct RepairConfig {
    pub db_path: PathBuf,
    pub repairs: Vec<SheetRepairSpec>,
    pub perf: PerformanceConfig,
}

struct TempStageGuard(Option<PathBuf>);

impl Drop for TempStageGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Drops and rebuilds `_rustd_schema_groups` and all `v_combined_XXXX` views from `_rustd_sheets` + `_rustd_columns`.
pub fn rebuild_combined_schema_views_from_catalog(
    conn: &Connection,
) -> Result<Vec<AuditSchemaGroupSummary>> {
    drop_all_combined_views(conn)?;
    conn.execute_batch("DELETE FROM _rustd_schema_groups;")?;

    struct SheetRowInfo {
        sheet_id: i64,
        workbook_name: String,
        sheet_name: String,
        data_view_name: String,
        header_signature: String,
    }

    let mut valid_sheets = Vec::<SheetRowInfo>::new();
    {
        let mut stmt = conn.prepare(
            "SELECT sheet_id, workbook_name, sheet_name, data_view_name, header_signature \
             FROM _rustd_sheets \
             WHERE import_error IS NULL \
               AND validation_status != 'FAIL' \
               AND has_header_row = TRUE \
               AND column_count > 0 \
             ORDER BY sheet_id",
        )?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            valid_sheets.push(SheetRowInfo {
                sheet_id: r.get(0)?,
                workbook_name: r.get(1)?,
                sheet_name: r.get(2)?,
                data_view_name: r.get(3)?,
                header_signature: r.get(4)?,
            });
        }
    }

    let mut order = Vec::<String>::new();
    let mut groups: HashMap<String, Vec<&SheetRowInfo>> = HashMap::new();
    for sh in &valid_sheets {
        if !groups.contains_key(&sh.header_signature) {
            order.push(sh.header_signature.clone());
        }
        groups
            .entry(sh.header_signature.clone())
            .or_default()
            .push(sh);
    }

    let mut summaries = Vec::new();
    for sig in order {
        let Some(members) = groups.get(&sig) else {
            continue;
        };
        if members.len() < 2 {
            continue;
        }

        let first = members[0];
        let mut cols = Vec::<(String, String)>::new();
        {
            let mut cstmt = conn.prepare(
                "SELECT internal_id, display_header FROM _rustd_columns WHERE sheet_id = ? ORDER BY col_pos",
            )?;
            let mut citer = cstmt.query(params![first.sheet_id])?;
            while let Some(r) = citer.next()? {
                cols.push((r.get(0)?, r.get(1)?));
            }
        }
        if cols.is_empty() {
            continue;
        }

        let group_id = (summaries.len() as i64) + 1;
        let view_name = format!("v_combined_{group_id:04}");
        let col_list = cols
            .iter()
            .map(|(id, _)| format!("\"{}\"", id.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");

        let select_parts: Vec<String> = members
            .iter()
            .map(|m| {
                let wb_lit = m.workbook_name.replace('\'', "''");
                let sh_lit = m.sheet_name.replace('\'', "''");
                let v_name = m.data_view_name.replace('"', "\"\"");
                format!(
                    "SELECT '{wb_lit}' AS _workbook, '{sh_lit}' AS _sheet_name, _row_id, _excel_row, _row_kind, _is_blank_row, _cell_types, {col_list} FROM \"{v_name}\""
                )
            })
            .collect();

        conn.execute_batch(&format!(
            "CREATE OR REPLACE VIEW \"{view_name}\" AS {};",
            select_parts.join(" UNION ALL ")
        ))?;

        let preview_cols = cols
            .iter()
            .take(3)
            .map(|(_, hdr)| hdr.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if cols.len() > 3 { ", ..." } else { "" };
        let group_name = format!(
            "Schema #{group_id} ({} sheets, {} cols: {preview_cols}{suffix})",
            members.len(),
            cols.len()
        );
        let sheet_ids: Vec<i64> = members.iter().map(|m| m.sheet_id).collect();
        let sheet_ids_json = serde_json::to_string(&sheet_ids).unwrap_or("[]".into());

        conn.execute(
            "INSERT INTO _rustd_schema_groups VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                group_id,
                group_name,
                sig,
                sheet_ids_json,
                members.len() as i64,
                cols.len() as i64,
                view_name,
            ],
        )?;

        summaries.push(AuditSchemaGroupSummary {
            group_id,
            group_name,
            view_name,
            sheet_count: members.len(),
            column_count: cols.len(),
        });
    }

    Ok(summaries)
}

/// Repairs specific failed/outdated sheets in-place inside an existing `.duckdb` (or Sharded Parquet) dataset
/// without re-importing untouched workbooks.
pub fn repair_sheets_in_db<F>(
    config: RepairConfig,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<ImportAuditReport>
where
    F: FnMut(ProgressSnapshot) + Send + 'static,
{
    if config.repairs.is_empty() {
        bail!("No sheets specified for repair");
    }
    let start = Instant::now();
    let tracker = Arc::new(AtomicProgressTracker::new(start));
    tracker
        .total_worksheets
        .store(config.repairs.len(), Ordering::Relaxed);

    let stop_emitter = Arc::new(AtomicBool::new(false));
    let (prog_tx, prog_rx) = std::sync::mpsc::channel::<ProgressSnapshot>();
    let relay_handle = std::thread::spawn(move || {
        while let Ok(snap) = prog_rx.recv() {
            on_progress(snap);
        }
    });
    let ticker_stop = Arc::clone(&stop_emitter);
    let ticker_tracker = Arc::clone(&tracker);
    let ticker_tx = prog_tx.clone();
    let ticker_handle = std::thread::spawn(move || {
        while !ticker_stop.load(Ordering::Relaxed) {
            let _ = ticker_tx.send(ticker_tracker.snapshot());
            std::thread::sleep(Duration::from_millis(100));
        }
    });

    let res = execute_repair_pipeline(&config, &cancel, &tracker, &prog_tx);

    stop_emitter.store(true, Ordering::Relaxed);
    let _ = ticker_handle.join();
    match &res {
        Ok(rep) => {
            tracker.set_stage(
                ImportStage::Completed,
                format!(
                    "Repaired {} sheet(s) -> Overall status: {}",
                    config.repairs.len(),
                    rep.overall_status.as_str()
                ),
            );
            let _ = prog_tx.send(tracker.snapshot());
        }
        Err(err) => {
            tracker.set_stage(
                if cancel.load(Ordering::Relaxed) {
                    ImportStage::Cancelled
                } else {
                    ImportStage::Failed
                },
                format!("{err:#}"),
            );
            let _ = prog_tx.send(tracker.snapshot());
        }
    }
    drop(prog_tx);
    let _ = relay_handle.join();

    res
}

fn execute_repair_pipeline(
    config: &RepairConfig,
    cancel: &Arc<AtomicBool>,
    tracker: &Arc<AtomicProgressTracker>,
    prog_tx: &std::sync::mpsc::Sender<ProgressSnapshot>,
) -> Result<ImportAuditReport> {
    ensure_parquet_extension_ready()?;

    tracker.set_stage(
        ImportStage::ScanningWorkbooks,
        format!(
            "Opening {} to repair {} sheet(s)...",
            config.db_path.display(),
            config.repairs.len()
        ),
    );
    let _ = prog_tx.send(tracker.snapshot());

    let conn = Connection::open(&config.db_path)
        .with_context(|| format!("opening DuckDB {} for repair", config.db_path.display()))?;
    configure_duckdb_conn(&conn, &config.perf)?;

    let mut meta = HashMap::<String, String>::new();
    {
        let mut stmt = conn.prepare("SELECT key, value FROM _rustd_meta")?;
        let mut iter = stmt.query([])?;
        while let Some(r) = iter.next()? {
            if let (Ok(k), Ok(Some(v))) = (r.get::<_, String>(0), r.get::<_, Option<String>>(1)) {
                meta.insert(k, v);
            }
        }
    }

    let output_format = if meta
        .get("output_format")
        .is_some_and(|v| v == "sharded_parquet")
    {
        OutputFormat::ShardedParquet
    } else {
        OutputFormat::DuckDb
    };

    let mut _temp_guard = TempStageGuard(None);
    let shard_root = if output_format == OutputFormat::ShardedParquet {
        let dir = meta
            .get("sharded_parquet_dir")
            .map(PathBuf::from)
            .or_else(|| infer_sharded_root_from_sheets(&conn))
            .unwrap_or_else(|| default_sharded_dir_for(&config.db_path));
        std::fs::create_dir_all(dir.join("sheets"))?;
        dir
    } else {
        let parent = config
            .db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stage = parent.join(format!(
            ".rustd_repair_stage_{}_{}",
            std::process::id(),
            unix_now_secs()
        ));
        std::fs::create_dir_all(&stage)?;
        _temp_guard = TempStageGuard(Some(stage.clone()));
        stage
    };

    // Drop existing combined schema views before replacing any raw_sheet_XXXXXX
    drop_all_combined_views(&conn)?;

    // Group repair specs by source_path preserving order
    let mut file_order = Vec::<PathBuf>::new();
    let mut grouped: HashMap<PathBuf, Vec<&SheetRepairSpec>> = HashMap::new();
    for spec in &config.repairs {
        if !grouped.contains_key(&spec.source_path) {
            file_order.push(spec.source_path.clone());
        }
        grouped
            .entry(spec.source_path.clone())
            .or_default()
            .push(spec);
    }
    tracker
        .total_workbooks
        .store(file_order.len(), Ordering::Relaxed);

    let mut repaired_rows_total = 0u64;

    for source_path in file_order {
        if cancel.load(Ordering::Relaxed) {
            let _ = rebuild_combined_schema_views_from_catalog(&conn);
            bail!("Repair cancelled by user");
        }
        let specs = &grouped[&source_path];
        let new_wb_name = source_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown.xlsx")
            .to_string();
        let (file_size, modified_secs) = file_fingerprint(&source_path);

        tracker.set_stage(
            ImportStage::DetectingStructures,
            format!("Scanning {}...", new_wb_name),
        );
        let _ = prog_tx.send(tracker.snapshot());

        let wb_prev = scan_workbook_preview(&source_path, DEFAULT_PREVIEW_ROWS);
        let is_ooxml = source_path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "xlsx" | "xlsm"));

        let mut ooxml_zip = None;
        let mut ooxml_ctx = None;
        let mut open_err = wb_prev.error.clone();
        if open_err.is_none() && is_ooxml {
            match open_xlsx_context(&source_path) {
                Ok((z, c)) => {
                    ooxml_zip = Some(z);
                    ooxml_ctx = Some(c);
                }
                Err(e) => open_err = Some(format!("{e:#}")),
            }
        }
        let styles = ooxml_ctx
            .as_ref()
            .map(|c| c.styles.clone())
            .unwrap_or_default();

        for spec in specs {
            if cancel.load(Ordering::Relaxed) {
                let _ = rebuild_combined_schema_views_from_catalog(&conn);
                bail!("Repair cancelled by user");
            }
            let sheet_id = spec.sheet_id;
            tracker.set_current(&new_wb_name, &spec.source_sheet_name);
            tracker.set_stage(
                ImportStage::ReadingExcelData,
                format!("Repairing {} :: {}...", new_wb_name, spec.source_sheet_name),
            );

            let (workbook_id, existing_has_hdr, existing_hs, existing_he, existing_col_cnt): (
                i64,
                bool,
                Option<u64>,
                Option<u64>,
                usize,
            ) = conn
                .query_row(
                    "SELECT workbook_id, has_header_row, header_start_row, header_end_row, column_count \
                     FROM _rustd_sheets WHERE sheet_id = ?",
                    params![sheet_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get::<_, Option<i64>>(2)?.map(|v| v.max(1) as u64),
                            r.get::<_, Option<i64>>(3)?.map(|v| v.max(1) as u64),
                            r.get::<_, i64>(4)?.max(0) as usize,
                        ))
                    },
                )
                .with_context(|| format!("sheet_id {sheet_id} not found in _rustd_sheets"))?;

            let saved_roles = load_existing_gl_roles(&conn, sheet_id);

            let sheet_err_or_plan: std::result::Result<SheetImportPlan, String> =
                if let Some(ref err) = open_err {
                    Err(err.clone())
                } else if let Some(sh_prev) = wb_prev
                    .sheets
                    .iter()
                    .find(|s| s.sheet_name == spec.source_sheet_name)
                    .or_else(|| {
                        wb_prev
                            .sheets
                            .iter()
                            .find(|s| s.sheet_name.eq_ignore_ascii_case(&spec.source_sheet_name))
                    })
                    .cloned()
                {
                    let mut plan = build_sheet_import_plan(
                        &source_path,
                        &new_wb_name,
                        wb_prev.date_system,
                        sh_prev,
                    );
                    if let Some(ref e) = plan.error {
                        Err(e.clone())
                    } else {
                        if existing_col_cnt > 0 {
                            plan.set_header_selection(
                                existing_has_hdr,
                                existing_hs,
                                existing_he,
                                "Preserved original header selection during repair".to_string(),
                            );
                        }
                        reapply_saved_gl_roles(&mut plan, &saved_roles);
                        Ok(plan)
                    }
                } else {
                    Err(format!(
                        "Worksheet '{}' not found inside {}",
                        spec.source_sheet_name,
                        source_path.display()
                    ))
                };

            let stage_dir = if output_format == OutputFormat::ShardedParquet {
                let d = shard_root
                    .join("sheets")
                    .join(format!("sheet_{sheet_id:06}_repair_tmp"));
                let _ = std::fs::remove_dir_all(&d);
                std::fs::create_dir_all(&d)?;
                d
            } else {
                let d = shard_root.join(format!("sheet_{sheet_id:06}"));
                std::fs::create_dir_all(&d)?;
                d
            };

            let stream_outcome = match sheet_err_or_plan {
                Ok(plan) => stream_sheet_into_parquet_chunks(
                    sheet_id,
                    workbook_id,
                    &source_path,
                    &new_wb_name,
                    &plan,
                    ooxml_zip.as_mut(),
                    ooxml_ctx.as_ref(),
                    &styles,
                    &stage_dir,
                    &config.perf,
                    cancel,
                    tracker,
                )
                .map_err(|e| format!("{e:#}")),
                Err(msg) => Err(msg),
            };

            match stream_outcome {
                Ok(mut sh) => {
                    tracker.set_stage(
                        ImportStage::FinalizingStorage,
                        format!("Updating DuckDB catalog for {} :: {}...", new_wb_name, sh.plan.sheet_name),
                    );
                    sh.plan.header_signature = compute_header_signature(
                        sh.plan.header_selection.has_header_row,
                        &sh.final_columns,
                    );

                    let mut backup_dir: Option<(PathBuf, PathBuf)> = None;
                    if output_format == OutputFormat::ShardedParquet {
                        let final_dir = shard_root
                            .join("sheets")
                            .join(format!("sheet_{sheet_id:06}"));
                        let bak_dir = shard_root
                            .join("sheets")
                            .join(format!("sheet_{sheet_id:06}_repair_bak"));
                        if bak_dir.exists() {
                            let _ = std::fs::remove_dir_all(&bak_dir);
                        }
                        if final_dir.exists() {
                            rename_with_windows_retry(&final_dir, &bak_dir).with_context(|| {
                                format!(
                                    "backing up existing shard {} before repair",
                                    final_dir.display()
                                )
                            })?;
                            backup_dir = Some((final_dir.clone(), bak_dir));
                        }
                        if let Err(err) = rename_with_windows_retry(&stage_dir, &final_dir) {
                            if let Some((ref fdir, ref bdir)) = backup_dir {
                                let _ = rename_with_windows_retry(bdir, fdir);
                            }
                            return Err(err).with_context(|| {
                                format!(
                                    "moving repaired shard {} -> {}",
                                    stage_dir.display(),
                                    final_dir.display()
                                )
                            });
                        }
                        sh.part_files = sh
                            .part_files
                            .into_iter()
                            .filter_map(|p| p.file_name().map(|n| final_dir.join(n)))
                            .collect();
                        sh.formula_part_files = sh
                            .formula_part_files
                            .into_iter()
                            .filter_map(|p| p.file_name().map(|n| final_dir.join(n)))
                            .collect();

                        // Write checkpoint atomically so future checkpoint resumes reuse repaired shard
                        let ckpt = SheetCheckpoint {
                            workbook_name: new_wb_name.clone(),
                            workbook_path: Some(source_path.display().to_string()),
                            sheet_name: sh.plan.sheet_name.clone(),
                            sheet_index: sh.plan.sheet_index,
                            file_size,
                            modified_secs,
                            header_signature: sh.plan.header_signature.clone(),
                            has_header_row: sh.plan.header_selection.has_header_row,
                            header_start_row: sh.plan.header_selection.header_start_row,
                            header_end_row: sh.plan.header_selection.header_end_row,
                            data_start_row: sh.plan.header_selection.data_start_row,
                            part_files: sh
                                .part_files
                                .iter()
                                .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_string))
                                .collect(),
                            formula_part_files: sh
                                .formula_part_files
                                .iter()
                                .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_string))
                                .collect(),
                            reconcile_input: sh.reconcile_input.clone(),
                            final_columns: sh.final_columns.clone(),
                            merged_cells: sh.merged_cells.clone(),
                            observed_rows: sh.observed_rows,
                            data_rows: sh.data_rows,
                            col_stats: sh.col_stats.clone(),
                        };
                        if let Ok(json) = serde_json::to_string(&ckpt) {
                            let tmp_c = final_dir.join(".checkpoint.json.tmp");
                            if std::fs::write(&tmp_c, json).is_ok() {
                                let _ = rename_with_windows_retry(
                                    &tmp_c,
                                    &final_dir.join(".checkpoint.json"),
                                );
                            }
                        }
                    }

                    let raw_name = format!("raw_sheet_{sheet_id:06}");
                    let data_view_name = format!("v_sheet_{sheet_id:06}");
                    let gl_view_name_old = format!("v_gl_analysis_sheet_{sheet_id:06}");

                    let db_swap_res: Result<u64> = (|| {
                        conn.execute_batch("BEGIN TRANSACTION;")?;
                        conn.execute_batch(&format!(
                            "DROP VIEW IF EXISTS \"{gl_view_name_old}\"; \
                             DROP VIEW IF EXISTS \"{data_view_name}\";"
                        ))?;
                        drop_raw_relation_if_exists(&conn, &raw_name)?;

                        let mut parquet_glob: Option<String> = None;
                        if sh.part_files.is_empty() {
                            create_empty_raw_sheet_table(&conn, &raw_name, &sh.final_columns)?;
                        } else {
                            let file_list_sql = sh
                                .part_files
                                .iter()
                                .map(|p| format!("'{}'", duckdb_path_literal(p)))
                                .collect::<Vec<_>>()
                                .join(", ");
                            if output_format == OutputFormat::ShardedParquet {
                                parquet_glob = Some(format!("[{file_list_sql}]"));
                                conn.execute_batch(&format!(
                                    "CREATE VIEW \"{raw_name}\" AS SELECT * FROM read_parquet([{file_list_sql}], union_by_name=true);"
                                ))
                                .with_context(|| format!("mounting repaired Parquet view {raw_name}"))?;
                            } else {
                                conn.execute_batch(&format!(
                                    "CREATE TABLE \"{raw_name}\" AS SELECT * FROM read_parquet([{file_list_sql}], union_by_name=true) ORDER BY _row_id;"
                                ))
                                .with_context(|| format!("loading repaired Parquet into {raw_name}"))?;
                            }
                        }
                        conn.execute_batch(&format!(
                            "CREATE VIEW \"{data_view_name}\" AS SELECT * FROM \"{raw_name}\" WHERE _row_kind = 'data';"
                        ))?;

                        // Delete old catalog rows for this sheet_id
                        conn.execute("DELETE FROM _rustd_columns WHERE sheet_id = ?", params![sheet_id])?;
                        conn.execute("DELETE FROM _rustd_formulas WHERE sheet_id = ?", params![sheet_id])?;
                        conn.execute("DELETE FROM _rustd_merged_cells WHERE sheet_id = ?", params![sheet_id])?;
                        conn.execute("DELETE FROM _rustd_sheets WHERE sheet_id = ?", params![sheet_id])?;
                        conn.execute("DELETE FROM _rustd_audit_sheets WHERE sheet_id = ?", params![sheet_id])?;

                        if !sh.formula_part_files.is_empty() {
                            let f_list_sql = sh
                                .formula_part_files
                                .iter()
                                .map(|p| format!("'{}'", duckdb_path_literal(p)))
                                .collect::<Vec<_>>()
                                .join(", ");
                            conn.execute_batch(&format!(
                                "INSERT INTO _rustd_formulas \
                                 SELECT {}::BIGINT AS sheet_id, excel_row, col_pos, formula_expr, formula_kind, cached_value, cached_type \
                                 FROM read_parquet([{f_list_sql}]);",
                                sheet_id
                            ))
                            .context("loading repaired formulas")?;
                        }

                        if !sh.merged_cells.is_empty() {
                            let mut mapp = conn.appender("_rustd_merged_cells")?;
                            for m in &sh.merged_cells {
                                mapp.append_row(params![
                                    sheet_id,
                                    m.start_row as i64,
                                    m.start_col as i64,
                                    m.end_row as i64,
                                    m.end_col as i64,
                                    m.ref_str,
                                ])?;
                            }
                            mapp.flush()?;
                        }

                        let gl_view_name = create_optional_gl_view_if_mapped(
                            &conn,
                            sheet_id,
                            &data_view_name,
                            &sh.final_columns,
                        )?;
                        insert_sheet_and_column_metadata(
                            &conn,
                            &sh,
                            &raw_name,
                            &data_view_name,
                            gl_view_name.as_deref(),
                            parquet_glob.as_deref(),
                        )?;

                        // Update workbook path/fingerprint metadata if no other FAIL sheets on this workbook still point to old path
                        let other_fails: i64 = conn
                            .query_row(
                                "SELECT COUNT(*) FROM _rustd_sheets WHERE workbook_id = ? AND sheet_id != ? AND validation_status = 'FAIL'",
                                params![workbook_id, sheet_id],
                                |r| r.get(0),
                            )
                            .unwrap_or(0);
                        if other_fails == 0 {
                            conn.execute(
                                "UPDATE _rustd_workbooks SET filename = ?, file_path = ?, file_size = ?, modified_secs = ? WHERE workbook_id = ?",
                                params![
                                    new_wb_name,
                                    source_path.display().to_string(),
                                    file_size as i64,
                                    modified_secs as i64,
                                    workbook_id,
                                ],
                            )?;
                        }

                        tracker.set_stage(
                            ImportStage::ValidatingData,
                            format!("Reconciling {} :: {}...", new_wb_name, sh.plan.sheet_name),
                        );
                        let rec = reconcile_sheet(&conn, &sh.reconcile_input)?;
                        persist_audit_record(&conn, &rec)?;
                        conn.execute(
                            "UPDATE _rustd_sheets SET validation_status = ? WHERE sheet_id = ?",
                            params![rec.validation_status.as_str(), sheet_id],
                        )?;
                        conn.execute_batch("COMMIT;")?;
                        Ok(rec.imported_row_count)
                    })();

                    match db_swap_res {
                        Ok(rows_cnt) => {
                            if let Some((_, bdir)) = backup_dir {
                                let _ = std::fs::remove_dir_all(bdir);
                            }
                            repaired_rows_total += rows_cnt;
                        }
                        Err(err) => {
                            let _ = conn.execute_batch("ROLLBACK;");
                            if let Some((fdir, bdir)) = backup_dir {
                                if fdir.exists() {
                                    let _ = std::fs::remove_dir_all(&fdir);
                                }
                                let _ = rename_with_windows_retry(&bdir, &fdir);
                            }
                            return Err(err);
                        }
                    }
                }
                Err(err_msg) => {
                    if output_format == OutputFormat::ShardedParquet {
                        let _ = std::fs::remove_dir_all(&stage_dir);
                    }
                    let mismatch_json =
                        serde_json::to_string(&vec![format!("Import failed: {err_msg}")])
                            .unwrap_or_else(|_| "[]".to_string());
                    conn.execute(
                        "UPDATE _rustd_sheets SET import_error = ?, validation_status = 'FAIL' WHERE sheet_id = ?",
                        params![err_msg, sheet_id],
                    )?;
                    conn.execute(
                        "UPDATE _rustd_audit_sheets SET import_error = ?, mismatches_json = ?, validation_status = 'FAIL' WHERE sheet_id = ?",
                        params![err_msg, mismatch_json, sheet_id],
                    )?;
                }
            }
            tracker.completed_worksheets.fetch_add(1, Ordering::Relaxed);
        }
        tracker.completed_workbooks.fetch_add(1, Ordering::Relaxed);
    }

    let _ = rebuild_combined_schema_views_from_catalog(&conn)?;

    let fail_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM _rustd_audit_sheets WHERE validation_status = 'FAIL'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let warn_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM _rustd_audit_sheets WHERE validation_status = 'WARNING'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let meta_status = if fail_cnt > 0 {
        "COMPLETE_WITH_ERRORS"
    } else if warn_cnt > 0 {
        "COMPLETE_WITH_WARNINGS"
    } else {
        "COMPLETE"
    };
    conn.execute(
        "INSERT OR REPLACE INTO _rustd_meta VALUES ('import_status', ?)",
        params![meta_status],
    )?;
    conn.execute_batch("CHECKPOINT;")?;

    let mut report = crate::db::load_saved_audit_report(&conn, &config.db_path)?
        .ok_or_else(|| anyhow::anyhow!("Audit report missing after repair"))?;
    let elapsed = tracker.start.elapsed().as_secs_f64().max(0.001);
    report.elapsed_secs = elapsed;
    report.rows_per_sec = (repaired_rows_total as f64) / elapsed;
    if output_format == OutputFormat::ShardedParquet {
        write_sharded_manifest(&shard_root, &config.db_path, &report.sheets);
    }
    Ok(report)
}

fn drop_all_combined_views(conn: &Connection) -> Result<()> {
    let mut views = BTreeSet::<String>::new();
    if let Ok(mut stmt) = conn.prepare("SELECT view_name FROM _rustd_schema_groups") {
        if let Ok(mut iter) = stmt.query([]) {
            while let Ok(Some(r)) = iter.next() {
                if let Ok(vn) = r.get::<_, String>(0) {
                    views.insert(vn);
                }
            }
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = 'main' AND table_type = 'VIEW' AND table_name LIKE 'v_combined_%'",
    ) {
        if let Ok(mut iter) = stmt.query([]) {
            while let Ok(Some(r)) = iter.next() {
                if let Ok(vn) = r.get::<_, String>(0) {
                    views.insert(vn);
                }
            }
        }
    }
    for vn in views {
        let escaped = vn.replace('"', "\"\"");
        let _ = conn.execute_batch(&format!("DROP VIEW IF EXISTS \"{escaped}\";"));
    }
    Ok(())
}

fn drop_raw_relation_if_exists(conn: &Connection, raw_name: &str) -> Result<()> {
    let tbl_type: Option<String> = conn
        .query_row(
            "SELECT table_type FROM information_schema.tables WHERE table_schema = 'main' AND table_name = ? LIMIT 1",
            params![raw_name],
            |r| r.get(0),
        )
        .ok();
    let escaped = raw_name.replace('"', "\"\"");
    match tbl_type.as_deref() {
        Some("VIEW") => conn.execute_batch(&format!("DROP VIEW IF EXISTS \"{escaped}\";"))?,
        Some(_) => conn.execute_batch(&format!("DROP TABLE IF EXISTS \"{escaped}\";"))?,
        None => {}
    }
    Ok(())
}

fn infer_sharded_root_from_sheets(conn: &Connection) -> Option<PathBuf> {
    let glob: Option<String> = conn
        .query_row(
            "SELECT parquet_glob FROM _rustd_sheets WHERE parquet_glob IS NOT NULL LIMIT 1",
            [],
            |r| r.get(0),
        )
        .ok()?;
    let g = glob?;
    let first_quote = g.find('\'')?;
    let rest = &g[first_quote + 1..];
    let second_quote = rest.find('\'')?;
    let part_path = PathBuf::from(&rest[..second_quote]);
    // part_path is <shard_root>/sheets/sheet_XXXXXX/part_0000.parquet
    part_path.parent()?.parent()?.parent().map(Path::to_path_buf)
}

fn load_existing_gl_roles(
    conn: &Connection,
    sheet_id: i64,
) -> Vec<(usize, String, Option<CanonicalCol>)> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT col_pos, display_header, optional_gl_role FROM _rustd_columns WHERE sheet_id = ? ORDER BY col_pos",
    ) {
        if let Ok(mut iter) = stmt.query(params![sheet_id]) {
            while let Ok(Some(r)) = iter.next() {
                if let (Ok(cp), Ok(hdr), Ok(role_str)) = (
                    r.get::<_, i64>(0),
                    r.get::<_, String>(1),
                    r.get::<_, Option<String>>(2),
                ) {
                    let role = role_str.as_deref().and_then(CanonicalCol::from_sql_name);
                    if role.is_some() {
                        out.push((cp.max(0) as usize, hdr, role));
                    }
                }
            }
        }
    }
    out
}

fn reapply_saved_gl_roles(
    plan: &mut SheetImportPlan,
    saved: &[(usize, String, Option<CanonicalCol>)],
) {
    if saved.is_empty() {
        return;
    }
    let mut used = std::collections::HashSet::new();
    for (cp, hdr, role_opt) in saved {
        let Some(role) = *role_opt else { continue };
        if let Some(col) = plan
            .columns
            .iter_mut()
            .find(|c| c.col_pos == *cp && c.display_header == *hdr)
        {
            if used.insert(role) {
                col.optional_gl_role = Some(role);
                col.optional_role_source = OptionalRoleSource::Manual;
            }
        }
    }
    for (_, hdr, role_opt) in saved {
        let Some(role) = *role_opt else { continue };
        if used.contains(&role) {
            continue;
        }
        if let Some(col) = plan
            .columns
            .iter_mut()
            .find(|c| c.display_header == *hdr && c.optional_gl_role.is_none())
        {
            if used.insert(role) {
                col.optional_gl_role = Some(role);
                col.optional_role_source = OptionalRoleSource::Manual;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header_detect::HeaderConfidence;
    use rust_xlsxwriter::Workbook;

    #[test]
    fn formats_duckdb_path_literals_including_unc_and_quotes() {
        let unc = Path::new(r"\\?\UNC\fileserver\share\O'Brien\part_0000.parquet");
        assert_eq!(
            duckdb_path_literal(unc),
            "//fileserver/share/O''Brien/part_0000.parquet"
        );
        let local = Path::new(r"\\?\C:\Users\audit\test's.parquet");
        assert_eq!(
            duckdb_path_literal(local),
            "C:/Users/audit/test''s.parquet"
        );
    }

    #[test]
    fn checkpoint_resume_rejects_different_workbook_or_sheet_with_same_size_and_sig() {
        let dir = std::env::temp_dir().join(format!("rustd_ckpt_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let part_file = dir.join("part_0000.parquet");
        std::fs::write(&part_file, b"PAR1").unwrap();

        let rec_in = SheetReconcileInput {
            sheet_id: 1,
            workbook_name: "wb_a.xlsx".into(),
            workbook_path: Some(dir.join("wb_a.xlsx")),
            sheet_name: "Jan".into(),
            sheet_index: 0,
            raw_table_name: "raw_sheet_000001".into(),
            declared_dimension: None,
            observed_dimension: None,
            original_row_count: 1,
            data_row_count: 1,
            original_col_count: 1,
            original_non_empty_cells: 1,
            original_string_cells: 1,
            original_number_cells: 0,
            original_date_cells: 0,
            original_bool_cells: 0,
            original_error_cells: 0,
            original_formula_cells: 0,
            col_internal_ids: vec!["col_0001".into()],
            sample_checks: Vec::new(),
            unsupported_features: Vec::new(),
            conversion_warnings: Vec::new(),
            import_error: None,
            reused_cached_shard: false,
        };

        let ckpt = SheetCheckpoint {
            workbook_name: "wb_a.xlsx".into(),
            workbook_path: Some(dir.join("wb_a.xlsx").display().to_string()),
            sheet_name: "Jan".into(),
            sheet_index: 0,
            file_size: 4096,
            modified_secs: 1700000000,
            header_signature: "{\"has_header_row\":true,\"headers\":[\"A\"]}".into(),
            has_header_row: true,
            header_start_row: Some(1),
            header_end_row: Some(1),
            data_start_row: 2,
            part_files: vec!["part_0000.parquet".into()],
            formula_part_files: Vec::new(),
            reconcile_input: rec_in,
            final_columns: Vec::new(),
            merged_cells: Vec::new(),
            observed_rows: 1,
            data_rows: 1,
            col_stats: Vec::new(),
        };
        let ckpt_path = dir.join(".checkpoint.json");
        std::fs::write(&ckpt_path, serde_json::to_string(&ckpt).unwrap()).unwrap();

        let make_plan = |wb_name: &str, wb_path: PathBuf, sheet_name: &str| SheetImportPlan {
            workbook_path: wb_path,
            workbook_name: wb_name.into(),
            date_system: DateSystem::Date1900,
            sheet_index: 0,
            sheet_name: sheet_name.into(),
            sheet_state: "visible".into(),
            declared_dimension: None,
            declared_rows: None,
            declared_cols: None,
            preview_rows: Vec::new(),
            merged_cells: Vec::new(),
            max_col_seen_in_preview: 1,
            header_selection: HeaderSelection {
                has_header_row: true,
                header_start_row: Some(1),
                header_end_row: Some(1),
                data_start_row: 2,
                confidence: HeaderConfidence::High,
                reason: "test".into(),
            },
            columns: Vec::new(),
            header_signature: "{\"has_header_row\":true,\"headers\":[\"A\"]}".into(),
            unsupported_features: Vec::new(),
            error: None,
        };

        // Exact match succeeds
        let same_plan = make_plan("wb_a.xlsx", dir.join("wb_a.xlsx"), "Jan");
        assert!(try_resume_checkpoint(
            &ckpt_path,
            &dir,
            1,
            1,
            &same_plan,
            4096,
            1700000000
        )
        .is_some());

        // Different workbook with identical size/mtime/header_signature must NOT reuse wb_a's shard
        let other_wb_plan = make_plan("wb_b.xlsx", dir.join("wb_b.xlsx"), "Jan");
        assert!(try_resume_checkpoint(
            &ckpt_path,
            &dir,
            1,
            1,
            &other_wb_plan,
            4096,
            1700000000
        )
        .is_none());

        // Different sheet name must NOT reuse Jan's shard
        let other_sheet_plan = make_plan("wb_a.xlsx", dir.join("wb_a.xlsx"), "Feb");
        assert!(try_resume_checkpoint(
            &ckpt_path,
            &dir,
            1,
            1,
            &other_sheet_plan,
            4096,
            1700000000
        )
        .is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_duckdb_file_preserves_existing_db_if_staging_missing() {
        let dir = std::env::temp_dir().join(format!("rustd_replace_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let final_db = dir.join("dataset.duckdb");
        let missing_tmp = dir.join("does_not_exist.duckdb");
        std::fs::write(&final_db, b"EXISTING_DB_BYTES").unwrap();

        let err = replace_duckdb_file(&missing_tmp, &final_db).unwrap_err();
        let _ = err;
        // Rollback must preserve original DB intact
        assert_eq!(std::fs::read(&final_db).unwrap(), b"EXISTING_DB_BYTES");

        let valid_tmp = dir.join("new.duckdb");
        std::fs::write(&valid_tmp, b"NEW_DB_BYTES").unwrap();
        replace_duckdb_file(&valid_tmp, &final_db).unwrap();
        assert_eq!(std::fs::read(&final_db).unwrap(), b"NEW_DB_BYTES");
        assert!(!valid_tmp.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_sharded_sheet_updates_manifest_and_rebuilds_combined_views() {
        let dir = std::env::temp_dir().join(format!("rustd_repair_shard_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let in_dir = dir.join("in");
        std::fs::create_dir_all(&in_dir).unwrap();

        // Workbook 1: valid
        let wb1 = in_dir.join("wb1.xlsx");
        {
            let mut wb = Workbook::new();
            let ws = wb.add_worksheet();
            ws.set_name("Data").unwrap();
            ws.write_string(0, 0, "ID").unwrap();
            ws.write_string(0, 1, "AMT").unwrap();
            ws.write_string(1, 0, "1").unwrap();
            ws.write_number(1, 1, 10.0).unwrap();
            wb.save(&wb1).unwrap();
        }
        // Workbook 2: initially corrupted
        let wb2 = in_dir.join("wb2.xlsx");
        std::fs::write(&wb2, b"CORRUPT").unwrap();

        let out_db = dir.join("dataset.duckdb");
        let cancel = Arc::new(AtomicBool::new(false));
        let cfg = IngestConfig {
            input_dir: in_dir.clone(),
            output_path: out_db.clone(),
            output_format: OutputFormat::ShardedParquet,
            sharded_parquet_dir: None,
            resume_from_checkpoints: true,
            sheet_plans: None,
            perf: PerformanceConfig {
                max_workers: 2,
                batch_size: 512,
                parquet_chunk_rows: 1000,
                duckdb_memory_limit_mb: 512,
                compression: ParquetCompression::Zstd,
                parquet_row_group_size: 10_000,
                use_parquet_staging_for_duckdb: true,
            },
        };
        let initial = run_lossless_ingest(cfg, Arc::clone(&cancel), |_| {}).unwrap();
        assert_eq!(initial.overall_status, ValidationStatus::Fail);
        let failed_sheet = initial
            .sheets
            .iter()
            .find(|s| s.validation_status == ValidationStatus::Fail)
            .unwrap();

        // Repair with a valid replacement workbook matching wb1's schema
        let wb2_good = dir.join("wb2_good.xlsx");
        {
            let mut wb = Workbook::new();
            let ws = wb.add_worksheet();
            ws.set_name("Data").unwrap();
            ws.write_string(0, 0, "ID").unwrap();
            ws.write_string(0, 1, "AMT").unwrap();
            ws.write_string(1, 0, "2").unwrap();
            ws.write_number(1, 1, 25.0).unwrap();
            wb.save(&wb2_good).unwrap();
        }

        let repaired = repair_sheets_in_db(
            RepairConfig {
                db_path: out_db.clone(),
                repairs: vec![SheetRepairSpec {
                    sheet_id: failed_sheet.sheet_id,
                    source_path: wb2_good,
                    source_sheet_name: "Data".into(),
                }],
                perf: PerformanceConfig::default_for_32gb(),
            },
            cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(repaired.overall_status, ValidationStatus::Pass);
        assert_eq!(repaired.schema_groups.len(), 1);

        let manifest_path = default_sharded_dir_for(&out_db).join("manifest.json");
        let manifest_txt = std::fs::read_to_string(&manifest_path).unwrap();
        let manifest: ShardedManifest = serde_json::from_str(&manifest_txt).unwrap();
        assert!(manifest
            .sheets
            .iter()
            .all(|s| s.validation_status == ValidationStatus::Pass));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
