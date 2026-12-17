use anyhow::{Context, Result};
use rust_xlsxwriter::Workbook;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use crate::db::{
    open_dataset_connection, query_dataset_slice, query_dataset_summary, GridFilter,
    ManualTotalsRequest, SortSpec,
};
use crate::ingest::{
    format_file_size, run_lossless_ingest, IngestConfig, OutputFormat, ParquetCompression,
    PerformanceConfig,
};
use crate::mem_info::current_rss_bytes;
use crate::schema::ActiveDatasetTarget;

#[derive(Debug, Clone)]
pub struct BenchmarkRowResult {
    pub label: String,
    pub rows: u64,
    pub workers: usize,
    pub chunk_rows: usize,
    pub compression: String,
    pub mode: String,
    pub elapsed_secs: f64,
    pub rows_per_sec: f64,
    pub output_bytes: u64,
    pub peak_rss_bytes: Option<u64>,
    pub query_summary_ms: f64,
    pub query_slice_ms: f64,
    pub query_sort_ms: f64,
    pub status: String,
}

/// Generates synthetic multi-sheet Excel workbooks totaling `total_rows` across `sheets_count`.
pub fn generate_benchmark_workbooks(
    dir: &Path,
    total_rows: usize,
    sheets_count: usize,
) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let sheets_count = sheets_count.max(1);
    let per_sheet = total_rows / sheets_count;
    let mut remaining = total_rows;
    let sheets_per_wb = 2usize;
    let wb_count = sheets_count.div_ceil(sheets_per_wb);

    for wb_idx in 0..wb_count {
        if total_rows > 0 && remaining == 0 {
            break;
        }
        let path = dir.join(format!("bench_wb_{wb_idx:03}.xlsx"));
        let mut wb = Workbook::new();
        let mut added_any = false;
        for local_s in 0..sheets_per_wb {
            let global_s = wb_idx * sheets_per_wb + local_s;
            if global_s >= sheets_count || (total_rows > 0 && remaining == 0) {
                break;
            }
            let n = if global_s == sheets_count - 1 {
                remaining
            } else {
                per_sheet.min(remaining)
            };
            remaining -= n;

            let ws = wb.add_worksheet();
            added_any = true;
            ws.set_name(format!("GL_Part_{global_s:02}"))?;
            let headers = [
                "TRN_DT",
                "TRN_REF_NO",
                "AC_NO",
                "AC_DESC",
                "CCY",
                "LCY_AMOUNT",
                "FCY_AMOUNT",
                "USER_ID",
                "AUTH_ID",
                "NARRATION",
            ];
            for (c, h) in headers.iter().enumerate() {
                ws.write_string(0, c as u16, *h)?;
            }
            for r in 0..n {
                let row1 = (r + 1) as u32;
                let ref_no = format!("REF-{global_s:02}-{r:07}");
                let ac_no = if r % 2 == 0 { "00101000" } else { "00400250" };
                let amt = ((r % 10_000) as f64) * 1.25 + 0.01;
                ws.write_string(row1, 0, "2025-03-15")?;
                ws.write_string(row1, 1, &ref_no)?;
                ws.write_string(row1, 2, ac_no)?;
                ws.write_string(row1, 3, "Synthetic Audit Account")?;
                ws.write_string(row1, 4, if r % 3 == 0 { "EUR" } else { "USD" })?;
                ws.write_number(row1, 5, amt)?;
                ws.write_number(row1, 6, amt * 1.08)?;
                ws.write_string(row1, 7, "MAKER01")?;
                ws.write_string(row1, 8, "CHECK02")?;
                ws.write_string(row1, 9, "Synthetic GL benchmark row")?;
            }
        }
        if added_any {
            wb.save(&path)
                .with_context(|| format!("saving benchmark workbook {}", path.display()))?;
        }
    }
    Ok(())
}

struct TempBenchDirGuard(std::path::PathBuf);

impl Drop for TempBenchDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs progressive benchmarks (up to `max_scale`: 10k, 100k, and optionally 500k/1M) and prints a markdown summary table.
pub fn run_benchmark_suite(max_scale: usize) -> Result<Vec<BenchmarkRowResult>> {
    let base = std::env::temp_dir().join(format!("rustd_bench_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base)?;
    let _guard = TempBenchDirGuard(base.clone());

    let mut scales = Vec::new();
    if max_scale < 10_000 {
        scales.push(max_scale.max(1));
    } else {
        scales.push(10_000);
        if max_scale >= 100_000 {
            scales.push(100_000);
        } else if max_scale > 10_000 {
            scales.push(max_scale);
        }
        if max_scale >= 500_000 {
            scales.push(500_000);
        }
        if max_scale >= 1_000_000 {
            scales.push(1_000_000);
        }
    }

    let mut results = Vec::new();
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    for scale in scales {
        let xlsx_dir = base.join(format!("xlsx_{scale}"));
        let t_gen = Instant::now();
        generate_benchmark_workbooks(&xlsx_dir, scale, 4)?;
        println!(
            "Generated {scale} rows across 4 sheets in {:.2}s",
            t_gen.elapsed().as_secs_f64()
        );

        let configs: Vec<(&str, OutputFormat, PerformanceConfig)> = if scale == 100_000 {
            vec![
                (
                    "DuckDB Direct (1w)",
                    OutputFormat::DuckDb,
                    PerformanceConfig {
                        max_workers: 1,
                        use_parquet_staging_for_duckdb: false,
                        ..PerformanceConfig::default_for_32gb()
                    },
                ),
                (
                    "DuckDB Parquet-Staged (2w, ZSTD)",
                    OutputFormat::DuckDb,
                    PerformanceConfig {
                        max_workers: 2,
                        compression: ParquetCompression::Zstd,
                        use_parquet_staging_for_duckdb: true,
                        ..PerformanceConfig::default_for_32gb()
                    },
                ),
                (
                    "DuckDB Parquet-Staged (max_w, ZSTD)",
                    OutputFormat::DuckDb,
                    PerformanceConfig {
                        max_workers: cpus.min(4),
                        compression: ParquetCompression::Zstd,
                        use_parquet_staging_for_duckdb: true,
                        ..PerformanceConfig::default_for_32gb()
                    },
                ),
                (
                    "DuckDB Parquet-Staged (batch=5k, chunk=50k)",
                    OutputFormat::DuckDb,
                    PerformanceConfig {
                        batch_size: 5_000,
                        parquet_chunk_rows: 50_000,
                        use_parquet_staging_for_duckdb: true,
                        ..PerformanceConfig::default_for_32gb()
                    },
                ),
                (
                    "Sharded Parquet (max_w, ZSTD)",
                    OutputFormat::ShardedParquet,
                    PerformanceConfig {
                        max_workers: cpus.min(4),
                        compression: ParquetCompression::Zstd,
                        ..PerformanceConfig::default_for_32gb()
                    },
                ),
                (
                    "Sharded Parquet (max_w, Snappy)",
                    OutputFormat::ShardedParquet,
                    PerformanceConfig {
                        max_workers: cpus.min(4),
                        compression: ParquetCompression::Snappy,
                        ..PerformanceConfig::default_for_32gb()
                    },
                ),
                (
                    "Sharded Parquet (max_w, Uncompressed)",
                    OutputFormat::ShardedParquet,
                    PerformanceConfig {
                        max_workers: cpus.min(4),
                        compression: ParquetCompression::Uncompressed,
                        ..PerformanceConfig::default_for_32gb()
                    },
                ),
            ]
        } else {
            vec![
                (
                    "DuckDB Parquet-Staged (ZSTD)",
                    OutputFormat::DuckDb,
                    PerformanceConfig::default_for_32gb(),
                ),
                (
                    "Sharded Parquet (ZSTD)",
                    OutputFormat::ShardedParquet,
                    PerformanceConfig::default_for_32gb(),
                ),
            ]
        };

        for (idx, (label, fmt, perf)) in configs.into_iter().enumerate() {
            let run_dir = base.join(format!("run_{scale}_{idx}"));
            let _ = std::fs::create_dir_all(&run_dir);
            let db_path = run_dir.join("out.duckdb");
            let shard_dir = run_dir.join("shards");
            let cancel = Arc::new(AtomicBool::new(false));

            let cfg = IngestConfig {
                input_dir: xlsx_dir.clone(),
                output_path: db_path.clone(),
                output_format: fmt,
                sharded_parquet_dir: if fmt == OutputFormat::ShardedParquet {
                    Some(shard_dir)
                } else {
                    None
                },
                resume_from_checkpoints: false,
                sheet_plans: None,
                perf: perf.clone(),
            };

            let report = run_lossless_ingest(cfg, cancel, |_| {})?;
            let (q_sum_ms, q_slice_ms, q_sort_ms) = benchmark_queries(&db_path)?;
            let peak_rss = report.peak_rss_bytes.or_else(current_rss_bytes);
            let rss_str = peak_rss
                .map(format_file_size)
                .unwrap_or_else(|| "N/A".to_string());
            let row = BenchmarkRowResult {
                label: format!("{scale} | {label}"),
                rows: report.total_rows,
                workers: perf.max_workers,
                chunk_rows: perf.parquet_chunk_rows,
                compression: perf.compression.sql_name().to_string(),
                mode: fmt.as_str().to_string(),
                elapsed_secs: report.elapsed_secs,
                rows_per_sec: report.rows_per_sec,
                output_bytes: report.output_bytes,
                peak_rss_bytes: peak_rss,
                query_summary_ms: q_sum_ms,
                query_slice_ms: q_slice_ms,
                query_sort_ms: q_sort_ms,
                status: report.overall_status.as_str().to_string(),
            };
            println!(
                "{} -> {:.2}s ({:.0} rows/s) | size {} | peak RSS {} | summary {:.1}ms | slice {:.1}ms | sort {:.1}ms | {}",
                row.label,
                row.elapsed_secs,
                row.rows_per_sec,
                format_file_size(row.output_bytes),
                rss_str,
                row.query_summary_ms,
                row.query_slice_ms,
                row.query_sort_ms,
                row.status
            );
            results.push(row);
            let _ = std::fs::remove_dir_all(&run_dir);
        }
        let _ = std::fs::remove_dir_all(&xlsx_dir);
    }

    println!("\n| Config | Rows | Workers | Chunk | Compression | Mode | Elapsed | Speed | Size | Peak RSS | Summary (ms) | Slice (ms) | Sort (ms) | Status |");
    println!("|---|---:|---:|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---|");
    for r in &results {
        let rss_str = r
            .peak_rss_bytes
            .map(format_file_size)
            .unwrap_or_else(|| "N/A".to_string());
        println!(
            "| {} | {} | {} | {} | {} | {} | {:.2}s | {:.0} rows/s | {} | {} | {:.1} | {:.1} | {:.1} | {} |",
            r.label,
            r.rows,
            r.workers,
            r.chunk_rows,
            r.compression,
            r.mode,
            r.elapsed_secs,
            r.rows_per_sec,
            format_file_size(r.output_bytes),
            rss_str,
            r.query_summary_ms,
            r.query_slice_ms,
            r.query_sort_ms,
            r.status,
        );
    }

    Ok(results)
}

fn benchmark_queries(db_path: &Path) -> Result<(f64, f64, f64)> {
    let (conn, cat) = open_dataset_connection(db_path)?;
    let target = if let Some(g) = cat.schema_groups.first() {
        ActiveDatasetTarget::CombinedGroup {
            group_id: g.group_id,
        }
    } else if let Some(s) = cat.sheets.first() {
        ActiveDatasetTarget::Sheet {
            sheet_id: s.sheet_id,
            raw_mode: false,
        }
    } else {
        return Ok((0.0, 0.0, 0.0));
    };

    let sum_res = query_dataset_summary(
        &conn,
        &cat,
        &target,
        &GridFilter::default(),
        &ManualTotalsRequest::default(),
    )?;
    let slice_res = query_dataset_slice(
        &conn,
        &cat,
        &target,
        0,
        10,
        &GridFilter::default(),
        None,
        5_000.min(sum_res.stats.row_count.max(0) as usize),
        100,
    )?;
    let sort_res = query_dataset_slice(
        &conn,
        &cat,
        &target,
        0,
        10,
        &GridFilter::default(),
        Some(&SortSpec {
            col_id: "col_0006".to_string(),
            ascending: false,
        }),
        0,
        100,
    )?;
    Ok((
        sum_res.elapsed_ms,
        slice_res.elapsed_ms,
        sort_res.elapsed_ms,
    ))
}
