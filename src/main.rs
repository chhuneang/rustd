use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use rustd::benchmark::run_benchmark_suite;
use rustd::ingest::{run_lossless_ingest, IngestConfig, OutputFormat, PerformanceConfig};
use rustd::sample_gen::generate_sample_dataset;
use rustd::ui::app::RustdApp;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("--generate-sample") => {
            let dir = args
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("./gl_test_xlsx"));
            let rows_per_sheet: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(250);
            generate_sample_dataset(&dir, rows_per_sheet)
                .with_context(|| format!("generating sample dataset in {}", dir.display()))?;
            println!(
                "Generated synthetic Excel workbooks in {} ({} rows/base sheet)",
                dir.display(),
                rows_per_sheet
            );
            return Ok(());
        }
        Some("--import") => {
            let input_dir = args
                .get(2)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("./gl_test_xlsx"));
            let output_path = args
                .get(3)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("./rustd_dataset.duckdb"));
            let sharded = args.iter().any(|a| a == "--sharded");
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
            return Ok(());
        }
        Some("--benchmark") => {
            let max_scale: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(100_000);
            let rows = run_benchmark_suite(max_scale)?;
            println!("\n=== BENCHMARK COMPLETE ({} runs) ===", rows.len());
            return Ok(());
        }
        _ => {}
    }

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("rustd — Lossless Excel Viewer & Audit Workbench (DuckDB + Parquet)")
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
