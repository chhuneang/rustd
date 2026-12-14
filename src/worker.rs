use duckdb::Connection;
use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use crate::db::{
    apply_cell_edits, export_filtered_csv, export_filtered_xlsx, is_writable_table,
    open_dataset_connection, query_distinct_values, query_range_stats, query_slice,
    query_summary, CellEdit, DistinctValueItem, GridFilter, SortSpec, SummaryStats,
};
use crate::grid_selection::{CellRange, SelectionStats};
use crate::ingest::format_file_size;
use crate::schema::{format_count, GlRow, GridColumn};

/// Requests sent from the UI thread to the background DuckDB query worker.
#[derive(Debug, Clone)]
pub enum WorkerRequest {
    OpenDb(PathBuf),
    CloseDb,
    QuerySummary {
        query_id: u64,
        filter: GridFilter,
    },
    QuerySlice {
        query_id: u64,
        filter: GridFilter,
        sort: Option<SortSpec>,
        offset: usize,
        limit: usize,
    },
    QueryDistinct {
        request_id: u64,
        col: GridColumn,
        filter: GridFilter,
        search: String,
    },
    QueryRangeStats {
        query_id: u64,
        range: CellRange,
        filter: GridFilter,
        sort: Option<SortSpec>,
    },
    ApplyEdits {
        edits: Vec<CellEdit>,
        is_undo: bool,
    },
    ExportCsv {
        filter: GridFilter,
        sort: Option<SortSpec>,
        path: PathBuf,
    },
    ExportXlsx {
        filter: GridFilter,
        sort: Option<SortSpec>,
        path: PathBuf,
    },
    Shutdown,
}

/// Responses sent from the background DuckDB worker back to the UI thread.
#[derive(Debug, Clone)]
pub enum WorkerResponse {
    DbOpened {
        path: PathBuf,
        is_writable: bool,
        result: Result<(), String>,
    },
    SummaryReady {
        query_id: u64,
        elapsed_ms: f64,
        result: Result<SummaryStats, String>,
    },
    SliceReady {
        query_id: u64,
        offset: usize,
        elapsed_ms: f64,
        rows: Vec<GlRow>,
        error: Option<String>,
    },
    DistinctReady {
        request_id: u64,
        col: GridColumn,
        result: Result<Vec<DistinctValueItem>, String>,
    },
    RangeStatsReady {
        query_id: u64,
        range: CellRange,
        result: Result<SelectionStats, String>,
    },
    EditsApplied {
        count: usize,
        is_undo: bool,
        result: Result<(), String>,
    },
    ExportDone {
        kind: &'static str,
        path: PathBuf,
        result: Result<String, String>,
    },
}

/// Handle to the background DuckDB query thread.
pub struct DbWorker {
    tx: Sender<WorkerRequest>,
    rx: Receiver<WorkerResponse>,
    handle: Option<JoinHandle<()>>,
}

impl DbWorker {
    pub fn spawn(ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<WorkerRequest>();
        let (resp_tx, resp_rx) = mpsc::channel::<WorkerResponse>();

        let handle = thread::spawn(move || worker_loop(req_rx, resp_tx, ctx));
        Self {
            tx: req_tx,
            rx: resp_rx,
            handle: Some(handle),
        }
    }

    pub fn send(&self, req: WorkerRequest) {
        let _ = self.tx.send(req);
    }

    pub fn try_recv(&self) -> Option<WorkerResponse> {
        self.rx.try_recv().ok()
    }
}

impl Drop for DbWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerRequest::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn worker_loop(
    req_rx: Receiver<WorkerRequest>,
    resp_tx: Sender<WorkerResponse>,
    ctx: egui::Context,
) {
    let mut conn: Option<Connection> = None;

    while let Ok(first) = req_rx.recv() {
        let mut pending = vec![first];
        while let Ok(more) = req_rx.try_recv() {
            pending.push(more);
        }

        let mut shutdown = false;
        let mut close_db = false;
        let mut open_db: Option<PathBuf> = None;
        let mut latest_summary: Option<(u64, GridFilter)> = None;
        let mut latest_slice: Option<(u64, GridFilter, Option<SortSpec>, usize, usize)> = None;
        let mut latest_distinct: Option<(u64, GridColumn, GridFilter, String)> = None;
        let mut latest_range_stats: Option<(u64, CellRange, GridFilter, Option<SortSpec>)> = None;
        let mut edits_queue: Vec<(Vec<CellEdit>, bool)> = Vec::new();
        let mut exports: Vec<WorkerRequest> = Vec::new();

        for req in pending {
            match req {
                WorkerRequest::Shutdown => shutdown = true,
                WorkerRequest::CloseDb => {
                    close_db = true;
                    open_db = None;
                    latest_summary = None;
                    latest_slice = None;
                    latest_distinct = None;
                    latest_range_stats = None;
                }
                WorkerRequest::OpenDb(p) => {
                    close_db = false;
                    open_db = Some(p);
                }
                WorkerRequest::QuerySummary { query_id, filter } => {
                    latest_summary = Some((query_id, filter));
                }
                WorkerRequest::QuerySlice {
                    query_id,
                    filter,
                    sort,
                    offset,
                    limit,
                } => {
                    latest_slice = Some((query_id, filter, sort, offset, limit));
                }
                WorkerRequest::QueryDistinct {
                    request_id,
                    col,
                    filter,
                    search,
                } => {
                    latest_distinct = Some((request_id, col, filter, search));
                }
                WorkerRequest::QueryRangeStats {
                    query_id,
                    range,
                    filter,
                    sort,
                } => {
                    latest_range_stats = Some((query_id, range, filter, sort));
                }
                WorkerRequest::ApplyEdits { edits, is_undo } => {
                    edits_queue.push((edits, is_undo));
                }
                e @ (WorkerRequest::ExportCsv { .. } | WorkerRequest::ExportXlsx { .. }) => {
                    exports.push(e);
                }
            }
        }

        if shutdown {
            break;
        }

        if close_db {
            conn = None;
        }

        if let Some(path) = open_db {
            conn = None;
            let mut writable = false;
            let res = open_dataset_connection(&path)
                .map(|c| {
                    writable = is_writable_table(&c);
                    conn = Some(c);
                })
                .map_err(|e| format!("{e:#}"));
            let _ = resp_tx.send(WorkerResponse::DbOpened {
                path,
                is_writable: writable,
                result: res,
            });
            ctx.request_repaint();
        }

        for (edits, is_undo) in edits_queue {
            let (count, result) = match conn.as_ref() {
                Some(c) => match apply_cell_edits(c, &edits) {
                    Ok(n) => (n, Ok(())),
                    Err(e) => (0, Err(format!("{e:#}"))),
                },
                None => (0, Err("No dataset open".to_string())),
            };
            let _ = resp_tx.send(WorkerResponse::EditsApplied {
                count,
                is_undo,
                result,
            });
            ctx.request_repaint();
        }

        if let Some((query_id, filter)) = latest_summary {
            let (elapsed_ms, result) = match conn.as_ref() {
                Some(c) => match query_summary(c, &filter) {
                    Ok(res) => (res.elapsed_ms, Ok(res.stats)),
                    Err(e) => (0.0, Err(format!("{e:#}"))),
                },
                None => (0.0, Err("No DuckDB/Parquet dataset open".to_string())),
            };
            let _ = resp_tx.send(WorkerResponse::SummaryReady {
                query_id,
                elapsed_ms,
                result,
            });
            ctx.request_repaint();
        }

        if let Some((query_id, filter, sort, offset, limit)) = latest_slice {
            let msg = match conn.as_ref() {
                Some(c) => match query_slice(c, &filter, sort, offset, limit) {
                    Ok(res) => WorkerResponse::SliceReady {
                        query_id,
                        offset,
                        elapsed_ms: res.elapsed_ms,
                        rows: res.rows,
                        error: None,
                    },
                    Err(e) => WorkerResponse::SliceReady {
                        query_id,
                        offset,
                        elapsed_ms: 0.0,
                        rows: Vec::new(),
                        error: Some(format!("{e:#}")),
                    },
                },
                None => WorkerResponse::SliceReady {
                    query_id,
                    offset,
                    elapsed_ms: 0.0,
                    rows: Vec::new(),
                    error: Some("No DuckDB/Parquet dataset open".to_string()),
                },
            };
            let _ = resp_tx.send(msg);
            ctx.request_repaint();
        }

        if let Some((request_id, col, filter, search)) = latest_distinct {
            let result = match conn.as_ref() {
                Some(c) => query_distinct_values(c, &filter, col, &search, 200)
                    .map_err(|e| format!("{e:#}")),
                None => Err("No dataset open".to_string()),
            };
            let _ = resp_tx.send(WorkerResponse::DistinctReady {
                request_id,
                col,
                result,
            });
            ctx.request_repaint();
        }

        if let Some((query_id, range, filter, sort)) = latest_range_stats {
            let result = match conn.as_ref() {
                Some(c) => query_range_stats(c, &filter, sort, range)
                    .map_err(|e| format!("{e:#}")),
                None => Err("No dataset open".to_string()),
            };
            let _ = resp_tx.send(WorkerResponse::RangeStatsReady {
                query_id,
                range,
                result,
            });
            ctx.request_repaint();
        }

        for exp in exports {
            match exp {
                WorkerRequest::ExportCsv { filter, sort, path } => {
                    let result = match conn.as_ref() {
                        Some(c) => export_filtered_csv(c, &filter, sort, &path)
                            .map(|rows| {
                                let size = std::fs::metadata(&path)
                                    .map(|m| format!(" ({})", format_file_size(m.len())))
                                    .unwrap_or_default();
                                format!(
                                    "Saved to device{size}: {} rows -> {}",
                                    format_count(rows as i64),
                                    path.display()
                                )
                            })
                            .map_err(|e| format!("{e:#}")),
                        None => Err("No dataset open".to_string()),
                    };
                    let _ = resp_tx.send(WorkerResponse::ExportDone {
                        kind: "CSV",
                        path,
                        result,
                    });
                    ctx.request_repaint();
                }
                WorkerRequest::ExportXlsx { filter, sort, path } => {
                    let result = match conn.as_ref() {
                        Some(c) => export_filtered_xlsx(c, &filter, sort, &path)
                            .map(|(rows, truncated)| {
                                let size = std::fs::metadata(&path)
                                    .map(|m| format!(" ({})", format_file_size(m.len())))
                                    .unwrap_or_default();
                                if truncated {
                                    format!(
                                        "Saved to device{size}: {} rows (Excel 1,048,575-row limit) -> {}",
                                        format_count(rows as i64),
                                        path.display()
                                    )
                                } else {
                                    format!(
                                        "Saved to device{size}: {} rows -> {}",
                                        format_count(rows as i64),
                                        path.display()
                                    )
                                }
                            })
                            .map_err(|e| format!("{e:#}")),
                        None => Err("No dataset open".to_string()),
                    };
                    let _ = resp_tx.send(WorkerResponse::ExportDone {
                        kind: "XLSX",
                        path,
                        result,
                    });
                    ctx.request_repaint();
                }
                _ => {}
            }
        }
    }
}
