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

#[derive(Default)]
struct CoalescedBatch {
    latest_summary: Option<(u64, ActiveDatasetTarget, GridFilter, ManualTotalsRequest)>,
    latest_slice: Option<LatestSliceReq>,
    latest_distinct: Option<(u64, ActiveDatasetTarget, String, GridFilter, String)>,
    latest_range_stats: Option<LatestRangeStatsReq>,
    latest_inspector: Option<LatestInspectorReq>,
    latest_sql: Option<(u64, String)>,
    role_updates: Vec<RoleUpdateReq>,
    exports: Vec<WorkerRequest>,
}

impl CoalescedBatch {
    fn clear_queries(&mut self) {
        self.latest_summary = None;
        self.latest_slice = None;
        self.latest_distinct = None;
        self.latest_range_stats = None;
        self.latest_inspector = None;
        self.latest_sql = None;
    }

    fn has_side_effects(&self) -> bool {
        !self.role_updates.is_empty() || !self.exports.is_empty()
    }
}

struct WorkerState {
    conn: Option<Connection>,
    catalog: Option<DatasetCatalog>,
    opened_path: Option<PathBuf>,
    resp_tx: Sender<WorkerResponse>,
    ctx: egui::Context,
}

impl WorkerState {
    fn close_db(&mut self) {
        self.conn = None;
        self.catalog = None;
        self.opened_path = None;
    }

    fn send_resp(&self, resp: WorkerResponse) {
        let _ = self.resp_tx.send(resp);
        self.ctx.request_repaint();
    }

    fn open_db(&mut self, path: PathBuf) {
        self.close_db();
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
                self.conn = Some(c);
                self.catalog = Some(cat.clone());
                self.opened_path = Some(path.clone());
                (Ok(cat), rep)
            }
            Err(e) => (Err(format!("{e:#}")), None),
        };
        self.send_resp(WorkerResponse::DbOpened {
            path,
            result,
            saved_report,
        });
    }

    fn flush_side_effects(&mut self, batch: &mut CoalescedBatch) {
        for (sheet_id, roles) in batch.role_updates.drain(..) {
            let path_opt = self.opened_path.clone();
            let result = match (self.conn.as_ref(), self.catalog.as_ref(), path_opt.as_ref()) {
                (Some(c), Some(cat), Some(path)) => {
                    if let Some(sheet) = cat.find_sheet(sheet_id) {
                        match update_optional_gl_roles(c, sheet, &roles) {
                            Ok(()) => {
                                // Drop current handle cleanly before reopening to reload catalog.
                                self.close_db();
                                match open_dataset_connection(path) {
                                    Ok((new_c, new_cat)) => {
                                        self.conn = Some(new_c);
                                        self.catalog = Some(new_cat.clone());
                                        self.opened_path = Some(path.clone());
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
            self.send_resp(WorkerResponse::OptionalGlRolesUpdated { sheet_id, result });
        }

        for exp in batch.exports.drain(..) {
            match exp {
                WorkerRequest::ExportCsv {
                    target,
                    filter,
                    sort,
                    path,
                } => {
                    let result = match (self.conn.as_ref(), self.catalog.as_ref()) {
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
                    self.send_resp(WorkerResponse::ExportDone {
                        kind: "CSV",
                        path,
                        result,
                    });
                }
                WorkerRequest::ExportXlsx {
                    target,
                    filter,
                    sort,
                    path,
                } => {
                    let result = match (self.conn.as_ref(), self.catalog.as_ref()) {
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
                    self.send_resp(WorkerResponse::ExportDone {
                        kind: "XLSX",
                        path,
                        result,
                    });
                }
                WorkerRequest::ExportParquet {
                    target,
                    filter,
                    sort,
                    path,
                } => {
                    let result = match (self.conn.as_ref(), self.catalog.as_ref()) {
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
                    self.send_resp(WorkerResponse::ExportDone {
                        kind: "PARQUET",
                        path,
                        result,
                    });
                }
                _ => {}
            }
        }
    }

    fn flush_queries(&mut self, batch: &mut CoalescedBatch) {
        if let Some((query_id, target, filter, manual_totals)) = batch.latest_summary.take() {
            let (elapsed_ms, result) = match (self.conn.as_ref(), self.catalog.as_ref()) {
                (Some(c), Some(cat)) => {
                    match query_dataset_summary(c, cat, &target, &filter, &manual_totals) {
                        Ok(res) => (res.elapsed_ms, Ok(res.stats)),
                        Err(e) => (0.0, Err(format!("{e:#}"))),
                    }
                }
                _ => (0.0, Err("No DuckDB/Parquet dataset open".to_string())),
            };
            self.send_resp(WorkerResponse::SummaryReady {
                query_id,
                elapsed_ms,
                result,
            });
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
        )) = batch.latest_slice.take()
        {
            let msg = match (self.conn.as_ref(), self.catalog.as_ref()) {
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
            self.send_resp(msg);
        }

        if let Some((request_id, target, col_id, filter, search)) = batch.latest_distinct.take() {
            let result = match (self.conn.as_ref(), self.catalog.as_ref()) {
                (Some(c), Some(cat)) => {
                    query_distinct_values(c, cat, &target, &col_id, &filter, &search, 200)
                        .map_err(|e| format!("{e:#}"))
                }
                _ => Err("No dataset open".to_string()),
            };
            self.send_resp(WorkerResponse::DistinctReady {
                request_id,
                col_id,
                result,
            });
        }

        if let Some((query_id, target, range, filter, sort)) = batch.latest_range_stats.take() {
            let result = match (self.conn.as_ref(), self.catalog.as_ref()) {
                (Some(c), Some(cat)) => {
                    query_range_stats(c, cat, &target, &filter, sort.as_ref(), range)
                        .map_err(|e| format!("{e:#}"))
                }
                _ => Err("No dataset open".to_string()),
            };
            self.send_resp(WorkerResponse::RangeStatsReady {
                query_id,
                range,
                result,
            });
        }

        if let Some((request_id, target, excel_row, col, raw_value, cell_types)) =
            batch.latest_inspector.take()
        {
            let result = match (self.conn.as_ref(), self.catalog.as_ref()) {
                (Some(c), Some(cat)) => {
                    query_cell_inspector(c, cat, &target, excel_row, &col, raw_value, &cell_types)
                        .map_err(|e| format!("{e:#}"))
                }
                _ => Err("No dataset open".to_string()),
            };
            self.send_resp(WorkerResponse::CellInspectorReady { request_id, result });
        }

        if let Some((request_id, sql)) = batch.latest_sql.take() {
            let result = match self.conn.as_ref() {
                Some(c) => run_readonly_sql_analysis(c, &sql, 1000).map_err(|e| format!("{e:#}")),
                None => Err("No dataset open".to_string()),
            };
            self.send_resp(WorkerResponse::SqlAnalysisReady { request_id, result });
        }
    }
}

fn worker_loop(
    req_rx: Receiver<WorkerRequest>,
    resp_tx: Sender<WorkerResponse>,
    ctx: egui::Context,
) {
    let mut state = WorkerState {
        conn: None,
        catalog: None,
        opened_path: None,
        resp_tx,
        ctx,
    };

    while let Ok(first) = req_rx.recv() {
        let mut pending = vec![first];
        while let Ok(more) = req_rx.try_recv() {
            pending.push(more);
        }

        let mut batch = CoalescedBatch::default();
        let mut pending_open: Option<PathBuf> = None;
        let mut iter = pending.into_iter();

        while let Some(req) = iter.next() {
            match req {
                WorkerRequest::Shutdown => {
                    state.close_db();
                    for rem in iter {
                        if let WorkerRequest::CloseDbAndAck(ack) = rem {
                            let _ = ack.send(());
                        }
                    }
                    return;
                }
                WorkerRequest::CloseDb => {
                    if batch.has_side_effects() {
                        if let Some(p) = pending_open.take() {
                            state.open_db(p);
                        }
                        state.flush_side_effects(&mut batch);
                    }
                    batch.clear_queries();
                    pending_open = None;
                    state.close_db();
                }
                WorkerRequest::CloseDbAndAck(ack) => {
                    if batch.has_side_effects() {
                        if let Some(p) = pending_open.take() {
                            state.open_db(p);
                        }
                        state.flush_side_effects(&mut batch);
                    }
                    batch.clear_queries();
                    pending_open = None;
                    state.close_db();
                    let _ = ack.send(());
                }
                WorkerRequest::OpenDb(p) => {
                    batch.clear_queries();
                    if batch.has_side_effects() {
                        if let Some(prev) = pending_open.take() {
                            state.open_db(prev);
                        }
                        state.flush_side_effects(&mut batch);
                    }
                    pending_open = Some(p);
                }
                WorkerRequest::QuerySummary {
                    query_id,
                    target,
                    filter,
                    manual_totals,
                } => {
                    batch.latest_summary = Some((query_id, target, filter, manual_totals));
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
                    batch.latest_slice = Some((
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
                    batch.latest_distinct = Some((request_id, target, col_id, filter, search));
                }
                WorkerRequest::QueryRangeStats {
                    query_id,
                    target,
                    range,
                    filter,
                    sort,
                } => {
                    batch.latest_range_stats = Some((query_id, target, range, filter, sort));
                }
                WorkerRequest::QueryCellInspector {
                    request_id,
                    target,
                    excel_row,
                    col,
                    raw_value,
                    cell_types,
                } => {
                    batch.latest_inspector =
                        Some((request_id, target, excel_row, col, raw_value, cell_types));
                }
                WorkerRequest::RunSqlAnalysis { request_id, sql } => {
                    batch.latest_sql = Some((request_id, sql));
                }
                WorkerRequest::UpdateOptionalGlRoles { sheet_id, roles } => {
                    batch.role_updates.push((sheet_id, roles));
                }
                exp @ (WorkerRequest::ExportCsv { .. }
                | WorkerRequest::ExportXlsx { .. }
                | WorkerRequest::ExportParquet { .. }) => batch.exports.push(exp),
            }
        }

        if let Some(path) = pending_open.take() {
            state.open_db(path);
        }

        // Execute role updates before queries so updated catalog/views are visible to queries,
        // and execute exports after queries.
        let mut role_batch = CoalescedBatch {
            role_updates: std::mem::take(&mut batch.role_updates),
            ..Default::default()
        };
        state.flush_side_effects(&mut role_batch);
        state.flush_queries(&mut batch);
        state.flush_side_effects(&mut batch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn create_temp_duckdb(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "rustd_worker_test_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("test.duckdb");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE t1 (id INTEGER, name VARCHAR); INSERT INTO t1 VALUES (1, 'a');")
            .unwrap();
        drop(conn);
        (dir, db)
    }

    #[test]
    fn close_db_and_ack_releases_file_lock_and_discards_stale_queries() {
        let (dir, db) = create_temp_duckdb("close_ack");
        let worker = DbWorker::spawn(egui::Context::default());
        worker.send(WorkerRequest::OpenDb(db.clone()));

        // Wait for DbOpened
        let opened = loop {
            if let Some(resp) = worker.try_recv() {
                break resp;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(matches!(opened, WorkerResponse::DbOpened { result: Ok(_), .. }));

        // Queue a stale query followed by CloseDbAndAck in the same batch
        let (ack_tx, ack_rx) = mpsc::channel();
        worker.send(WorkerRequest::RunSqlAnalysis {
            request_id: 99,
            sql: "SELECT * FROM t1".to_string(),
        });
        worker.send(WorkerRequest::CloseDbAndAck(ack_tx));

        ack_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("CloseDbAndAck must ack");

        // Stale RunSqlAnalysis before CloseDbAndAck should have been discarded
        assert!(worker.try_recv().is_none());

        // On Windows DuckDB exclusively locks the file; reopening here proves conn was dropped
        let exclusive = Connection::open(&db);
        assert!(exclusive.is_ok(), "DB file should be unlocked after CloseDbAndAck");
        drop(exclusive);

        drop(worker);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_then_close_and_ack_in_same_batch_keeps_db_closed() {
        let (dir, db) = create_temp_duckdb("open_then_close");
        let worker = DbWorker::spawn(egui::Context::default());

        let (ack_tx, ack_rx) = mpsc::channel();
        worker.send(WorkerRequest::OpenDb(db.clone()));
        worker.send(WorkerRequest::CloseDbAndAck(ack_tx));

        ack_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("CloseDbAndAck must ack");
        assert!(worker.try_recv().is_none());

        // Subsequent query must report no dataset open
        worker.send(WorkerRequest::RunSqlAnalysis {
            request_id: 1,
            sql: "SELECT 1".to_string(),
        });
        let resp = loop {
            if let Some(r) = worker.try_recv() {
                break r;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        match resp {
            WorkerResponse::SqlAnalysisReady { result: Err(e), .. } => {
                assert!(e.contains("No dataset open"));
            }
            other => panic!("Unexpected response: {other:?}"),
        }

        drop(worker);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
