use duckdb::Connection;
use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use crate::audit::ImportAuditReport;
use crate::db::{
    export_dataset_csv, export_dataset_parquet, export_dataset_xlsx, load_saved_audit_report,
    open_dataset_connection, query_cell_inspector, query_dataset_slice, query_dataset_summary,
    query_distinct_values, query_range_stats, run_readonly_sql_analysis, update_optional_gl_roles,
    DistinctValueItem, GridFilter, ManualTotalsRequest, SortSpec, SqlAnalysisResult, SummaryStats,
};
use crate::grid_selection::{CellRange, SelectionStats};
use crate::ingest::format_file_size;
use crate::schema::{
    format_count, ActiveDatasetTarget, CanonicalCol, CellInspectorInfo, DatasetCatalog,
    DynamicColumn, GridRow,
};

#[derive(Debug, Clone)]
pub enum WorkerRequest {
    OpenDb(PathBuf),
    CloseDb,
    CloseDbAndAck(Sender<()>),
    QuerySummary {
        query_id: u64,
        target: ActiveDatasetTarget,
        filter: GridFilter,
        manual_totals: ManualTotalsRequest,
    },
    QuerySlice {
        query_id: u64,
        target: ActiveDatasetTarget,
        col_slice_start: usize,
        col_slice_count: usize,
        filter: GridFilter,
        sort: Option<SortSpec>,
        offset: usize,
        limit: usize,
    },
    QueryDistinct {
        request_id: u64,
        target: ActiveDatasetTarget,
        col_id: String,
        filter: GridFilter,
        search: String,
    },
    QueryRangeStats {
        query_id: u64,
        target: ActiveDatasetTarget,
        range: CellRange,
        filter: GridFilter,
        sort: Option<SortSpec>,
    },
    QueryCellInspector {
        request_id: u64,
        target: ActiveDatasetTarget,
        excel_row: i64,
        col: DynamicColumn,
        raw_value: Option<String>,
        cell_types: String,
    },
    RunSqlAnalysis {
        request_id: u64,
        sql: String,
    },
    UpdateOptionalGlRoles {
        sheet_id: i64,
        roles: Vec<(String, Option<CanonicalCol>)>,
    },
    ExportCsv {
        target: ActiveDatasetTarget,
        filter: GridFilter,
        sort: Option<SortSpec>,
        path: PathBuf,
    },
    ExportXlsx {
        target: ActiveDatasetTarget,
        filter: GridFilter,
        sort: Option<SortSpec>,
        path: PathBuf,
    },
    ExportParquet {
        target: ActiveDatasetTarget,
        filter: GridFilter,
        sort: Option<SortSpec>,
        path: PathBuf,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum WorkerResponse {
    DbOpened {
        path: PathBuf,
        result: Result<DatasetCatalog, String>,
        saved_report: Option<Box<ImportAuditReport>>,
    },
    SummaryReady {
        query_id: u64,
        elapsed_ms: f64,
        result: Result<SummaryStats, String>,
    },
    SliceReady {
        query_id: u64,
        offset: usize,
        col_slice_start: usize,
        elapsed_ms: f64,
        rows: Vec<GridRow>,
        error: Option<String>,
    },
    DistinctReady {
        request_id: u64,
        col_id: String,
        result: Result<Vec<DistinctValueItem>, String>,
    },
    RangeStatsReady {
        query_id: u64,
        range: CellRange,
        result: Result<SelectionStats, String>,
    },
    CellInspectorReady {
        request_id: u64,
        result: Result<CellInspectorInfo, String>,
    },
    SqlAnalysisReady {
        request_id: u64,
        result: Result<SqlAnalysisResult, String>,
    },
    OptionalGlRolesUpdated {
        sheet_id: i64,
        result: Result<DatasetCatalog, String>,
    },
    ExportDone {
        kind: &'static str,
        path: PathBuf,
        result: Result<String, String>,
    },
}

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
    let mut catalog: Option<DatasetCatalog> = None;
    let mut opened_path: Option<PathBuf> = None;

    while let Ok(first) = req_rx.recv() {
        let mut pending = vec![first];
        while let Ok(more) = req_rx.try_recv() {
            pending.push(more);
        }

        type LatestSliceReq = (
            u64,
            ActiveDatasetTarget,
            usize,
            usize,
            GridFilter,
            Option<SortSpec>,
            usize,
            usize,
        );
        type LatestRangeStatsReq = (
            u64,
            ActiveDatasetTarget,
            CellRange,
            GridFilter,
            Option<SortSpec>,
        );
        type LatestInspectorReq = (
            u64,
            ActiveDatasetTarget,
            i64,
            DynamicColumn,
            Option<String>,
            String,
        );
        type RoleUpdateReq = (i64, Vec<(String, Option<CanonicalCol>)>);

        let mut shutdown = false;
        let mut close_db = false;
        let mut close_acks: Vec<Sender<()>> = Vec::new();
        let mut open_db: Option<PathBuf> = None;
        let mut latest_summary: Option<(u64, ActiveDatasetTarget, GridFilter, ManualTotalsRequest)> =
            None;
        let mut latest_slice: Option<LatestSliceReq> = None;
        let mut latest_distinct: Option<(u64, ActiveDatasetTarget, String, GridFilter, String)> =
            None;
        let mut latest_range_stats: Option<LatestRangeStatsReq> = None;
        let mut latest_inspector: Option<LatestInspectorReq> = None;
        let mut latest_sql: Option<(u64, String)> = None;
        let mut role_updates: Vec<RoleUpdateReq> = Vec::new();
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
                    latest_inspector = None;
                    latest_sql = None;
                }
                WorkerRequest::CloseDbAndAck(ack) => {
                    close_db = true;
                    close_acks.push(ack);
                    open_db = None;
                    latest_summary = None;
                    latest_slice = None;
                    latest_distinct = None;
                    latest_range_stats = None;
                    latest_inspector = None;
                    latest_sql = None;
                }
                WorkerRequest::OpenDb(p) => {
                    close_db = false;
                    open_db = Some(p);
                }
                WorkerRequest::QuerySummary {
                    query_id,
                    target,
                    filter,
                    manual_totals,
                } => {
                    latest_summary = Some((query_id, target, filter, manual_totals));
                }
                WorkerRequest::QuerySlice {
                    query_id,
                    target,
                    col_slice_start,
                    col_slice_count,
                    filter,
                    sort,
                    offset,
                    limit,
                } => {
                    latest_slice = Some((
                        query_id,
                        target,
                        col_slice_start,
                        col_slice_count,
                        filter,
                        sort,
                        offset,
                        limit,
                    ));
                }
                WorkerRequest::QueryDistinct {
                    request_id,
                    target,
                    col_id,
                    filter,
                    search,
                } => {
                    latest_distinct = Some((request_id, target, col_id, filter, search));
                }
                WorkerRequest::QueryRangeStats {
                    query_id,
                    target,
                    range,
                    filter,
                    sort,
                } => {
                    latest_range_stats = Some((query_id, target, range, filter, sort));
                }
                WorkerRequest::QueryCellInspector {
                    request_id,
                    target,
                    excel_row,
                    col,
                    raw_value,
                    cell_types,
                } => {
                    latest_inspector =
                        Some((request_id, target, excel_row, col, raw_value, cell_types));
                }
                WorkerRequest::RunSqlAnalysis { request_id, sql } => {
                    latest_sql = Some((request_id, sql));
                }
                WorkerRequest::UpdateOptionalGlRoles { sheet_id, roles } => {
                    role_updates.push((sheet_id, roles));
                }
                exp @ (WorkerRequest::ExportCsv { .. }
                | WorkerRequest::ExportXlsx { .. }
                | WorkerRequest::ExportParquet { .. }) => exports.push(exp),
            }
        }

        if shutdown {
            drop(conn);
            for ack in close_acks {
                let _ = ack.send(());
            }
            break;
        }

        if close_db || !close_acks.is_empty() {
            conn = None;
            catalog = None;
            opened_path = None;
            for ack in close_acks {
                let _ = ack.send(());
            }
        }

        if let Some(path) = open_db {
            conn = None;
            catalog = None;
            opened_path = None;
            let (result, saved_report) = match open_dataset_connection(&path) {
                Ok((c, cat)) => {
                    let rep = if cat.is_legacy_or_external {
                        None
                    } else {
                        load_saved_audit_report(&c, &path)
                            .ok()
                            .flatten()
                            .map(Box::new)
                    };
                    conn = Some(c);
                    catalog = Some(cat.clone());
                    opened_path = Some(path.clone());
                    (Ok(cat), rep)
                }
                Err(e) => (Err(format!("{e:#}")), None),
            };
            let _ = resp_tx.send(WorkerResponse::DbOpened {
                path,
                result,
                saved_report,
            });
            ctx.request_repaint();
        }

        for (sheet_id, roles) in role_updates {
            let result = match (conn.as_ref(), catalog.as_ref(), opened_path.as_ref()) {
                (Some(c), Some(cat), Some(path)) => {
                    if let Some(sheet) = cat.find_sheet(sheet_id) {
                        match update_optional_gl_roles(c, sheet, &roles) {
                            Ok(()) => {
                                // Reload catalog cleanly from disk/connection
                                drop(conn.take());
                                match open_dataset_connection(path) {
                                    Ok((new_c, new_cat)) => {
                                        conn = Some(new_c);
                                        catalog = Some(new_cat.clone());
                                        Ok(new_cat)
                                    }
                                    Err(e) => Err(format!("{e:#}")),
                                }
                            }
                            Err(e) => Err(format!("{e:#}")),
                        }
                    } else {
                        Err("Sheet not found in catalog".to_string())
                    }
                }
                _ => Err("No dataset open".to_string()),
            };
            let _ = resp_tx.send(WorkerResponse::OptionalGlRolesUpdated { sheet_id, result });
            ctx.request_repaint();
        }

        if let Some((query_id, target, filter, manual_totals)) = latest_summary {
            let (elapsed_ms, result) = match (conn.as_ref(), catalog.as_ref()) {
                (Some(c), Some(cat)) => {
                    match query_dataset_summary(c, cat, &target, &filter, &manual_totals) {
                        Ok(res) => (res.elapsed_ms, Ok(res.stats)),
                        Err(e) => (0.0, Err(format!("{e:#}"))),
                    }
                }
                _ => (0.0, Err("No DuckDB/Parquet dataset open".to_string())),
            };
            let _ = resp_tx.send(WorkerResponse::SummaryReady {
                query_id,
                elapsed_ms,
                result,
            });
            ctx.request_repaint();
        }

        if let Some((
            query_id,
            target,
            col_slice_start,
            col_slice_count,
            filter,
            sort,
            offset,
            limit,
        )) = latest_slice
        {
            let msg = match (conn.as_ref(), catalog.as_ref()) {
                (Some(c), Some(cat)) => match query_dataset_slice(
                    c,
                    cat,
                    &target,
                    col_slice_start,
                    col_slice_count,
                    &filter,
                    sort.as_ref(),
                    offset,
                    limit,
                ) {
                    Ok(res) => WorkerResponse::SliceReady {
                        query_id,
                        offset,
                        col_slice_start: res.col_slice_start,
                        elapsed_ms: res.elapsed_ms,
                        rows: res.rows,
                        error: None,
                    },
                    Err(e) => WorkerResponse::SliceReady {
                        query_id,
                        offset,
                        col_slice_start,
                        elapsed_ms: 0.0,
                        rows: Vec::new(),
                        error: Some(format!("{e:#}")),
                    },
                },
                _ => WorkerResponse::SliceReady {
                    query_id,
                    offset,
                    col_slice_start,
                    elapsed_ms: 0.0,
                    rows: Vec::new(),
                    error: Some("No DuckDB/Parquet dataset open".to_string()),
                },
            };
            let _ = resp_tx.send(msg);
            ctx.request_repaint();
        }

        if let Some((request_id, target, col_id, filter, search)) = latest_distinct {
            let result = match (conn.as_ref(), catalog.as_ref()) {
                (Some(c), Some(cat)) => {
                    query_distinct_values(c, cat, &target, &col_id, &filter, &search, 200)
                        .map_err(|e| format!("{e:#}"))
                }
                _ => Err("No dataset open".to_string()),
            };
            let _ = resp_tx.send(WorkerResponse::DistinctReady {
                request_id,
                col_id,
                result,
            });
            ctx.request_repaint();
        }

        if let Some((query_id, target, range, filter, sort)) = latest_range_stats {
            let result = match (conn.as_ref(), catalog.as_ref()) {
                (Some(c), Some(cat)) => {
                    query_range_stats(c, cat, &target, &filter, sort.as_ref(), range)
                        .map_err(|e| format!("{e:#}"))
                }
                _ => Err("No dataset open".to_string()),
            };
            let _ = resp_tx.send(WorkerResponse::RangeStatsReady {
                query_id,
                range,
                result,
            });
            ctx.request_repaint();
        }

        if let Some((request_id, target, excel_row, col, raw_value, cell_types)) = latest_inspector
        {
            let result = match (conn.as_ref(), catalog.as_ref()) {
                (Some(c), Some(cat)) => {
                    query_cell_inspector(c, cat, &target, excel_row, &col, raw_value, &cell_types)
                        .map_err(|e| format!("{e:#}"))
                }
                _ => Err("No dataset open".to_string()),
            };
            let _ = resp_tx.send(WorkerResponse::CellInspectorReady { request_id, result });
            ctx.request_repaint();
        }

        if let Some((request_id, sql)) = latest_sql {
            let result = match conn.as_ref() {
                Some(c) => run_readonly_sql_analysis(c, &sql, 1000).map_err(|e| format!("{e:#}")),
                None => Err("No dataset open".to_string()),
            };
            let _ = resp_tx.send(WorkerResponse::SqlAnalysisReady { request_id, result });
            ctx.request_repaint();
        }

        for exp in exports {
            match exp {
                WorkerRequest::ExportCsv {
                    target,
                    filter,
                    sort,
                    path,
                } => {
                    let result = match (conn.as_ref(), catalog.as_ref()) {
                        (Some(c), Some(cat)) => {
                            export_dataset_csv(c, cat, &target, &filter, sort.as_ref(), &path)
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
                                .map_err(|e| format!("{e:#}"))
                        }
                        _ => Err("No dataset open".to_string()),
                    };
                    let _ = resp_tx.send(WorkerResponse::ExportDone {
                        kind: "CSV",
                        path,
                        result,
                    });
                    ctx.request_repaint();
                }
                WorkerRequest::ExportXlsx {
                    target,
                    filter,
                    sort,
                    path,
                } => {
                    let result = match (conn.as_ref(), catalog.as_ref()) {
                        (Some(c), Some(cat)) => {
                            export_dataset_xlsx(c, cat, &target, &filter, sort.as_ref(), &path)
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
                                .map_err(|e| format!("{e:#}"))
                        }
                        _ => Err("No dataset open".to_string()),
                    };
                    let _ = resp_tx.send(WorkerResponse::ExportDone {
                        kind: "XLSX",
                        path,
                        result,
                    });
                    ctx.request_repaint();
                }
                WorkerRequest::ExportParquet {
                    target,
                    filter,
                    sort,
                    path,
                } => {
                    let result = match (conn.as_ref(), catalog.as_ref()) {
                        (Some(c), Some(cat)) => {
                            export_dataset_parquet(c, cat, &target, &filter, sort.as_ref(), &path)
                                .map(|rows| {
                                    let size = std::fs::metadata(&path)
                                        .map(|m| format!(" ({})", format_file_size(m.len())))
                                        .unwrap_or_default();
                                    format!(
                                        "Saved Parquet{size}: {} rows -> {}",
                                        format_count(rows as i64),
                                        path.display()
                                    )
                                })
                                .map_err(|e| format!("{e:#}"))
                        }
                        _ => Err("No dataset open".to_string()),
                    };
                    let _ = resp_tx.send(WorkerResponse::ExportDone {
                        kind: "PARQUET",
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
