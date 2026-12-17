use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use rustd::audit::ValidationStatus;
use rustd::benchmark::run_benchmark_suite;
use rustd::ingest::{run_lossless_ingest, IngestConfig, OutputFormat, PerformanceConfig};
use rustd::sample_gen::generate_sample_dataset;
use rustd::ui::app::RustdApp;

fn print_usage() {
    println!(
        "rustd v{} — Lossless Excel Viewer & Audit Workbench (DuckDB + Parquet)

USAGE:
    rustd                                              Launch desktop GUI
    rustd --generate-sample [DIR] [ROWS_PER_SHEET]     Generate synthetic Excel test workbooks
    rustd --import [INPUT_DIR] [OUTPUT_DB] [--sharded] Run headless lossless Excel import & audit
    rustd --benchmark [MAX_SCALE]                      Run progressive throughput/query benchmarks
    rustd --help | -h                                  Show this help message
    rustd --version | -V                               Show version information",
        env!("CARGO_PKG_VERSION")
    );
}

fn parse_positive_usize(raw: &str, name: &str) -> Result<usize> {
    let val: usize = raw
        .parse()
        .with_context(|| format!("invalid {name} '{raw}' (expected positive integer)"))?;
    if val == 0 {
        bail!("{name} must be greater than 0");
    }
    Ok(val)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(cmd) = args.get(1).map(|s| s.as_str()) {
        match cmd {
            "--help" | "-h" => {
                print_usage();
                return Ok(());
            }
            "--version" | "-V" => {
                println!("rustd {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--generate-sample" => {
                let mut pos = Vec::new();
                for a in args.iter().skip(2) {
                    if a.starts_with('-') {
                        bail!("Unknown flag '{a}' for --generate-sample. Run with --help.");
                    }
                    pos.push(a.as_str());
                }
                if pos.len() > 2 {
                    bail!("Too many arguments for --generate-sample. Expected: --generate-sample [DIR] [ROWS_PER_SHEET]");
                }
                let dir = pos
                    .first()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("./gl_test_xlsx"));
                let rows_per_sheet = match pos.get(1) {
                    Some(raw) => parse_positive_usize(raw, "ROWS_PER_SHEET")?,
                    None => 250,
                };
                generate_sample_dataset(&dir, rows_per_sheet)
                    .with_context(|| format!("generating sample dataset in {}", dir.display()))?;
                println!(
                    "Generated synthetic Excel workbooks in {} ({} rows/base sheet)",
                    dir.display(),
                    rows_per_sheet
                );
                return Ok(());
            }
            "--import" => {
                let mut sharded = false;
                let mut pos = Vec::new();
                for a in args.iter().skip(2) {
                    if a == "--sharded" {
                        sharded = true;
                    } else if a.starts_with('-') {
                        bail!("Unknown flag '{a}' for --import. Run with --help.");
                    } else {
                        pos.push(a.as_str());
                    }
                }
                if pos.len() > 2 {
                    bail!("Too many arguments for --import. Expected: --import [INPUT_DIR] [OUTPUT_DB] [--sharded]");
                }
                let input_dir = pos
                    .first()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("./gl_test_xlsx"));
                let output_path = pos
                    .get(1)
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("./rustd_dataset.duckdb"));
                let cancel = Arc::new(AtomicBool::new(false));
                let cfg = IngestConfig {
                    input_dir,
                    output_path,
                    output_format: if sharded {
                        OutputFormat::ShardedParquet
                    } else {
                        OutputFormat::DuckDb
                    },
                    sharded_parquet_dir: None,
                    resume_from_checkpoints: true,
                    sheet_plans: None,
                    perf: PerformanceConfig::default_for_32gb(),
                };
                let report = run_lossless_ingest(cfg, cancel, |snap| {
                    println!(
                        "[{}] {}/{} sheets | {} rows | {:.0} rows/s",
                        snap.stage.label(),
                        snap.completed_worksheets,
                        snap.total_worksheets,
                        snap.rows_processed,
                        snap.rows_per_sec
                    );
                })?;
                println!("{}", report.to_plain_text());
                if report.cancelled
                    || report.fatal_error.is_some()
                    || report.overall_status == ValidationStatus::Fail
                {
                    bail!(
                        "Import completed with status {} (failed sheets: {})",
                        report.overall_status.as_str(),
                        report.failed_sheets
                    );
                }
                return Ok(());
            }
            "--benchmark" => {
                let mut pos = Vec::new();
                for a in args.iter().skip(2) {
                    if a.starts_with('-') {
                        bail!("Unknown flag '{a}' for --benchmark. Run with --help.");
                    }
                    pos.push(a.as_str());
                }
                if pos.len() > 1 {
                    bail!("Too many arguments for --benchmark. Expected: --benchmark [MAX_SCALE]");
                }
                let max_scale = match pos.first() {
                    Some(raw) => parse_positive_usize(raw, "MAX_SCALE")?,
                    None => 100_000,
                };
                let rows = run_benchmark_suite(max_scale)?;
                println!("\n=== BENCHMARK COMPLETE ({} runs) ===", rows.len());
                return Ok(());
            }
            other => {
                bail!("Unknown CLI argument '{other}'. Run with --help for usage.");
            }
        }
    }

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("rustd v4.1 — Lossless Excel Viewer & Audit Workbench (DuckDB + Parquet)")
            .with_inner_size([1440.0, 860.0])
            .with_min_inner_size([960.0, 600.0]),
        ..Default::default()
    };

    eframe::run_native(
        "rustd",
        options,
        Box::new(|cc| Ok(Box::new(RustdApp::new(cc)))),
    )
    .map_err(|e| anyhow::anyhow!("eframe failed: {e}"))?;

    Ok(())
}
