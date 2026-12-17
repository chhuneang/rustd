use eframe::egui::{self, Align, Color32, Pos2, Rect, RichText, Stroke};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crate::db::{
    ColumnFilter, DistinctValueItem, GridFilter, ManualTotalsRequest, SortSpec, SqlAnalysisResult,
    SummaryStats,
};
use crate::grid_selection::{
    build_selection_tsv, compute_selection_stats, CellCoord, CellRange, GridSelection,
    SelectionStats,
};
use crate::schema::{
    format_clean_excel_number, format_count, format_money, format_raw_f64, sanitize_tsv_cell,
    ActiveDatasetTarget, CanonicalCol, CellInspectorInfo, ColumnKind, DatasetCatalog,
    DynamicColumn, GridRow,
};
use crate::theme::{
    self, ACCENT, BG_APP, BG_ELEVATED, BG_ROW_HOVER, BG_ROW_STRIPE, BG_SURFACE, BORDER, DANGER,
    SUCCESS, TEXT_MUTED, TEXT_PRIMARY, WARNING,
};
use crate::worker::{DbWorker, WorkerRequest};
use crate::xlsx_stream::CellType;

const CACHE_ROW_WINDOW: usize = 350;
const PREFETCH_ROW_MARGIN: usize = 80;
const COL_CACHE_WINDOW: usize = 36;
const COL_PREFETCH_MARGIN: usize = 8;
const PAGE_WINDOW_THRESHOLD: usize = 200_000;
const PAGE_SIZE: usize = 100_000;
const DEBOUNCE_MS: u128 = 150;
const ROW_HEIGHT: f32 = 22.0;
const HEADER_HEIGHT: f32 = 28.0;
const ROW_NUM_COL_WIDTH: f32 = 76.0;

struct FilterPopoverState {
    col_id: String,
    display_name: String,
    kind: ColumnKind,
    anchor: Pos2,
    request_id: u64,
    loading: bool,
    error: Option<String>,
    items: Vec<DistinctValueItem>,

    search_text: String,
    search_dirty_since: Option<Instant>,
    range_dirty_since: Option<Instant>,
    just_opened: bool,
    checklist_touched: bool,
    select_all: bool,
    checked_values: HashSet<String>,
    include_blanks: bool,

    min_val: String,
    max_val: String,
    non_zero_only: bool,
    cell_type_filter: Option<char>,
}

pub struct GridTabState {
    pub db_path: Option<PathBuf>,
    pub db_ready: bool,
    pub catalog: Option<DatasetCatalog>,
    pub active_target: Option<ActiveDatasetTarget>,
    pub raw_mode: bool,
    pub status_msg: String,

    pub show_explorer: bool,
    pub show_sql_drawer: bool,
    pub show_gl_roles_drawer: bool,
    pub show_search_cols_popup: bool,
    pub clean_numbers_display: bool,

    pub explorer_search: String,
    pub explorer_failed_only: bool,

    pub filter: GridFilter,
    pub sort: Option<SortSpec>,
    pub filter_dirty_since: Option<Instant>,
    pub query_id: u64,
    pub summary_query_id: u64,
    pub last_query_ms: f64,

    manual_sum_cols: Vec<ManualColRef>,
    manual_net_pair: Option<(ManualColRef, ManualColRef)>,
    show_sum_picker: bool,
    sum_picker_search: String,
    show_net_picker: bool,
    net_draft_a: Option<String>,
    net_draft_b: Option<String>,

    pub summary: SummaryStats,
    pub summary_loading: bool,

    pub page_offset: usize,
    pub goto_row_input: String,

    pub col_widths: Vec<f32>,
    pub resizing_col: Option<(usize, f32, f32)>, // (col_idx, start_x, start_width)

    pub cache_offset: usize,
    pub col_slice_start: usize,
    pub col_slice_count: usize,
    pub cached_rows: Vec<GridRow>,
    pub in_flight_slice: Option<(u64, usize, usize, usize)>,

    pub selection: GridSelection,
    pub copied_range: Option<CellRange>,
    pub pending_scroll_to: Option<(usize, Option<Align>)>,
    pub pending_hscroll_col: Option<usize>,
    pub pending_vscroll_offset: Option<f32>,
    pub pending_hscroll_offset: Option<f32>,
    last_autoscroll: Instant,
    last_h_autoscroll: Instant,

    remote_range_stats: Option<(u64, CellRange, SelectionStats)>,
    in_flight_range_stats: Option<(u64, CellRange)>,

    popover: Option<FilterPopoverState>,
    distinct_req_seq: u64,

    inspector_req_seq: u64,
    last_inspected_coord: Option<(usize, usize)>,
    pub cell_inspector: Option<CellInspectorInfo>,

    // SQL Analysis Drawer state
    pub sql_input: String,
    last_auto_sql: Option<String>,
    pub sql_req_seq: u64,
    pub sql_running: bool,
    pub sql_result: Option<Result<SqlAnalysisResult, String>>,

    // Optional GL Roles draft map per internal_id
    pub gl_role_draft: HashMap<String, Option<CanonicalCol>>,

    pub query_error: Option<String>,
    pub export_status: Option<(String, Option<PathBuf>)>,
    pub copy_flash: Option<(String, Instant)>,
}

impl Default for GridTabState {
    fn default() -> Self {
        Self {
            db_path: None,
            db_ready: false,
            catalog: None,
            active_target: None,
            raw_mode: false,
            status_msg: "No dataset loaded. Run Import or click Open DB...".into(),
            show_explorer: true,
            show_sql_drawer: false,
            show_gl_roles_drawer: false,
            show_search_cols_popup: false,
            clean_numbers_display: false,
            explorer_search: String::new(),
            explorer_failed_only: false,
            filter: GridFilter::default(),
            sort: None,
            filter_dirty_since: None,
            query_id: 1,
            summary_query_id: 1,
            last_query_ms: 0.0,
            manual_sum_cols: Vec::new(),
            manual_net_pair: None,
            show_sum_picker: false,
            sum_picker_search: String::new(),
            show_net_picker: false,
            net_draft_a: None,
            net_draft_b: None,
            summary: SummaryStats::default(),
            summary_loading: false,
            page_offset: 0,
            goto_row_input: String::new(),
            col_widths: Vec::new(),
            resizing_col: None,
            cache_offset: 0,
            col_slice_start: 0,
            col_slice_count: COL_CACHE_WINDOW,
            cached_rows: Vec::new(),
            in_flight_slice: None,
            selection: GridSelection::default(),
            copied_range: None,
            pending_scroll_to: None,
            pending_hscroll_col: None,
            pending_vscroll_offset: None,
            pending_hscroll_offset: None,
            last_autoscroll: Instant::now(),
            last_h_autoscroll: Instant::now(),
            remote_range_stats: None,
            in_flight_range_stats: None,
            popover: None,
            distinct_req_seq: 1,
            inspector_req_seq: 1,
            last_inspected_coord: None,
            cell_inspector: None,
            sql_input: String::new(),
            last_auto_sql: None,
            sql_req_seq: 1,
            sql_running: false,
            sql_result: None,
            gl_role_draft: HashMap::new(),
            query_error: None,
            export_status: None,
            copy_flash: None,
        }
    }
}

impl GridTabState {
    fn invalidate_in_flight_queries(&mut self) {
        self.query_id = self.query_id.wrapping_add(1);
        self.summary_query_id = self.summary_query_id.wrapping_add(1);
        self.distinct_req_seq = self.distinct_req_seq.wrapping_add(1);
        self.inspector_req_seq = self.inspector_req_seq.wrapping_add(1);
        self.sql_req_seq = self.sql_req_seq.wrapping_add(1);
        self.summary_loading = false;
        self.sql_running = false;
        self.summary = SummaryStats::default();
        self.filter_dirty_since = None;
        self.last_query_ms = 0.0;
        self.query_error = None;
    }

    pub fn open_db(&mut self, worker: &DbWorker, path: PathBuf) {
        self.db_path = Some(path.clone());
        self.db_ready = false;
        self.catalog = None;
        self.active_target = None;
        self.popover = None;
        self.cell_inspector = None;
        self.last_inspected_coord = None;
        self.sql_result = None;
        self.status_msg = format!("Opening {}...", path.display());
        self.invalidate_in_flight_queries();
        self.clear_cache_and_selection();
        worker.send(WorkerRequest::OpenDb(path));
    }

    pub fn close_db(&mut self, worker: &DbWorker) {
        self.db_ready = false;
        self.catalog = None;
        self.active_target = None;
        self.popover = None;
        self.cell_inspector = None;
        self.invalidate_in_flight_queries();
        self.clear_cache_and_selection();
        worker.send(WorkerRequest::CloseDb);
    }

    pub fn close_db_and_ack(&mut self, worker: &DbWorker, ack: Sender<()>) {
        self.db_ready = false;
        self.catalog = None;
        self.active_target = None;
        self.popover = None;
        self.cell_inspector = None;
        self.invalidate_in_flight_queries();
        self.clear_cache_and_selection();
        worker.send(WorkerRequest::CloseDbAndAck(ack));
    }

    pub fn on_db_opened(
        &mut self,
        worker: &DbWorker,
        path: PathBuf,
        result: Result<DatasetCatalog, String>,
    ) {
        match result {
            Ok(cat) => {
                self.db_path = Some(path.clone());
                self.db_ready = true;
                let default_target = if let Some(first) = cat.sheets.first() {
                    if cat.is_legacy_or_external {
                        Some(ActiveDatasetTarget::ExternalTable {
                            table_name: first.raw_table_name.clone(),
                        })
                    } else {
                        Some(ActiveDatasetTarget::Sheet {
                            sheet_id: first.sheet_id,
                            raw_mode: self.raw_mode,
                        })
                    }
                } else {
                    None
                };
                self.catalog = Some(cat);
                if let Some(target) = default_target {
                    self.select_target(worker, target);
                } else {
                    self.status_msg = format!("Loaded empty dataset: {}", path.display());
                }
            }
            Err(err) => {
                self.db_ready = false;
                self.catalog = None;
                self.active_target = None;
                self.invalidate_in_flight_queries();
                self.status_msg = err;
            }
        }
    }

    pub fn on_optional_roles_updated(
        &mut self,
        worker: &DbWorker,
        sheet_id: i64,
        result: Result<DatasetCatalog, String>,
    ) {
        match result {
            Ok(cat) => {
                self.catalog = Some(cat);
                self.sync_columns_and_draft_for_active();
                self.trigger_requery(worker);
                self.set_copy_flash(format!(
                    "Updated optional GL analysis roles for sheet {sheet_id}"
                ));
            }
            Err(err) => {
                self.set_copy_flash(format!("Failed updating GL roles: {err}"));
            }
        }
    }

    fn select_target(&mut self, worker: &DbWorker, target: ActiveDatasetTarget) {
        self.active_target = Some(target.clone());
        self.filter = GridFilter::default();
        self.sort = None;
        self.page_offset = 0;
        self.popover = None;
        self.resizing_col = None;
        self.cell_inspector = None;
        self.last_inspected_coord = None;
        self.col_slice_start = 0;
        self.col_slice_count = COL_CACHE_WINDOW;
        self.sync_columns_and_draft_for_active();

        // Carry over manual SUM / Net columns when the newly selected target has matching header names
        let cols = self.active_columns();
        let mut carried_sums = Vec::new();
        let mut seen_sum_ids = HashSet::new();
        for prev in &self.manual_sum_cols {
            if let Some(resolved) = resolve_col_ref(prev, &cols) {
                if seen_sum_ids.insert(resolved.internal_id.clone()) {
                    carried_sums.push(resolved);
                }
            }
        }
        self.manual_sum_cols = carried_sums;
        self.manual_net_pair = self.manual_net_pair.as_ref().and_then(|(a, b)| {
            Some((resolve_col_ref(a, &cols)?, resolve_col_ref(b, &cols)?))
        });
        self.show_sum_picker = false;
        self.show_net_picker = false;
        self.net_draft_a = None;
        self.net_draft_b = None;
        self.pending_vscroll_offset = Some(0.0);
        self.pending_hscroll_offset = Some(0.0);
        self.pending_scroll_to = None;
        self.pending_hscroll_col = None;

        if self.sql_input.trim().is_empty()
            || self.last_auto_sql.as_deref() == Some(self.sql_input.as_str())
        {
            let rel_name = self
                .active_relation_name()
                .unwrap_or_else(|| "v_sheet_000001".to_string());
            let default_sql = format!("SELECT * FROM \"{rel_name}\" LIMIT 100");
            self.sql_input = default_sql.clone();
            self.last_auto_sql = Some(default_sql);
        }
        self.trigger_requery(worker);
    }

    fn sync_columns_and_draft_for_active(&mut self) {
        let cols = self.active_columns();
        self.col_widths = cols.iter().map(DynamicColumn::default_width).collect();
        self.gl_role_draft.clear();
        for c in &cols {
            self.gl_role_draft
                .insert(c.internal_id.clone(), c.optional_gl_role);
        }
    }

    fn active_columns(&self) -> Vec<DynamicColumn> {
        let (Some(cat), Some(target)) = (&self.catalog, &self.active_target) else {
            return Vec::new();
        };
        match target {
            ActiveDatasetTarget::Sheet { sheet_id, .. } => cat
                .find_sheet(*sheet_id)
                .map(|s| s.columns.clone())
                .unwrap_or_default(),
            ActiveDatasetTarget::CombinedGroup { group_id } => cat
                .find_group(*group_id)
                .map(|g| g.columns.clone())
                .unwrap_or_default(),
            ActiveDatasetTarget::ExternalTable { table_name } => cat
                .sheets
                .iter()
                .find(|s| &s.raw_table_name == table_name)
                .map(|s| s.columns.clone())
                .unwrap_or_default(),
        }
    }

    fn active_relation_name(&self) -> Option<String> {
        let (cat, target) = (self.catalog.as_ref()?, self.active_target.as_ref()?);
        match target {
            ActiveDatasetTarget::Sheet { sheet_id, raw_mode } => {
                cat.find_sheet(*sheet_id).map(|s| {
                    if *raw_mode {
                        s.raw_table_name.clone()
                    } else {
                        s.data_view_name.clone()
                    }
                })
            }
            ActiveDatasetTarget::CombinedGroup { group_id } => {
                cat.find_group(*group_id).map(|g| g.view_name.clone())
            }
            ActiveDatasetTarget::ExternalTable { table_name } => Some(table_name.clone()),
        }
    }

    fn active_title_and_status(&self) -> (String, Option<String>) {
        let (Some(cat), Some(target)) = (&self.catalog, &self.active_target) else {
            return ("(None)".to_string(), None);
        };
        match target {
            ActiveDatasetTarget::Sheet { sheet_id, raw_mode } => {
                if let Some(s) = cat.find_sheet(*sheet_id) {
                    let mode_tag = if *raw_mode {
                        "Raw Worksheet"
                    } else {
                        "Data Rows"
                    };
                    (
                        format!("{} :: {} ({mode_tag})", s.workbook_name, s.sheet_name),
                        Some(s.validation_status.clone()),
                    )
                } else {
                    ("Sheet".to_string(), None)
                }
            }
            ActiveDatasetTarget::CombinedGroup { group_id } => {
                if let Some(g) = cat.find_group(*group_id) {
                    (g.group_name.clone(), Some("COMBINED".to_string()))
                } else {
                    ("Combined View".to_string(), None)
                }
            }
            ActiveDatasetTarget::ExternalTable { table_name } => {
                (table_name.clone(), Some("EXTERNAL".to_string()))
            }
        }
    }

    pub fn on_summary_ready(
        &mut self,
        query_id: u64,
        elapsed_ms: f64,
        result: Result<SummaryStats, String>,
    ) {
        if query_id != self.summary_query_id {
            return;
        }
        self.summary_loading = false;
        self.last_query_ms = elapsed_ms;
        match result {
            Ok(stats) => {
                self.summary = stats;
                self.query_error = None;
            }
            Err(err) => {
                self.status_msg = format!("Query error: {err}");
                self.query_error = Some(format!("Summary query failed: {err}"));
            }
        }
    }

    pub fn on_slice_ready(
        &mut self,
        query_id: u64,
        offset: usize,
        col_slice_start: usize,
        elapsed_ms: f64,
        rows: Vec<GridRow>,
        error: Option<String>,
    ) {
        if query_id != self.query_id {
            return;
        }
        self.in_flight_slice = None;
        self.last_query_ms = elapsed_ms;
        if let Some(err) = error {
            self.status_msg = format!("Slice error: {err}");
            self.query_error = Some(format!("Slice query failed: {err}"));
            return;
        }
        self.query_error = None;
        self.cache_offset = offset;
        self.col_slice_start = col_slice_start;
        if let Some(first) = rows.first() {
            self.col_slice_count = first.values.len();
        }
        self.cached_rows = rows;
    }

    pub fn on_distinct_ready(
        &mut self,
        request_id: u64,
        col_id: String,
        result: Result<Vec<DistinctValueItem>, String>,
    ) {
        let Some(pop) = &mut self.popover else {
            return;
        };
        if pop.request_id != request_id || pop.col_id != col_id {
            return;
        }
        pop.loading = false;
        match result {
            Ok(items) => {
                if !pop.checklist_touched && pop.select_all {
                    pop.checked_values = items.iter().filter_map(|i| i.value.clone()).collect();
                    pop.include_blanks = true;
                }
                pop.items = items;
                pop.error = None;
            }
            Err(e) => pop.error = Some(e),
        }
    }

    pub fn on_range_stats_ready(
        &mut self,
        query_id: u64,
        range: CellRange,
        result: Result<SelectionStats, String>,
    ) {
        if query_id != self.query_id {
            return;
        }
        self.in_flight_range_stats = None;
        if let Ok(stats) = result {
            self.remote_range_stats = Some((query_id, range, stats));
        }
    }

    pub fn on_cell_inspector_ready(
        &mut self,
        request_id: u64,
        result: Result<CellInspectorInfo, String>,
    ) {
        if request_id != self.inspector_req_seq {
            return;
        }
        if let Ok(info) = result {
            self.cell_inspector = Some(info);
        }
    }

    pub fn on_sql_analysis_ready(
        &mut self,
        request_id: u64,
        result: Result<SqlAnalysisResult, String>,
    ) {
        if request_id != self.sql_req_seq {
            return;
        }
        self.sql_running = false;
        self.sql_result = Some(result);
    }

    pub fn on_export_done(
        &mut self,
        kind: &'static str,
        path: PathBuf,
        result: Result<String, String>,
    ) {
        match result {
            Ok(msg) => self.export_status = Some((msg, Some(path))),
            Err(err) => self.export_status = Some((format!("{kind} export failed: {err}"), None)),
        }
    }

    fn clear_cache_and_selection(&mut self) {
        self.cache_offset = 0;
        self.cached_rows.clear();
        self.in_flight_slice = None;
        self.selection.clear();
        self.copied_range = None;
        self.remote_range_stats = None;
        self.in_flight_range_stats = None;
        self.cell_inspector = None;
        self.last_inspected_coord = None;
    }

    fn build_manual_totals_request(&self) -> ManualTotalsRequest {
        ManualTotalsRequest {
            sum_cols: self
                .manual_sum_cols
                .iter()
                .map(|c| c.internal_id.clone())
                .collect(),
            net_pair: self
                .manual_net_pair
                .as_ref()
                .map(|(a, b)| (a.internal_id.clone(), b.internal_id.clone())),
        }
    }

    pub fn trigger_summary_only(&mut self, worker: &DbWorker) {
        let Some(target) = self.active_target.clone() else {
            return;
        };
        if !self.db_ready {
            return;
        }
        self.summary_query_id = self.summary_query_id.wrapping_add(1);
        self.summary_loading = true;
        self.query_error = None;
        worker.send(WorkerRequest::QuerySummary {
            query_id: self.summary_query_id,
            target,
            filter: self.filter.clone(),
            manual_totals: self.build_manual_totals_request(),
        });
    }

    pub fn trigger_requery(&mut self, worker: &DbWorker) {
        let Some(target) = self.active_target.clone() else {
            return;
        };
        if !self.db_ready {
            return;
        }
        self.query_id = self.query_id.wrapping_add(1);
        self.summary_query_id = self.summary_query_id.wrapping_add(1);
        self.filter_dirty_since = None;
        self.summary_loading = true;
        self.query_error = None;
        self.page_offset = 0;
        self.clear_cache_and_selection();

        worker.send(WorkerRequest::QuerySummary {
            query_id: self.summary_query_id,
            target: target.clone(),
            filter: self.filter.clone(),
            manual_totals: self.build_manual_totals_request(),
        });
        let cs = self.col_slice_start;
        let cc = self.col_slice_count.max(COL_CACHE_WINDOW);
        self.in_flight_slice = Some((self.query_id, 0, cs, cc));
        worker.send(WorkerRequest::QuerySlice {
            query_id: self.query_id,
            target,
            col_slice_start: cs,
            col_slice_count: cc,
            filter: self.filter.clone(),
            sort: self.sort.clone(),
            offset: 0,
            limit: CACHE_ROW_WINDOW,
        });
    }

    fn cached_row_at(&self, global_row_idx: usize) -> Option<&GridRow> {
        global_row_idx
            .checked_sub(self.cache_offset)
            .and_then(|rel| self.cached_rows.get(rel))
    }

    fn set_copy_flash(&mut self, msg: String) {
        self.copy_flash = Some((msg, Instant::now()));
    }

    pub fn ui(&mut self, ctx: &egui::Context, worker: &DbWorker) {
        if let Some(since) = self.filter_dirty_since {
            if since.elapsed().as_millis() >= DEBOUNCE_MS {
                self.trigger_requery(worker);
            } else {
                ctx.request_repaint_after(Duration::from_millis(40));
            }
        }

        if let Some((_, ts)) = &self.copy_flash {
            if ts.elapsed().as_secs_f32() >= 2.8 {
                self.copy_flash = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }

        let cols = self.active_columns();
        let sel_stats = self.resolve_selection_stats(worker, &cols);
        self.maybe_update_cell_inspector(worker, &cols);

        // Bottom Excel-style status bar
        egui::TopBottomPanel::bottom("grid_status_bar")
            .exact_height(30.0)
            .frame(
                egui::Frame::new()
                    .fill(BG_SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .inner_margin(egui::Margin::symmetric(12, 4)),
            )
            .show(ctx, |ui| self.render_status_bar(ui, ctx, sel_stats));

        // Left collapsible Dataset Explorer
        if self.show_explorer && self.db_ready {
            egui::SidePanel::left("dataset_explorer_panel")
                .default_width(250.0)
                .min_width(190.0)
                .max_width(380.0)
                .frame(
                    egui::Frame::new()
                        .fill(BG_SURFACE)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(ctx, |ui| self.render_dataset_explorer(ui, worker));
        }

        // Main Central Panel
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_APP)
                    .inner_margin(egui::Margin::same(10)),
            )
            .show(ctx, |ui| {
                self.render_kpi_and_action_strip(ui, ctx, worker, &cols);
                ui.add_space(6.0);
                self.render_quick_filter_strip(ui, worker, &cols);
                ui.add_space(4.0);

                if !self.db_ready {
                    ui.centered_and_justified(|ui| {
                        ui.label(RichText::new(&self.status_msg).color(TEXT_MUTED));
                    });
                    return;
                }

                if self.show_gl_roles_drawer {
                    self.render_optional_gl_roles_drawer(ui, worker, &cols);
                    ui.add_space(4.0);
                }

                if self.show_sql_drawer {
                    self.render_sql_analysis_drawer(ui, ctx, worker);
                    ui.add_space(4.0);
                }

                self.render_cell_inspector_bar(ui);
                ui.add_space(4.0);

                if self.popover.is_none() {
                    self.handle_keyboard_shortcuts(ctx, &cols);
                }
                self.render_virtual_grid(ui, ctx, worker, &cols);
            });

        self.render_filter_popover(ctx, worker);
    }

    fn render_dataset_explorer(&mut self, ui: &mut egui::Ui, worker: &DbWorker) {
        let Some(cat) = self.catalog.clone() else {
            return;
        };
        ui.horizontal(|ui| {
            ui.strong("Dataset Explorer");
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                theme::validation_badge(ui, &cat.import_status);
            });
        });
        ui.separator();

        if !cat.is_legacy_or_external {
            let mut rm = self.raw_mode;
            ui.horizontal(|ui| {
                if ui.selectable_label(!rm, "Data Rows").clicked() {
                    rm = false;
                }
                if ui.selectable_label(rm, "Full Raw Sheet").clicked() {
                    rm = true;
                }
            });
            if rm != self.raw_mode {
                self.raw_mode = rm;
                if let Some(ActiveDatasetTarget::Sheet { sheet_id, .. }) = self.active_target {
                    self.select_target(
                        worker,
                        ActiveDatasetTarget::Sheet {
                            sheet_id,
                            raw_mode: rm,
                        },
                    );
                }
            }
            ui.add_space(4.0);
        }

        let failed_cnt = cat
            .sheets
            .iter()
            .filter(|s| s.validation_status == "FAIL")
            .count();
        if failed_cnt == 0 {
            self.explorer_failed_only = false;
        }
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if failed_cnt > 0 {
                let chip = egui::Button::new(
                    RichText::new(format!("Fail ({failed_cnt})"))
                        .color(if self.explorer_failed_only {
                            Color32::WHITE
                        } else {
                            DANGER
                        })
                        .size(11.0)
                        .strong(),
                )
                .fill(if self.explorer_failed_only {
                    DANGER
                } else {
                    DANGER.gamma_multiply(0.15)
                });
                if ui.add(chip).clicked() {
                    self.explorer_failed_only = !self.explorer_failed_only;
                }
            }
            if !self.explorer_search.is_empty() && ui.small_button("×").clicked() {
                self.explorer_search.clear();
            }
            let search_w = ui.available_width().max(60.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.explorer_search)
                    .hint_text("Filter sheets...")
                    .desired_width(search_w),
            );
        });
        ui.add_space(4.0);

        let search_q = self.explorer_search.trim().to_ascii_lowercase();
        let filtered_sheets: Vec<_> = cat
            .sheets
            .iter()
            .filter(|s| {
                if self.explorer_failed_only && s.validation_status != "FAIL" {
                    return false;
                }
                if search_q.is_empty() {
                    return true;
                }
                s.workbook_name.to_ascii_lowercase().contains(&search_q)
                    || s.sheet_name.to_ascii_lowercase().contains(&search_q)
            })
            .collect();

        egui::ScrollArea::vertical()
            .id_salt("explorer_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                let hdr_txt = if filtered_sheets.len() == cat.sheets.len() {
                    format!("Worksheets ({})", cat.sheets.len())
                } else {
                    format!(
                        "Worksheets ({}/{})",
                        filtered_sheets.len(),
                        cat.sheets.len()
                    )
                };
                ui.label(
                    RichText::new(hdr_txt)
                        .color(TEXT_MUTED)
                        .size(11.5)
                        .strong(),
                );
                for s in filtered_sheets {
                    let target = if cat.is_legacy_or_external {
                        ActiveDatasetTarget::ExternalTable {
                            table_name: s.raw_table_name.clone(),
                        }
                    } else {
                        ActiveDatasetTarget::Sheet {
                            sheet_id: s.sheet_id,
                            raw_mode: self.raw_mode,
                        }
                    };
                    let selected = self.active_target.as_ref() == Some(&target);
                    let row_cnt = if self.raw_mode {
                        s.observed_rows
                    } else {
                        s.data_rows
                    };
                    let lbl = format!(
                        "{} :: {}\n{} rows • {} cols • [{}]",
                        s.workbook_name,
                        s.sheet_name,
                        format_count(row_cnt as i64),
                        s.column_count,
                        s.validation_status
                    );
                    let col = if s.validation_status == "FAIL" {
                        DANGER
                    } else if s.validation_status == "WARNING" {
                        WARNING
                    } else if selected {
                        Color32::WHITE
                    } else {
                        TEXT_PRIMARY
                    };
                    if ui
                        .selectable_label(selected, RichText::new(lbl).color(col).size(11.5))
                        .clicked()
                    {
                        self.select_target(worker, target);
                    }
                }

                if !cat.schema_groups.is_empty() && !self.explorer_failed_only {
                    let filtered_groups: Vec<_> = cat
                        .schema_groups
                        .iter()
                        .filter(|g| {
                            search_q.is_empty()
                                || g.group_name.to_ascii_lowercase().contains(&search_q)
                        })
                        .collect();
                    if !filtered_groups.is_empty() {
                        ui.add_space(8.0);
                        ui.separator();
                        ui.label(
                            RichText::new(format!(
                                "Optional Combined Schemas ({})",
                                filtered_groups.len()
                            ))
                            .color(ACCENT)
                            .size(11.5)
                            .strong(),
                        );
                        for g in filtered_groups {
                            let target = ActiveDatasetTarget::CombinedGroup {
                                group_id: g.group_id,
                            };
                            let selected = self.active_target.as_ref() == Some(&target);
                            if ui
                                .selectable_label(selected, RichText::new(&g.group_name).size(11.5))
                                .clicked()
                            {
                                self.select_target(worker, target);
                            }
                        }
                    }
                }
            });
    }

    fn resolve_selection_stats(
        &mut self,
        worker: &DbWorker,
        cols: &[DynamicColumn],
    ) -> Option<(CellRange, SelectionStats, bool)> {
        let range = self.selection.range()?;
        let cached = compute_selection_stats(
            range,
            self.cache_offset,
            &self.cached_rows,
            self.col_slice_start,
            cols,
        );
        if !cached.has_uncached {
            return Some((range, cached, false));
        }

        if let Some((qid, r, remote)) = self.remote_range_stats {
            if qid == self.query_id && r == range {
                return Some((range, remote, false));
            }
        }

        if !self.selection.is_dragging {
            let already = self
                .in_flight_range_stats
                .is_some_and(|(qid, r)| qid == self.query_id && r == range);
            if !already && self.db_ready {
                if let Some(target) = self.active_target.clone() {
                    self.in_flight_range_stats = Some((self.query_id, range));
                    worker.send(WorkerRequest::QueryRangeStats {
                        query_id: self.query_id,
                        target,
                        range,
                        filter: self.filter.clone(),
                        sort: self.sort.clone(),
                    });
                }
            }
        }

        Some((range, cached, true))
    }

    fn maybe_update_cell_inspector(&mut self, worker: &DbWorker, cols: &[DynamicColumn]) {
        let Some(coord) = self.selection.anchor else {
            return;
        };
        if self.last_inspected_coord == Some((coord.row, coord.col)) {
            return;
        }
        let (excel_row, raw_val_cloned, cell_types_cloned) = {
            let Some(row) = self.cached_row_at(coord.row) else {
                return;
            };
            let Some(val_idx) = coord.col.checked_sub(self.col_slice_start) else {
                return;
            };
            let Some(raw_opt) = row.values.get(val_idx) else {
                return;
            };
            (row.excel_row, raw_opt.clone(), row.cell_types.clone())
        };
        let Some(col_meta) = cols.get(coord.col).cloned() else {
            return;
        };
        self.last_inspected_coord = Some((coord.row, coord.col));
        self.inspector_req_seq = self.inspector_req_seq.wrapping_add(1);
        if let Some(target) = self.active_target.clone() {
            worker.send(WorkerRequest::QueryCellInspector {
                request_id: self.inspector_req_seq,
                target,
                excel_row,
                col: col_meta,
                raw_value: raw_val_cloned,
                cell_types: cell_types_cloned,
            });
        }
    }

    fn render_kpi_and_action_strip(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        worker: &DbWorker,
        cols: &[DynamicColumn],
    ) {
        let (title, badge) = self.active_title_and_status();

        // Row 1: Dataset title + validation badge on left, action buttons on right (never overlaps)
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 28.0),
            egui::Layout::right_to_left(Align::Center),
            |ui| {
            ui.toggle_value(&mut self.show_explorer, "Explorer");
            ui.toggle_value(&mut self.show_sql_drawer, "SQL Analysis");
            if self
                .catalog
                .as_ref()
                .is_some_and(|c| !c.is_legacy_or_external)
                && matches!(self.active_target, Some(ActiveDatasetTarget::Sheet { .. }))
            {
                ui.toggle_value(&mut self.show_gl_roles_drawer, "GL Roles (Opt)");
            }

            if ui
                .add_enabled(self.db_ready, egui::Button::new("Export Parquet..."))
                .clicked()
            {
                if let (Some(target), Some(path)) = (
                    self.active_target.clone(),
                    rfd::FileDialog::new()
                        .add_filter("Parquet", &["parquet"])
                        .set_file_name("rustd_export.parquet")
                        .save_file(),
                ) {
                    self.export_status = Some(("Exporting Parquet...".into(), None));
                    worker.send(WorkerRequest::ExportParquet {
                        target,
                        filter: self.filter.clone(),
                        sort: self.sort.clone(),
                        path,
                    });
                }
            }
            if ui
                .add_enabled(self.db_ready, egui::Button::new("Export XLSX..."))
                .clicked()
            {
                if let (Some(target), Some(path)) = (
                    self.active_target.clone(),
                    rfd::FileDialog::new()
                        .add_filter("Excel Workbook", &["xlsx"])
                        .set_file_name("rustd_export.xlsx")
                        .save_file(),
                ) {
                    self.export_status = Some(("Exporting XLSX...".into(), None));
                    worker.send(WorkerRequest::ExportXlsx {
                        target,
                        filter: self.filter.clone(),
                        sort: self.sort.clone(),
                        path,
                    });
                }
            }
            if ui
                .add_enabled(self.db_ready, egui::Button::new("Export CSV..."))
                .clicked()
            {
                if let (Some(target), Some(path)) = (
                    self.active_target.clone(),
                    rfd::FileDialog::new()
                        .add_filter("CSV", &["csv"])
                        .set_file_name("rustd_export.csv")
                        .save_file(),
                ) {
                    self.export_status = Some(("Exporting CSV...".into(), None));
                    worker.send(WorkerRequest::ExportCsv {
                        target,
                        filter: self.filter.clone(),
                        sort: self.sort.clone(),
                        path,
                    });
                }
            }

            let has_sel = self.selection.range().is_some();
            if ui
                .add_enabled(has_sel, theme::primary_button("Copy (Ctrl+C)"))
                .clicked()
            {
                self.copy_selection_tsv(ctx);
            }

            let rem_w = ui.available_width().max(60.0);
            ui.allocate_ui_with_layout(
                egui::vec2(rem_w, 24.0),
                egui::Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                    if let Some(b) = badge {
                        theme::validation_badge(ui, &b);
                    }
                    ui.add(
                        egui::Label::new(RichText::new(&title).strong().size(13.0)).truncate(),
                    )
                    .on_hover_text(&title);
                    if self.summary_loading {
                        ui.spinner();
                    }
                },
            );
        },
        );

        ui.add_space(5.0);

        // Row 2: KPI cards + manual SUM / Net (A - B) cards & buttons
        let mut remove_sum_id: Option<String> = None;
        let mut remove_net = false;
        let mut copy_flash_msg: Option<(String, String)> = None;

        ui.horizontal_wrapped(|ui| {
            theme::kpi_card(
                ui,
                "Matching Rows",
                &format_count(self.summary.row_count),
                TEXT_PRIMARY,
            );
            theme::kpi_card(ui, "Columns", &cols.len().to_string(), TEXT_PRIMARY);

            for col_ref in &self.manual_sum_cols {
                let stat = self
                    .summary
                    .column_sums
                    .iter()
                    .find(|s| s.col_id == col_ref.internal_id);
                let (val_str, raw_str, val_tip, warn_tip) = if let Some(st) = stat {
                    let raw = format_raw_f64(st.sum);
                    let mut tip = format!(
                        "Click to copy exact SUM({}): {}\nNumeric cells: {}",
                        col_ref.short_label(),
                        raw,
                        format_count(st.numeric_count),
                    );
                    let warn = if st.skipped_non_numeric > 0 {
                        let w = format!(
                            "{} non-empty cell(s) in '{}' could not be parsed as numbers and were skipped.",
                            format_count(st.skipped_non_numeric),
                            col_ref.short_label()
                        );
                        tip.push_str(&format!("\n⚠ {w}"));
                        Some(w)
                    } else {
                        None
                    };
                    (format_money(st.sum), raw, tip, warn)
                } else {
                    (
                        "...".to_string(),
                        String::new(),
                        "Calculating...".to_string(),
                        None,
                    )
                };
                let card_act = theme::removable_kpi_card(
                    ui,
                    &format!("SUM({})", col_ref.short_label()),
                    &val_str,
                    TEXT_PRIMARY,
                    warn_tip.as_deref(),
                    &val_tip,
                );
                if card_act.value_clicked && !raw_str.is_empty() {
                    copy_flash_msg = Some((
                        raw_str.clone(),
                        format!("Copied SUM({}): {raw_str}", col_ref.short_label()),
                    ));
                }
                if card_act.remove_clicked {
                    remove_sum_id = Some(col_ref.internal_id.clone());
                }
            }

            if let Some((ref col_a, ref col_b)) = self.manual_net_pair {
                let net_stat = self.summary.net_total.as_ref().filter(|ns| {
                    ns.col_a == col_a.internal_id && ns.col_b == col_b.internal_id
                });
                let (val_str, raw_str, val_col, val_tip, warn_tip) = if let Some(ns) = net_stat {
                    let raw = format_raw_f64(ns.net);
                    let bal = ns.net.abs() < 0.005;
                    let mut tip = format!(
                        "Click to copy exact Net: {}\nSUM({}) = {}\nSUM({}) = {}",
                        raw,
                        col_a.short_label(),
                        format_money(ns.sum_a),
                        col_b.short_label(),
                        format_money(ns.sum_b),
                    );
                    let total_skipped = ns.skipped_a + ns.skipped_b;
                    let warn = if total_skipped > 0 {
                        let w = format!(
                            "Skipped non-numeric cells — {}: {}, {}: {}",
                            col_a.short_label(),
                            format_count(ns.skipped_a),
                            col_b.short_label(),
                            format_count(ns.skipped_b),
                        );
                        tip.push_str(&format!("\n⚠ {w}"));
                        Some(w)
                    } else {
                        None
                    };
                    (
                        format_money(ns.net),
                        raw,
                        if bal { SUCCESS } else { WARNING },
                        tip,
                        warn,
                    )
                } else {
                    (
                        "...".to_string(),
                        String::new(),
                        TEXT_MUTED,
                        "Calculating...".to_string(),
                        None,
                    )
                };
                let card_act = theme::removable_kpi_card(
                    ui,
                    &format!("Net ({} - {})", col_a.short_label(), col_b.short_label()),
                    &val_str,
                    val_col,
                    warn_tip.as_deref(),
                    &val_tip,
                );
                if card_act.value_clicked && !raw_str.is_empty() {
                    copy_flash_msg = Some((raw_str.clone(), format!("Copied Net: {raw_str}")));
                }
                if card_act.remove_clicked {
                    remove_net = true;
                }
            }

            let sum_btn_label = if self.manual_sum_cols.is_empty() {
                "+ Sum Column".to_string()
            } else {
                format!("+ Sum Column ({})", self.manual_sum_cols.len())
            };
            if ui
                .add_enabled(
                    self.db_ready && !cols.is_empty(),
                    egui::Button::new(sum_btn_label).selected(self.show_sum_picker),
                )
                .clicked()
            {
                self.show_sum_picker = !self.show_sum_picker;
                if self.show_sum_picker {
                    self.show_net_picker = false;
                }
            }

            if ui
                .add_enabled(
                    self.db_ready && !cols.is_empty(),
                    egui::Button::new("Net (A - B)").selected(self.show_net_picker),
                )
                .clicked()
            {
                self.show_net_picker = !self.show_net_picker;
                if self.show_net_picker {
                    self.show_sum_picker = false;
                    if let Some((ref a, ref b)) = self.manual_net_pair {
                        self.net_draft_a = Some(a.internal_id.clone());
                        self.net_draft_b = Some(b.internal_id.clone());
                    } else if self.net_draft_a.is_none() && self.net_draft_b.is_none() {
                        let mut num_cols = cols.iter().filter(|c| c.inferred_kind.is_numeric());
                        self.net_draft_a = num_cols.next().map(|c| c.internal_id.clone());
                        self.net_draft_b = num_cols.next().map(|c| c.internal_id.clone());
                    }
                }
            }
        });

        let mut totals_changed = false;
        if let Some((raw_val, flash_msg)) = copy_flash_msg {
            ctx.copy_text(raw_val);
            self.set_copy_flash(flash_msg);
        }
        if let Some(cid) = remove_sum_id {
            self.manual_sum_cols.retain(|c| c.internal_id != cid);
            totals_changed = true;
        }
        if remove_net {
            self.manual_net_pair = None;
            totals_changed = true;
        }

        if self.show_sum_picker && !cols.is_empty() {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(BG_ELEVATED)
                .stroke(Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.5)))
                .corner_radius(4)
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("Select Column(s) to SUM:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.sum_picker_search)
                                .hint_text("Filter headers...")
                                .desired_width(150.0),
                        );
                        if !self.manual_sum_cols.is_empty() && ui.small_button("Clear All").clicked()
                        {
                            self.manual_sum_cols.clear();
                            totals_changed = true;
                        }
                        if ui.small_button("Done").clicked() {
                            self.show_sum_picker = false;
                        }
                    });
                    ui.add_space(4.0);
                    let q = self.sum_picker_search.trim().to_ascii_lowercase();
                    egui::ScrollArea::vertical()
                        .id_salt("sum_picker_scroll")
                        .max_height(140.0)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                for c in cols {
                                    if !q.is_empty()
                                        && !c.display_header.to_ascii_lowercase().contains(&q)
                                        && !c.excel_letter.to_ascii_lowercase().contains(&q)
                                    {
                                        continue;
                                    }
                                    let mut checked = self
                                        .manual_sum_cols
                                        .iter()
                                        .any(|r| r.internal_id == c.internal_id);
                                    let lbl = if c.is_duplicate_header {
                                        format!("{} ({})", c.display_header, c.excel_letter)
                                    } else {
                                        format!("{} [{}]", c.display_header, c.excel_letter)
                                    };
                                    if ui.checkbox(&mut checked, lbl).changed() {
                                        if checked {
                                            self.manual_sum_cols.push(ManualColRef::from_col(c));
                                        } else {
                                            self.manual_sum_cols
                                                .retain(|r| r.internal_id != c.internal_id);
                                        }
                                        totals_changed = true;
                                    }
                                }
                            });
                        });
                });
        }

        if self.show_net_picker && !cols.is_empty() {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(BG_ELEVATED)
                .stroke(Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.5)))
                .corner_radius(4)
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("Net (Column A − Column B):");

                        let label_for = |id_opt: &Option<String>| -> String {
                            id_opt
                                .as_deref()
                                .and_then(|id| cols.iter().find(|c| c.internal_id == id))
                                .map(|c| format!("{} [{}]", c.display_header, c.excel_letter))
                                .unwrap_or_else(|| "(Select Column)".to_string())
                        };

                        ui.label(RichText::new("A (+):").color(TEXT_MUTED).size(12.0));
                        egui::ComboBox::from_id_salt("net_col_a_cb")
                            .selected_text(label_for(&self.net_draft_a))
                            .width(170.0)
                            .show_ui(ui, |ui| {
                                for c in cols {
                                    let lbl = format!("{} [{}]", c.display_header, c.excel_letter);
                                    if ui
                                        .selectable_label(
                                            self.net_draft_a.as_deref() == Some(&c.internal_id),
                                            lbl,
                                        )
                                        .clicked()
                                    {
                                        self.net_draft_a = Some(c.internal_id.clone());
                                    }
                                }
                            });

                        ui.label(RichText::new("− B (−):").color(TEXT_MUTED).size(12.0));
                        egui::ComboBox::from_id_salt("net_col_b_cb")
                            .selected_text(label_for(&self.net_draft_b))
                            .width(170.0)
                            .show_ui(ui, |ui| {
                                for c in cols {
                                    let lbl = format!("{} [{}]", c.display_header, c.excel_letter);
                                    if ui
                                        .selectable_label(
                                            self.net_draft_b.as_deref() == Some(&c.internal_id),
                                            lbl,
                                        )
                                        .clicked()
                                    {
                                        self.net_draft_b = Some(c.internal_id.clone());
                                    }
                                }
                            });

                        if ui.small_button("Swap").clicked() {
                            std::mem::swap(&mut self.net_draft_a, &mut self.net_draft_b);
                        }

                        let can_apply = self.net_draft_a.is_some() && self.net_draft_b.is_some();
                        if ui
                            .add_enabled(can_apply, theme::primary_button("Apply Net"))
                            .clicked()
                        {
                            if let (Some(a_id), Some(b_id)) = (&self.net_draft_a, &self.net_draft_b)
                            {
                                if let (Some(ca), Some(cb)) = (
                                    cols.iter().find(|c| &c.internal_id == a_id),
                                    cols.iter().find(|c| &c.internal_id == b_id),
                                ) {
                                    self.manual_net_pair =
                                        Some((ManualColRef::from_col(ca), ManualColRef::from_col(cb)));
                                    self.show_net_picker = false;
                                    totals_changed = true;
                                }
                            }
                        }

                        if self.manual_net_pair.is_some() && ui.small_button("Clear Net").clicked() {
                            self.manual_net_pair = None;
                            self.net_draft_a = None;
                            self.net_draft_b = None;
                            totals_changed = true;
                        }
                        if ui.small_button("Close").clicked() {
                            self.show_net_picker = false;
                        }
                    });
                });
        }

        if totals_changed {
            self.trigger_summary_only(worker);
        }

        let mut dismiss_export = false;
        if let Some((msg, path_opt)) = &self.export_status {
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                let col = if path_opt.is_some() {
                    SUCCESS
                } else {
                    TEXT_MUTED
                };
                ui.add(egui::Label::new(RichText::new(msg).color(col).size(12.0)).truncate());
                if ui.small_button("×").on_hover_text("Dismiss").clicked() {
                    dismiss_export = true;
                }
            });
        }
        if dismiss_export {
            self.export_status = None;
        }

        let mut dismiss_qerr = false;
        if let Some(err) = &self.query_error {
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(RichText::new(err).color(DANGER).size(12.0)).truncate());
                if ui.small_button("×").on_hover_text("Dismiss").clicked() {
                    dismiss_qerr = true;
                }
            });
        }
        if dismiss_qerr {
            self.query_error = None;
        }
    }

    fn render_quick_filter_strip(
        &mut self,
        ui: &mut egui::Ui,
        worker: &DbWorker,
        cols: &[DynamicColumn],
    ) {
        let mut clear_cols: Vec<String> = Vec::new();
        let mut clear_all = false;
        let mut jump_to: Option<usize> = None;

        egui::Frame::new()
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(4)
            .inner_margin(egui::Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Search:").color(TEXT_MUTED).size(12.0));
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.filter.quick_search)
                                .hint_text("Search text across columns...")
                                .desired_width(210.0),
                        )
                        .changed()
                    {
                        self.filter_dirty_since = Some(Instant::now());
                    }

                    let scope_label = if self.filter.search_columns.is_empty() {
                        "In: All Columns".to_string()
                    } else {
                        format!("In: {} Col(s)", self.filter.search_columns.len())
                    };
                    if ui.button(scope_label).clicked() {
                        self.show_search_cols_popup = !self.show_search_cols_popup;
                    }

                    ui.separator();
                    ui.label(RichText::new("Go to Row:").color(TEXT_MUTED).size(12.0));
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.goto_row_input)
                            .hint_text("Row #")
                            .desired_width(75.0),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("Go").clicked() || enter {
                        if let Ok(r1) = self.goto_row_input.trim().replace(',', "").parse::<usize>()
                        {
                            if r1 >= 1 {
                                jump_to = Some(r1 - 1);
                            }
                        }
                    }

                    ui.separator();
                    ui.checkbox(&mut self.clean_numbers_display, "Clean Numbers")
                        .on_hover_text(
                            "Visually hide Excel float noise (e.g. 34.98999999999999 -> 34.99). Raw DuckDB data, Cell Inspector, Ctrl+C, and Exports remain 100% lossless.",
                        );

                    for col in cols {
                        if let Some(cf) = self.filter.columns.get(&col.internal_id) {
                            if !cf.is_empty() {
                                let chip_text =
                                    format!("{}: {} [x]", col.display_header, cf.summary_badge());
                                let chip = egui::Button::new(
                                    RichText::new(chip_text).color(ACCENT).size(11.5).strong(),
                                )
                                .fill(ACCENT.gamma_multiply(0.16))
                                .stroke(Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.5)));
                                if ui.add(chip).clicked() {
                                    clear_cols.push(col.internal_id.clone());
                                }
                            }
                        }
                    }

                    if !self.filter.is_empty() && ui.small_button("Clear Filters").clicked() {
                        clear_all = true;
                    }
                });
            });

        if self.show_search_cols_popup && !cols.is_empty() {
            egui::Frame::new()
                .fill(BG_ELEVATED)
                .stroke(Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.5)))
                .corner_radius(4)
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong("Search Columns:");
                        if ui.small_button("All").clicked() {
                            self.filter.search_columns.clear();
                            if !self.filter.quick_search.trim().is_empty() {
                                self.filter_dirty_since = Some(Instant::now());
                            }
                        }
                        if ui.small_button("Done").clicked() {
                            self.show_search_cols_popup = false;
                        }
                    });
                    ui.add_space(3.0);
                    egui::ScrollArea::vertical()
                        .id_salt("search_cols_scroll")
                        .max_height(120.0)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                for c in cols {
                                    let mut checked =
                                        self.filter.search_columns.contains(&c.internal_id);
                                    if ui
                                        .checkbox(
                                            &mut checked,
                                            format!("{} ({})", c.display_header, c.excel_letter),
                                        )
                                        .changed()
                                    {
                                        if checked {
                                            self.filter.search_columns.push(c.internal_id.clone());
                                        } else {
                                            self.filter
                                                .search_columns
                                                .retain(|id| id != &c.internal_id);
                                        }
                                        if !self.filter.quick_search.trim().is_empty() {
                                            self.filter_dirty_since = Some(Instant::now());
                                        }
                                    }
                                }
                            });
                        });
                });
        }

        if let Some(target_idx) = jump_to {
            let total = self.summary.row_count.max(0) as usize;
            if total > 0 && !cols.is_empty() {
                let clamped = target_idx.min(total - 1);
                if total > PAGE_WINDOW_THRESHOLD {
                    self.page_offset = (clamped / PAGE_SIZE) * PAGE_SIZE;
                } else {
                    self.page_offset = 0;
                }
                let local = clamped.saturating_sub(self.page_offset);
                self.pending_vscroll_offset = Some(local as f32 * ROW_HEIGHT);
                let col = self
                    .selection
                    .anchor
                    .map(|a| a.col)
                    .unwrap_or(0)
                    .min(cols.len() - 1);
                self.selection.begin_selection(
                    CellCoord {
                        row: clamped,
                        col,
                    },
                    false,
                );
                self.selection.end_drag();
            }
        }

        if clear_all {
            self.filter = GridFilter::default();
            self.popover = None;
            self.trigger_requery(worker);
        } else if !clear_cols.is_empty() {
            for cid in clear_cols {
                self.filter.clear_column(&cid);
            }
            self.trigger_requery(worker);
        }
    }

    fn render_cell_inspector_bar(&self, ui: &mut egui::Ui) {
        egui::Frame::new()
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(4)
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                ui.horizontal(|ui| {
                    if let Some(info) = &self.cell_inspector {
                        theme::pill_badge(
                            ui,
                            &info.excel_coord,
                            ACCENT.gamma_multiply(0.20),
                            ACCENT,
                        );
                        ui.label(
                            RichText::new(format!(
                                "{} [{}]",
                                info.display_header, info.internal_id
                            ))
                            .color(TEXT_MUTED)
                            .size(11.5),
                        );
                        theme::pill_badge(
                            ui,
                            &info.cell_type_label,
                            BG_ELEVATED,
                            TEXT_PRIMARY,
                        );
                        ui.separator();
                        if let Some(expr) = &info.formula_expr {
                            let kind = info.formula_kind.as_deref().unwrap_or("normal");
                            let f_txt = format!("fx ({kind}): ={expr}");
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&f_txt)
                                        .color(SUCCESS)
                                        .monospace()
                                        .size(12.0),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&f_txt);
                            ui.separator();
                        }
                        let raw_txt = info.raw_value.as_deref().unwrap_or("[Empty]");
                        let flat = raw_txt.replace(['\r', '\n'], " ↵ ");
                        ui.add(
                            egui::Label::new(
                                RichText::new(&flat)
                                    .monospace()
                                    .color(TEXT_PRIMARY)
                                    .size(12.0),
                            )
                            .truncate(),
                        )
                        .on_hover_text(raw_txt);
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Formula & Cell Inspector: Click any cell to inspect exact raw value, cell type, and Excel formula.")
                                    .color(TEXT_MUTED)
                                    .size(11.5),
                            )
                            .truncate(),
                        );
                    }
                });
            });
    }

    fn render_optional_gl_roles_drawer(
        &mut self,
        ui: &mut egui::Ui,
        worker: &DbWorker,
        cols: &[DynamicColumn],
    ) {
        let Some(ActiveDatasetTarget::Sheet { sheet_id, .. }) = self.active_target else {
            return;
        };
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Optional GL Analysis Roles (Derived View Only — Raw Data Unchanged)");
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Apply Optional Roles").clicked() {
                        let roles: Vec<(String, Option<CanonicalCol>)> = cols
                            .iter()
                            .map(|c| {
                                (
                                    c.internal_id.clone(),
                                    self.gl_role_draft.get(&c.internal_id).copied().flatten(),
                                )
                            })
                            .collect();
                        worker.send(WorkerRequest::UpdateOptionalGlRoles { sheet_id, roles });
                    }
                });
            });
            ui.add_space(4.0);
            egui::ScrollArea::horizontal()
                .id_salt("gl_roles_drawer_h")
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for c in cols {
                            ui.vertical(|ui| {
                                ui.set_max_width(130.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&c.display_header).size(11.0).strong(),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&c.display_header);
                                let cur = self.gl_role_draft.get(&c.internal_id).copied().flatten();
                                let cur_lbl = cur.map(|r| r.sql_name()).unwrap_or("(none)");
                                egui::ComboBox::from_id_salt(("grid_gl_role", &c.internal_id))
                                    .selected_text(cur_lbl)
                                    .width(115.0)
                                    .show_ui(ui, |ui| {
                                        if ui.selectable_label(cur.is_none(), "(none)").clicked() {
                                            self.gl_role_draft.insert(c.internal_id.clone(), None);
                                        }
                                        for r in CanonicalCol::ALL {
                                            if ui
                                                .selectable_label(cur == Some(r), r.sql_name())
                                                .clicked()
                                            {
                                                self.gl_role_draft
                                                    .insert(c.internal_id.clone(), Some(r));
                                            }
                                        }
                                    });
                            });
                        }
                    });
                });
        });
    }

    fn render_sql_analysis_drawer(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        worker: &DbWorker,
    ) {
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Read-Only DuckDB SQL Analysis");
                ui.label(
                    RichText::new("(Raw tables are read-only; mutating SQL is blocked)")
                        .color(TEXT_MUTED)
                        .size(11.5),
                );
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(!self.sql_running, theme::primary_button("Run SQL"))
                        .clicked()
                    {
                        self.sql_req_seq = self.sql_req_seq.wrapping_add(1);
                        self.sql_running = true;
                        worker.send(WorkerRequest::RunSqlAnalysis {
                            request_id: self.sql_req_seq,
                            sql: self.sql_input.clone(),
                        });
                    }
                    if self.sql_running {
                        ui.spinner();
                    }
                });
            });
            ui.add_space(4.0);
            let sql_resp = ui.add(
                egui::TextEdit::multiline(&mut self.sql_input)
                    .code_editor()
                    .desired_rows(3)
                    .desired_width(f32::INFINITY),
            );
            let run_shortcut = sql_resp.has_focus()
                && !self.sql_running
                && ctx.input(|i| (i.modifiers.ctrl || i.modifiers.command) && i.key_pressed(egui::Key::Enter));
            if run_shortcut {
                self.sql_req_seq = self.sql_req_seq.wrapping_add(1);
                self.sql_running = true;
                worker.send(WorkerRequest::RunSqlAnalysis {
                    request_id: self.sql_req_seq,
                    sql: self.sql_input.clone(),
                });
            }

            let mut copied_sql = false;
            if let Some(res) = &self.sql_result {
                ui.add_space(4.0);
                match res {
                    Ok(sql_res) => {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} row(s){} in {:.1}ms",
                                    sql_res.rows.len(),
                                    if sql_res.truncated {
                                        " (capped at 1,000)"
                                    } else {
                                        ""
                                    },
                                    sql_res.elapsed_ms
                                ))
                                .color(SUCCESS)
                                .size(11.5),
                            );
                            if ui.small_button("Copy Result TSV").clicked() {
                                let hdr = sql_res
                                    .columns
                                    .iter()
                                    .map(|h| sanitize_tsv_cell(h))
                                    .collect::<Vec<_>>()
                                    .join("\t");
                                let mut lines = vec![hdr];
                                for r in &sql_res.rows {
                                    lines.push(
                                        r.iter()
                                            .map(|v| sanitize_tsv_cell(v.as_deref().unwrap_or("")))
                                            .collect::<Vec<_>>()
                                            .join("\t"),
                                    );
                                }
                                ctx.copy_text(lines.join("\n"));
                                copied_sql = true;
                            }
                        });
                        egui::ScrollArea::both()
                            .id_salt("sql_res_scroll")
                            .max_height(150.0)
                            .show(ui, |ui| {
                                egui::Grid::new("sql_res_tbl")
                                    .striped(true)
                                    .spacing([12.0, 3.0])
                                    .show(ui, |ui| {
                                        for h in &sql_res.columns {
                                            ui.strong(h);
                                        }
                                        ui.end_row();
                                        for r in &sql_res.rows {
                                            for cell in r {
                                                ui.label(
                                                    RichText::new(cell.as_deref().unwrap_or(""))
                                                        .monospace()
                                                        .size(11.5),
                                                );
                                            }
                                            ui.end_row();
                                        }
                                    });
                            });
                    }
                    Err(e) => {
                        ui.colored_label(DANGER, e);
                    }
                }
            }
            if copied_sql {
                self.set_copy_flash("Copied SQL results (TSV)".into());
            }
        });
    }

    fn render_status_bar(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        sel_stats: Option<(CellRange, SelectionStats, bool)>,
    ) {
        ui.horizontal_centered(|ui| {
            let dataset_name = self
                .db_path
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("(none)");
            ui.label(RichText::new(dataset_name).color(TEXT_PRIMARY).size(12.0));
            ui.separator();
            ui.label(
                RichText::new(format!("Rows: {}", format_count(self.summary.row_count)))
                    .color(TEXT_MUTED)
                    .monospace()
                    .size(12.0),
            );
            ui.separator();
            ui.label(
                RichText::new(format!("Query: {:.1}ms", self.last_query_ms))
                    .color(TEXT_MUTED)
                    .monospace()
                    .size(12.0),
            );

            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                if let Some((_, stats, approx)) = sel_stats {
                    let prefix = if approx { "~" } else { "" };
                    if stats.numeric_count > 0 {
                        let sum_btn = egui::Button::new(
                            RichText::new(format!("Sum: {prefix}{}", format_money(stats.sum)))
                                .color(SUCCESS)
                                .monospace()
                                .size(12.0)
                                .strong(),
                        )
                        .fill(SUCCESS.gamma_multiply(0.14))
                        .stroke(Stroke::new(1.0_f32, SUCCESS.gamma_multiply(0.45)));
                        if ui
                            .add(sum_btn)
                            .on_hover_text("Click to copy full-precision Sum")
                            .clicked()
                        {
                            let raw = format_raw_f64(stats.sum);
                            ctx.copy_text(raw.clone());
                            self.set_copy_flash(format!("Copied Sum: {raw}"));
                        }
                    }

                    let cnt_btn = egui::Button::new(
                        RichText::new(format!(
                            "Count: {prefix}{}",
                            format_count(stats.count as i64)
                        ))
                        .color(ACCENT)
                        .monospace()
                        .size(12.0)
                        .strong(),
                    )
                    .fill(ACCENT.gamma_multiply(0.14))
                    .stroke(Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.45)));
                    if ui
                        .add(cnt_btn)
                        .on_hover_text("Click to copy Count")
                        .clicked()
                    {
                        let raw = stats.count.to_string();
                        ctx.copy_text(raw.clone());
                        self.set_copy_flash(format!("Copied Count: {raw}"));
                    }
                } else {
                    ui.label(
                        RichText::new("Select cell or drag range • Ctrl+C copies full precision")
                            .color(TEXT_MUTED)
                            .size(11.5),
                    );
                }

                if let Some((flash, _)) = &self.copy_flash {
                    ui.label(RichText::new(flash).color(SUCCESS).size(12.0).strong());
                }
            });
        });
    }

    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context, cols: &[DynamicColumn]) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let total_rows = self.summary.row_count.max(0) as usize;
        let total_cols = cols.len();

        #[derive(Clone, Copy)]
        enum NavCmd {
            MoveBy(isize, isize),
            MoveTo(usize, usize),
        }

        let (copy_pressed, esc_pressed, shift, nav_cmd) = ctx.input(|i| {
            let ctrl = i.modifiers.ctrl || i.modifiers.command;
            let mut ev_copy = false;
            for ev in &i.events {
                if matches!(ev, egui::Event::Copy) {
                    ev_copy = true;
                }
            }
            let copy = ev_copy || (ctrl && i.key_pressed(egui::Key::C));
            let esc = i.key_pressed(egui::Key::Escape);
            let shift = i.modifiers.shift;
            let cur_row = self
                .selection
                .active
                .or(self.selection.anchor)
                .map(|c| c.row)
                .unwrap_or(0);
            let nav = if i.key_pressed(egui::Key::ArrowUp) {
                Some(NavCmd::MoveBy(-1, 0))
            } else if i.key_pressed(egui::Key::ArrowDown) {
                Some(NavCmd::MoveBy(1, 0))
            } else if i.key_pressed(egui::Key::ArrowLeft) {
                Some(NavCmd::MoveBy(0, -1))
            } else if i.key_pressed(egui::Key::ArrowRight) {
                Some(NavCmd::MoveBy(0, 1))
            } else if i.key_pressed(egui::Key::PageUp) {
                Some(NavCmd::MoveBy(-20, 0))
            } else if i.key_pressed(egui::Key::PageDown) {
                Some(NavCmd::MoveBy(20, 0))
            } else if i.key_pressed(egui::Key::Home) {
                let target_r = if ctrl { 0 } else { cur_row };
                Some(NavCmd::MoveTo(target_r, 0))
            } else if i.key_pressed(egui::Key::End) {
                let target_r = if ctrl {
                    total_rows.saturating_sub(1)
                } else {
                    cur_row
                };
                Some(NavCmd::MoveTo(target_r, total_cols.saturating_sub(1)))
            } else {
                None
            };
            (copy, esc, shift, nav)
        });

        if copy_pressed && self.selection.range().is_some() {
            self.copy_selection_tsv(ctx);
        } else if esc_pressed {
            if self.show_sum_picker || self.show_net_picker || self.show_search_cols_popup {
                self.show_sum_picker = false;
                self.show_net_picker = false;
                self.show_search_cols_popup = false;
            } else {
                self.selection.clear();
                self.copied_range = None;
            }
        } else if let Some(cmd) = nav_cmd {
            let prev = self.selection.active.or(self.selection.anchor);
            match cmd {
                NavCmd::MoveBy(dr, dc) => {
                    self.selection
                        .move_by(dr, dc, total_rows, total_cols, shift);
                }
                NavCmd::MoveTo(r, c) => {
                    self.selection.move_to(r, c, total_rows, total_cols, shift);
                }
            }
            if let Some(active) = self.selection.active {
                let row_changed = prev.is_none_or(|p| p.row != active.row)
                    || matches!(cmd, NavCmd::MoveBy(dr, _) if dr != 0);
                let col_changed = prev.is_none_or(|p| p.col != active.col)
                    || matches!(cmd, NavCmd::MoveBy(_, dc) if dc != 0)
                    || matches!(cmd, NavCmd::MoveTo(_, _));
                if row_changed {
                    if total_rows > PAGE_WINDOW_THRESHOLD {
                        self.page_offset = (active.row / PAGE_SIZE) * PAGE_SIZE;
                    }
                    let local_r = active.row.saturating_sub(self.page_offset);
                    self.pending_scroll_to = Some((local_r, None));
                }
                if col_changed {
                    self.pending_hscroll_col = Some(active.col);
                }
            }
        }
    }

    fn render_virtual_grid(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        worker: &DbWorker,
        cols: &[DynamicColumn],
    ) {
        let total_rows = self.summary.row_count.max(0) as usize;
        if cols.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("Selected worksheet has 0 columns (empty worksheet).")
                        .color(TEXT_MUTED),
                );
            });
            return;
        }

        // Windowed paging bar when > 200k rows so f32 scroll stays exact even at 100M+ rows
        if total_rows > PAGE_WINDOW_THRESHOLD {
            let page_end = (self.page_offset + PAGE_SIZE).min(total_rows);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "Windowed View (100M+ Scale): Rows {} – {} of {}",
                        format_count((self.page_offset + 1) as i64),
                        format_count(page_end as i64),
                        format_count(total_rows as i64)
                    ))
                    .monospace()
                    .color(ACCENT)
                    .size(11.5),
                );
                if ui
                    .add_enabled(self.page_offset > 0, egui::Button::new("◀ Prev 100k"))
                    .clicked()
                {
                    self.page_offset = self.page_offset.saturating_sub(PAGE_SIZE);
                    self.pending_vscroll_offset = Some(0.0);
                }
                if ui
                    .add_enabled(page_end < total_rows, egui::Button::new("Next 100k ▶"))
                    .clicked()
                {
                    self.page_offset =
                        (self.page_offset + PAGE_SIZE).min(total_rows.saturating_sub(1));
                    self.pending_vscroll_offset = Some(0.0);
                }
            });
            ui.add_space(2.0);
        } else {
            self.page_offset = 0;
        }

        let page_rows = if total_rows == 0 {
            0
        } else {
            (total_rows - self.page_offset).min(PAGE_SIZE)
        };

        if self.col_widths.len() != cols.len() {
            self.col_widths = cols.iter().map(DynamicColumn::default_width).collect();
        }

        let mut col_x_starts = Vec::with_capacity(cols.len() + 1);
        let mut acc_x = ROW_NUM_COL_WIDTH;
        for w in &self.col_widths {
            col_x_starts.push(acc_x);
            acc_x += *w;
        }
        col_x_starts.push(acc_x);
        let total_content_w = acc_x.max(ui.available_width());
        let total_content_h = HEADER_HEIGHT + (page_rows as f32) * ROW_HEIGHT;

        let mut scroll_area = egui::ScrollArea::both()
            .id_salt("virtual_2d_grid")
            .drag_to_scroll(false)
            .auto_shrink([false, false]);
        if let Some(vy) = self.pending_vscroll_offset.take() {
            scroll_area = scroll_area.vertical_scroll_offset(vy);
        }
        if let Some(hx) = self.pending_hscroll_offset.take() {
            scroll_area = scroll_area.horizontal_scroll_offset(hx);
        }

        let mut clicked_sort: Option<String> = None;
        let mut clicked_filter: Option<(usize, Pos2)> = None;
        let mut pending_begin: Option<(CellCoord, bool)> = None;
        let mut pending_extend: Option<CellCoord> = None;
        let mut pending_row_begin: Option<(usize, bool)> = None;
        let mut pending_row_extend: Option<usize> = None;
        let mut vis_row_bounds: Option<(usize, usize)> = None;
        let mut vis_col_bounds: Option<(usize, usize)> = None;
        let mut viewport_size_out = egui::Vec2::ZERO;
        let mut viewport_min_out = Pos2::ZERO;

        let (
            primary_pressed,
            primary_down,
            primary_released,
            shift_down,
            latest_pos,
            hover_pos,
            widget_dragging,
        ) = ctx.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.pointer.primary_released(),
                i.modifiers.shift,
                i.pointer.latest_pos(),
                i.pointer.hover_pos(),
                ctx.dragged_id().is_some(),
            )
        });

        // Handle active column resize drag globally
        if let Some((col_idx, start_x, start_w)) = self.resizing_col {
            if primary_down && col_idx < self.col_widths.len() {
                ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                if let Some(pos) = latest_pos {
                    self.col_widths[col_idx] = (start_w + (pos.x - start_x)).clamp(52.0, 680.0);
                }
            } else {
                self.resizing_col = None;
            }
        }

        let scroll_out = ui
            .scope(|ui| {
                // Keep scrollbars in dedicated gutters so dragging them never overlaps grid cells.
                ui.style_mut().spacing.scroll.floating = false;
                scroll_area.show_viewport(ui, |ui, viewport| {
                    viewport_size_out = viewport.size();
                    viewport_min_out = viewport.min;
                    let (full_rect, _) = ui.allocate_exact_size(
                        egui::vec2(total_content_w, total_content_h),
                        egui::Sense::hover(),
                    );
                    let origin = full_rect.min;
                    let painter = ui.painter_at(Rect::from_min_size(
                        origin + viewport.min.to_vec2(),
                        viewport.size(),
                    ));

                    // Determine visible row range (in local page coordinates)
                    let body_top_rel = viewport.min.y.max(0.0);
                    let body_bot_rel = (viewport.max.y - HEADER_HEIGHT).max(0.0);
                    let vis_r_start = if page_rows == 0 {
                        0
                    } else {
                        (body_top_rel / ROW_HEIGHT).floor() as usize
                    };
                    let vis_r_end = if page_rows == 0 {
                        0
                    } else {
                        ((body_bot_rel / ROW_HEIGHT).ceil() as usize).min(page_rows - 1)
                    };
                    let vis_r_start = vis_r_start.min(vis_r_end);

                    // Determine visible column range via binary search on `col_x_starts`
                    let vis_x0 = viewport.min.x + ROW_NUM_COL_WIDTH;
                    let vis_x1 = viewport.max.x;
                    let vis_c_start = col_x_starts
                        .partition_point(|&x| x <= vis_x0)
                        .saturating_sub(1)
                        .min(cols.len().saturating_sub(1));
                    let vis_c_end = col_x_starts
                        .partition_point(|&x| x < vis_x1)
                        .saturating_sub(1)
                        .max(vis_c_start)
                        .min(cols.len().saturating_sub(1));

                    if page_rows > 0 {
                        let vis_r_max = ((body_bot_rel - 1.0).max(0.0) / ROW_HEIGHT)
                            .floor()
                            .min((page_rows - 1) as f32)
                            as usize;
                        vis_row_bounds = Some((
                            self.page_offset + vis_r_start,
                            self.page_offset + vis_r_max.max(vis_r_start),
                        ));
                    }
                    if !cols.is_empty() {
                        vis_col_bounds = Some((vis_c_start, vis_c_end));
                    }

                    // Handle pending vertical scroll_to from arrow/Page/Home/End navigation
                    if let Some((local_r, _)) = self.pending_scroll_to.take() {
                        let row_y = local_r as f32 * ROW_HEIGHT;
                        let vis_h = (viewport.height() - HEADER_HEIGHT).max(ROW_HEIGHT);
                        if row_y < body_top_rel {
                            self.pending_vscroll_offset = Some(row_y);
                        } else if row_y + ROW_HEIGHT > body_top_rel + vis_h {
                            self.pending_vscroll_offset =
                                Some((row_y + ROW_HEIGHT - vis_h).max(0.0));
                        }
                    }

                    // Handle pending horizontal scroll from Left/Right/Home/End navigation
                    if let Some(target_c) = self.pending_hscroll_col.take() {
                        if target_c < cols.len() {
                            let col_left = col_x_starts[target_c];
                            let col_right = col_x_starts[target_c + 1];
                            if col_left < viewport.min.x + ROW_NUM_COL_WIDTH {
                                self.pending_hscroll_offset =
                                    Some((col_left - ROW_NUM_COL_WIDTH).max(0.0));
                            } else if col_right > viewport.max.x {
                                self.pending_hscroll_offset = Some(
                                    (col_right - viewport.width())
                                        .min(col_left - ROW_NUM_COL_WIDTH)
                                        .max(0.0),
                                );
                            }
                        }
                    }

                    // Render visible data rows first (so frozen header paints cleanly on top)
                    let body_clip_rect = Rect::from_min_max(
                        Pos2::new(
                            origin.x + viewport.min.x + ROW_NUM_COL_WIDTH,
                            origin.y + viewport.min.y + HEADER_HEIGHT,
                        ),
                        Pos2::new(origin.x + viewport.max.x, origin.y + viewport.max.y),
                    );
                    let row_num_clip_rect = Rect::from_min_max(
                        Pos2::new(
                            origin.x + viewport.min.x,
                            origin.y + viewport.min.y + HEADER_HEIGHT,
                        ),
                        Pos2::new(
                            origin.x + viewport.min.x + ROW_NUM_COL_WIDTH,
                            origin.y + viewport.max.y,
                        ),
                    );
                    let active_sel_range = self.selection.range();

                    if page_rows > 0 {
                        for local_r in vis_r_start..=vis_r_end {
                            let global_r = self.page_offset + local_r;
                            let y0 = origin.y + HEADER_HEIGHT + (local_r as f32) * ROW_HEIGHT;
                            let row_rect = Rect::from_min_size(
                                Pos2::new(origin.x + viewport.min.x, y0),
                                egui::vec2(viewport.width(), ROW_HEIGHT),
                            );
                            let row_hovered = hover_pos.is_some_and(|p| {
                                body_clip_rect.contains(p) && p.y >= y0 && p.y <= y0 + ROW_HEIGHT
                            });
                            let row_opt = self.cached_row_at(global_r);
                            let is_pre_hdr = row_opt.is_some_and(|r| r.row_kind == "pre_header");
                            let is_hdr_row = row_opt.is_some_and(|r| r.row_kind == "header");
                            let is_blank_r = row_opt.is_some_and(|r| r.is_blank_row);

                            let base_bg = if row_hovered {
                                BG_ROW_HOVER
                            } else if is_hdr_row {
                                ACCENT.gamma_multiply(0.14)
                            } else if local_r % 2 == 1 {
                                BG_ROW_STRIPE
                            } else {
                                BG_SURFACE
                            };
                            painter.rect_filled(row_rect, 0.0, base_bg);

                            // Visible data cells
                            for col_idx in vis_c_start..=vis_c_end {
                                let x0 = origin.x + col_x_starts[col_idx];
                                let w = self.col_widths[col_idx];
                                let cell_rect = Rect::from_min_size(
                                    Pos2::new(x0, y0),
                                    egui::vec2(w, ROW_HEIGHT),
                                );
                                let coord = CellCoord {
                                    row: global_r,
                                    col: col_idx,
                                };
                                let in_sel = self.selection.contains(global_r, col_idx);
                                let is_anchor = self.selection.is_anchor(global_r, col_idx);
                                if is_anchor {
                                    painter.rect_filled(
                                        cell_rect,
                                        0.0,
                                        theme::accent_anchor_bg(),
                                    );
                                } else if in_sel {
                                    painter.rect_filled(cell_rect, 0.0, theme::accent_cell_bg());
                                }

                                // Cell pointer selection
                                if self.popover.is_none()
                                    && self.resizing_col.is_none()
                                    && !widget_dragging
                                {
                                    if let Some(pos) = latest_pos {
                                        if body_clip_rect.contains(pos) && cell_rect.contains(pos)
                                        {
                                            if primary_pressed {
                                                pending_begin = Some((coord, shift_down));
                                            } else if self.selection.is_dragging && primary_down {
                                                if self.selection.is_row_drag {
                                                    pending_row_extend = Some(global_r);
                                                } else {
                                                    pending_extend = Some(coord);
                                                }
                                            }
                                        }
                                    }
                                }

                                // Paint text
                                if let Some(row_data) = row_opt {
                                    if let Some(val_idx) = col_idx.checked_sub(self.col_slice_start)
                                    {
                                        if let Some(Some(val)) = row_data.values.get(val_idx) {
                                            let col_meta = &cols[col_idx];
                                            let (ct, has_f) =
                                                row_data.cell_type_at(col_meta.col_pos);
                                            let txt_col = if ct == CellType::Error {
                                                DANGER
                                            } else if is_pre_hdr {
                                                TEXT_MUTED
                                            } else if has_f {
                                                Color32::from_rgb(0xB8, 0xDF, 0xFF)
                                            } else {
                                                TEXT_PRIMARY
                                            };
                                            let is_right = ct == CellType::Number;
                                            let font = if is_right || ct == CellType::Date {
                                                egui::FontId::monospace(11.5)
                                            } else {
                                                egui::FontId::proportional(12.0)
                                            };
                                            let display_val = if self.clean_numbers_display
                                                && ct == CellType::Number
                                            {
                                                format_clean_excel_number(val)
                                            } else {
                                                Cow::Borrowed(val.as_str())
                                            };
                                            let galley = ui.fonts(|f| {
                                                f.layout_no_wrap(
                                                    display_val.replace(['\r', '\n'], " "),
                                                    font,
                                                    txt_col,
                                                )
                                            });
                                            let cell_clip = painter.with_clip_rect(
                                                cell_rect.shrink2(egui::vec2(5.0, 1.0)),
                                            );
                                            let text_pos = if is_right {
                                                Pos2::new(
                                                    (cell_rect.right() - 6.0 - galley.size().x)
                                                        .max(cell_rect.left() + 5.0),
                                                    cell_rect.center().y - galley.size().y * 0.5,
                                                )
                                            } else {
                                                Pos2::new(
                                                    cell_rect.left() + 6.0,
                                                    cell_rect.center().y - galley.size().y * 0.5,
                                                )
                                            };
                                            cell_clip.galley(text_pos, galley, txt_col);
                                        }
                                    }
                                } else if col_idx == vis_c_start {
                                    painter.text(
                                        Pos2::new(cell_rect.left() + 6.0, cell_rect.center().y),
                                        egui::Align2::LEFT_CENTER,
                                        "...",
                                        egui::FontId::monospace(11.0),
                                        TEXT_MUTED,
                                    );
                                }

                                painter.line_segment(
                                    [cell_rect.right_top(), cell_rect.right_bottom()],
                                    Stroke::new(0.5_f32, BORDER.gamma_multiply(0.5)),
                                );
                            }

                            painter.line_segment(
                                [row_rect.left_bottom(), row_rect.right_bottom()],
                                Stroke::new(0.5_f32, BORDER.gamma_multiply(0.55)),
                            );

                            // Pinned Excel Row Number cell on the left (`viewport.min.x`)
                            let rn_rect = Rect::from_min_size(
                                Pos2::new(origin.x + viewport.min.x, y0),
                                egui::vec2(ROW_NUM_COL_WIDTH, ROW_HEIGHT),
                            );
                            if self.popover.is_none()
                                && self.resizing_col.is_none()
                                && !widget_dragging
                            {
                                if let Some(pos) = latest_pos {
                                    if row_num_clip_rect.contains(pos) && rn_rect.contains(pos) {
                                        if primary_pressed {
                                            pending_row_begin = Some((global_r, shift_down));
                                        } else if self.selection.is_dragging
                                            && self.selection.is_row_drag
                                            && primary_down
                                        {
                                            pending_row_extend = Some(global_r);
                                        }
                                    }
                                }
                            }
                            let row_in_sel = active_sel_range
                                .is_some_and(|r| global_r >= r.r_min && global_r <= r.r_max);
                            let rn_bg = if row_in_sel {
                                ACCENT.gamma_multiply(0.22)
                            } else {
                                BG_ELEVATED
                            };
                            painter.rect_filled(rn_rect, 0.0, rn_bg);
                            painter.rect_stroke(
                                rn_rect,
                                0.0,
                                Stroke::new(0.5_f32, BORDER),
                                egui::StrokeKind::Inside,
                            );
                            let rn_txt = if let Some(rd) = row_opt {
                                if rd.excel_row > 0 {
                                    if is_blank_r {
                                        format!("{} ·", rd.excel_row)
                                    } else {
                                        rd.excel_row.to_string()
                                    }
                                } else {
                                    (global_r + 1).to_string()
                                }
                            } else {
                                (global_r + 1).to_string()
                            };
                            painter.text(
                                Pos2::new(rn_rect.right() - 8.0, rn_rect.center().y),
                                egui::Align2::RIGHT_CENTER,
                                rn_txt,
                                egui::FontId::monospace(11.0),
                                if row_in_sel {
                                    TEXT_PRIMARY
                                } else if is_blank_r {
                                    TEXT_MUTED.gamma_multiply(0.7)
                                } else {
                                    TEXT_MUTED
                                },
                            );
                        }
                    }

                    let body_painter = painter.with_clip_rect(body_clip_rect);
                    let range_to_clipped_rect = |range: CellRange| -> Option<Rect> {
                        if page_rows == 0 || cols.is_empty() {
                            return None;
                        }
                        let page_start = self.page_offset;
                        let page_end = self.page_offset + page_rows;
                        if range.r_max < page_start || range.r_min >= page_end {
                            return None;
                        }
                        let local_r_min = range.r_min.saturating_sub(page_start);
                        let local_r_max = (range.r_max - page_start).min(page_rows - 1);
                        let c_min = range.c_min.min(cols.len() - 1);
                        let c_max = range.c_max.min(cols.len() - 1);
                        let raw_top = origin.y
                            + HEADER_HEIGHT
                            + (local_r_min as f32) * ROW_HEIGHT
                            - if range.r_min < page_start { 16.5 } else { 0.0 };
                        let raw_bot = origin.y
                            + HEADER_HEIGHT
                            + ((local_r_max + 1) as f32) * ROW_HEIGHT
                            + if range.r_max >= page_end { 16.5 } else { 0.0 };
                        let raw_left = origin.x + col_x_starts[c_min];
                        let raw_right = origin.x + col_x_starts[c_max + 1];
                        if raw_right <= body_clip_rect.left()
                            || raw_left >= body_clip_rect.right()
                            || raw_bot <= body_clip_rect.top()
                            || raw_top >= body_clip_rect.bottom()
                        {
                            return None;
                        }

                        const PERIOD: f32 = 5.5;
                        let top = if raw_top < body_clip_rect.top() - 16.5 {
                            raw_top + ((body_clip_rect.top() - 11.0 - raw_top) / PERIOD).floor() * PERIOD
                        } else {
                            raw_top
                        };
                        let bot = if raw_bot > body_clip_rect.bottom() + 16.5 {
                            raw_bot - ((raw_bot - (body_clip_rect.bottom() + 11.0)) / PERIOD).floor() * PERIOD
                        } else {
                            raw_bot
                        };
                        let left = if raw_left < body_clip_rect.left() - 16.5 {
                            raw_left + ((body_clip_rect.left() - 11.0 - raw_left) / PERIOD).floor() * PERIOD
                        } else {
                            raw_left
                        };
                        let right = if raw_right > body_clip_rect.right() + 16.5 {
                            raw_right - ((raw_right - (body_clip_rect.right() + 11.0)) / PERIOD).floor() * PERIOD
                        } else {
                            raw_right
                        };
                        Some(Rect::from_min_max(Pos2::new(left, top), Pos2::new(right, bot)))
                    };

                    if let Some(cr_rect) = self.copied_range.and_then(range_to_clipped_rect) {
                        let t = ui.input(|i| i.time) as f32;
                        theme::draw_dotted_rect(
                            &body_painter,
                            cr_rect.shrink(0.5),
                            ACCENT,
                            1.5,
                            t * 24.0,
                        );
                        ctx.request_repaint_after(Duration::from_millis(80));
                    }
                    if let Some(sr_rect) = active_sel_range.and_then(range_to_clipped_rect) {
                        theme::draw_dotted_rect(
                            &body_painter,
                            sr_rect.shrink(0.5),
                            theme::accent_dot_border(),
                            1.5,
                            0.0,
                        );
                    }

                    // Frozen Header Row (pinned at `viewport.min.y`)
                    let hdr_y = origin.y + viewport.min.y;
                    let hdr_clip_rect = Rect::from_min_max(
                        Pos2::new(origin.x + viewport.min.x + ROW_NUM_COL_WIDTH, hdr_y),
                        Pos2::new(origin.x + viewport.max.x, hdr_y + HEADER_HEIGHT),
                    );
                    let hdr_hit_rect = Rect::from_min_max(
                        hdr_clip_rect.min,
                        Pos2::new(hdr_clip_rect.right() + 2.0, hdr_clip_rect.bottom()),
                    );
                    let hdr_painter = painter.with_clip_rect(hdr_clip_rect);
                    for col_idx in vis_c_start..=vis_c_end {
                        let x0 = origin.x + col_x_starts[col_idx];
                        let w = self.col_widths[col_idx];
                        let hdr_rect = Rect::from_min_size(
                            Pos2::new(x0, hdr_y),
                            egui::vec2(w, HEADER_HEIGHT),
                        );
                        let col = &cols[col_idx];

                        hdr_painter.rect_filled(hdr_rect, 0.0, BG_ELEVATED);
                        hdr_painter.rect_stroke(
                            hdr_rect,
                            0.0,
                            Stroke::new(0.75_f32, BORDER),
                            egui::StrokeKind::Inside,
                        );

                        // Resize handle on right edge (6px wide)
                        let resize_rect = Rect::from_min_max(
                            Pos2::new(hdr_rect.right() - 4.0, hdr_rect.top()),
                            Pos2::new(hdr_rect.right() + 2.0, hdr_rect.bottom()),
                        );
                        if self.popover.is_none() {
                            if let Some(pos) = latest_pos {
                                if hdr_hit_rect.contains(pos) && resize_rect.contains(pos) {
                                    ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                                    if primary_pressed && !widget_dragging {
                                        self.resizing_col = Some((col_idx, pos.x, w));
                                    }
                                }
                            }
                        }

                        // Filter icon rect (`15x15`)
                        let filt_rect = Rect::from_center_size(
                            Pos2::new(hdr_rect.right() - 13.0, hdr_rect.center().y),
                            egui::vec2(15.0, 15.0),
                        );
                        let sort_rect = Rect::from_min_max(
                            hdr_rect.min,
                            Pos2::new(
                                (filt_rect.left() - 3.0).max(hdr_rect.left() + 6.0),
                                hdr_rect.bottom(),
                            ),
                        );

                        let is_filt_active = self.filter.has_column_filter(&col.internal_id)
                            || self
                                .popover
                                .as_ref()
                                .is_some_and(|p| p.col_id == col.internal_id);
                        let filt_hovered = self.popover.is_none()
                            && hover_pos.is_some_and(|p| hdr_clip_rect.contains(p) && filt_rect.contains(p));
                        theme::draw_filter_chevron(
                            &hdr_painter,
                            filt_rect,
                            is_filt_active,
                            filt_hovered,
                        );

                        if primary_pressed
                            && self.popover.is_none()
                            && self.resizing_col.is_none()
                            && !widget_dragging
                        {
                            if let Some(pos) = latest_pos {
                                if hdr_clip_rect.contains(pos) {
                                    if filt_rect.contains(pos) {
                                        clicked_filter = Some((
                                            col_idx,
                                            Pos2::new(
                                                hdr_rect.left().max(hdr_clip_rect.left()),
                                                hdr_rect.bottom() + 2.0,
                                            ),
                                        ));
                                    } else if sort_rect.contains(pos) {
                                        clicked_sort = Some(col.internal_id.clone());
                                    }
                                }
                            }
                        }

                        // Header label + duplicate/blank styling + sort triangle
                        let is_sorted = self
                            .sort
                            .as_ref()
                            .is_some_and(|s| s.col_id == col.internal_id);
                        let hdr_color = if col.is_blank_header {
                            TEXT_MUTED
                        } else {
                            TEXT_PRIMARY
                        };
                        let hdr_galley = ui.fonts(|f| {
                            f.layout_no_wrap(
                                col.display_header.clone(),
                                egui::FontId::proportional(12.0),
                                hdr_color,
                            )
                        });
                        let text_clip_rect = Rect::from_min_max(
                            Pos2::new(sort_rect.left() + 4.0, sort_rect.top() + 2.0),
                            Pos2::new(
                                (sort_rect.right() - if is_sorted { 15.0 } else { 4.0 })
                                    .max(sort_rect.left() + 6.0),
                                sort_rect.bottom() - 2.0,
                            ),
                        )
                        .intersect(hdr_clip_rect);
                        let hdr_clip = hdr_painter.with_clip_rect(text_clip_rect);
                        hdr_clip.galley(
                            Pos2::new(
                                sort_rect.left() + 6.0,
                                sort_rect.center().y - hdr_galley.size().y * 0.5,
                            ),
                            hdr_galley,
                            hdr_color,
                        );

                        if let Some(s) = &self.sort {
                            if s.col_id == col.internal_id {
                                theme::draw_sort_triangle(
                                    &hdr_painter,
                                    Pos2::new(sort_rect.right() - 8.0, sort_rect.center().y),
                                    s.ascending,
                                    ACCENT,
                                );
                            }
                        }
                    }

                    // Top-left corner frozen cell (`Excel Row`)
                    let corner_rect = Rect::from_min_size(
                        Pos2::new(origin.x + viewport.min.x, hdr_y),
                        egui::vec2(ROW_NUM_COL_WIDTH, HEADER_HEIGHT),
                    );
                    painter.rect_filled(corner_rect, 0.0, BG_ELEVATED);
                    painter.rect_stroke(
                        corner_rect,
                        0.0,
                        Stroke::new(1.0_f32, BORDER),
                        egui::StrokeKind::Inside,
                    );
                    painter.text(
                        corner_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "Row #",
                        egui::FontId::proportional(11.5),
                        TEXT_MUTED,
                    );
                })
            })
            .inner;

        // Apply selection begin/extend (cell and Row # gutter) and 2D edge auto-scroll
        if let Some((coord, is_shift)) = pending_begin {
            if let Some(focused_id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(focused_id));
            }
            self.selection.begin_selection(coord, is_shift);
        }
        if let Some((row, is_shift)) = pending_row_begin {
            if let Some(focused_id) = ctx.memory(|m| m.focused()) {
                ctx.memory_mut(|m| m.surrender_focus(focused_id));
            }
            self.selection.begin_row_selection(row, cols.len(), is_shift);
        }
        if let Some(coord) = pending_extend {
            self.selection.extend_drag(coord);
        }
        if let Some(row) = pending_row_extend {
            self.selection.extend_row_drag(row, cols.len());
        }

        if self.selection.is_dragging
            && primary_down
            && !widget_dragging
            && self.popover.is_none()
            && page_rows > 0
            && !cols.is_empty()
        {
            let body_vp = Rect::from_min_max(
                Pos2::new(
                    scroll_out.inner_rect.left() + ROW_NUM_COL_WIDTH,
                    scroll_out.inner_rect.top() + HEADER_HEIGHT,
                ),
                scroll_out.inner_rect.max,
            );
            if let (Some(pos), Some((vis_min, vis_max))) = (latest_pos, vis_row_bounds) {
                // Determine pointer's current column when horizontally within the data viewport
                let pointer_col = if pos.x >= body_vp.left() && pos.x <= body_vp.right() {
                    let content_x = viewport_min_out.x + (pos.x - scroll_out.inner_rect.left());
                    Some(
                        col_x_starts
                            .partition_point(|&x| x <= content_x)
                            .saturating_sub(1)
                            .min(cols.len() - 1),
                    )
                } else {
                    None
                };

                // Vertical edge auto-scroll
                let mut v_dir: Option<(isize, usize, u128)> = None;
                if pos.y > body_vp.bottom() {
                    let (st, ms) = autoscroll_pace(pos.y - body_vp.bottom());
                    v_dir = Some((1, st, ms));
                } else if pos.y < body_vp.top() {
                    let (st, ms) = autoscroll_pace(body_vp.top() - pos.y);
                    v_dir = Some((-1, st, ms));
                }
                if let Some((dir, step, ms)) = v_dir {
                    if self.last_autoscroll.elapsed().as_millis() >= ms {
                        self.last_autoscroll = Instant::now();
                        let cur_r = self.selection.active.map(|c| c.row).unwrap_or(vis_max);
                        let target_c = pointer_col
                            .or_else(|| self.selection.active.map(|c| c.col))
                            .unwrap_or(0)
                            .min(cols.len() - 1);
                        let next_r = if dir > 0 {
                            cur_r.max(vis_max).saturating_add(step).min(total_rows - 1)
                        } else {
                            cur_r.min(vis_min).saturating_sub(step)
                        };
                        if self.selection.is_row_drag {
                            self.selection.extend_row_drag(next_r, cols.len());
                        } else {
                            self.selection.extend_drag(CellCoord {
                                row: next_r,
                                col: target_c,
                            });
                        }
                        if total_rows > PAGE_WINDOW_THRESHOLD {
                            self.page_offset = (next_r / PAGE_SIZE) * PAGE_SIZE;
                        }
                        self.pending_scroll_to =
                            Some((next_r.saturating_sub(self.page_offset), None));
                    }
                    ctx.request_repaint();
                }

                // Horizontal edge auto-scroll (cell/range drags only)
                if !self.selection.is_row_drag {
                    let mut h_dir: Option<(isize, u128)> = None;
                    if pos.x > body_vp.right() {
                        h_dir = Some((1, h_autoscroll_pace(pos.x - body_vp.right())));
                    } else if pos.x < body_vp.left() {
                        h_dir = Some((-1, h_autoscroll_pace(body_vp.left() - pos.x)));
                    }
                    if let Some((dir, ms)) = h_dir {
                        if self.last_h_autoscroll.elapsed().as_millis() >= ms {
                            self.last_h_autoscroll = Instant::now();
                            let cur_c = self
                                .selection
                                .active
                                .map(|c| c.col)
                                .unwrap_or(0)
                                .min(cols.len() - 1);
                            let target_r = if pos.y >= body_vp.top() && pos.y <= body_vp.bottom() {
                                let local_y =
                                    pos.y - body_vp.top() + viewport_min_out.y.max(0.0);
                                let local_r = (local_y / ROW_HEIGHT).floor().max(0.0) as usize;
                                (self.page_offset + local_r).min(total_rows - 1)
                            } else {
                                self.selection
                                    .active
                                    .map(|c| c.row)
                                    .unwrap_or(vis_min)
                                    .min(total_rows - 1)
                            };
                            let (vis_c_min, vis_c_max) =
                                vis_col_bounds.unwrap_or((0, cols.len() - 1));
                            let next_c = if dir > 0 {
                                cur_c.max(vis_c_max).saturating_add(1).min(cols.len() - 1)
                            } else {
                                cur_c.min(vis_c_min).saturating_sub(1)
                            };
                            self.selection.extend_drag(CellCoord {
                                row: target_r,
                                col: next_c,
                            });
                            if dir > 0 {
                                let col_left = col_x_starts[next_c];
                                let col_right = col_x_starts[next_c + 1];
                                if col_right > viewport_min_out.x + viewport_size_out.x {
                                    self.pending_hscroll_offset = Some(
                                        (col_right - viewport_size_out.x)
                                            .min(col_left - ROW_NUM_COL_WIDTH)
                                            .max(0.0),
                                    );
                                }
                            } else {
                                let col_left = col_x_starts[next_c];
                                if col_left < viewport_min_out.x + ROW_NUM_COL_WIDTH {
                                    self.pending_hscroll_offset =
                                        Some((col_left - ROW_NUM_COL_WIDTH).max(0.0));
                                }
                            }
                        }
                        ctx.request_repaint();
                    }
                }
            }
        }

        if primary_released || !primary_down {
            self.selection.end_drag();
        }

        if let Some(col_idx) = clicked_filter.as_ref().map(|(i, _)| *i) {
            let anchor = clicked_filter.unwrap().1;
            self.open_column_filter_popover(col_idx, anchor, worker, cols);
            return;
        }
        if let Some(col_id) = clicked_sort {
            self.cycle_sort(&col_id, worker);
            return;
        }

        // Virtualized 2D prefetching (rows + columns!)
        if let (Some((vis_r_min, vis_r_max)), Some((vis_c_min, vis_c_max))) =
            (vis_row_bounds, vis_col_bounds)
        {
            let row_end = self.cache_offset + self.cached_rows.len();
            let row_miss = vis_r_min < self.cache_offset || vis_r_max >= row_end;
            let row_near_top =
                self.cache_offset > 0 && vis_r_min < self.cache_offset + PREFETCH_ROW_MARGIN;
            let row_near_bot = row_end < total_rows && vis_r_max + PREFETCH_ROW_MARGIN >= row_end;

            let col_end = self.col_slice_start + self.col_slice_count;
            let col_miss = vis_c_min < self.col_slice_start || vis_c_max >= col_end;
            let col_near_left =
                self.col_slice_start > 0 && vis_c_min < self.col_slice_start + COL_PREFETCH_MARGIN;
            let col_near_right = col_end < cols.len() && vis_c_max + COL_PREFETCH_MARGIN >= col_end;

            if (row_miss
                || row_near_top
                || row_near_bot
                || col_miss
                || col_near_left
                || col_near_right)
                && total_rows > 0
            {
                let want_row_offset = vis_r_min.saturating_sub(100);
                let want_col_start = vis_c_min.saturating_sub(8);
                let want_col_count = (vis_c_max - want_col_start + 16).max(COL_CACHE_WINDOW);

                let same = self.in_flight_slice.is_some_and(|(qid, ro, cs, cc)| {
                    qid == self.query_id
                        && ro == want_row_offset
                        && cs == want_col_start
                        && cc == want_col_count
                });
                if !same {
                    if let Some(target) = self.active_target.clone() {
                        self.in_flight_slice = Some((
                            self.query_id,
                            want_row_offset,
                            want_col_start,
                            want_col_count,
                        ));
                        worker.send(WorkerRequest::QuerySlice {
                            query_id: self.query_id,
                            target,
                            col_slice_start: want_col_start,
                            col_slice_count: want_col_count,
                            filter: self.filter.clone(),
                            sort: self.sort.clone(),
                            offset: want_row_offset,
                            limit: CACHE_ROW_WINDOW,
                        });
                    }
                }
            }
        }
    }

    fn cycle_sort(&mut self, col_id: &str, worker: &DbWorker) {
        self.sort = match &self.sort {
            Some(s) if s.col_id == col_id && s.ascending => Some(SortSpec {
                col_id: col_id.to_string(),
                ascending: false,
            }),
            Some(s) if s.col_id == col_id && !s.ascending => None,
            _ => Some(SortSpec {
                col_id: col_id.to_string(),
                ascending: true,
            }),
        };
        self.trigger_requery(worker);
    }

    fn open_column_filter_popover(
        &mut self,
        col_idx: usize,
        anchor: Pos2,
        worker: &DbWorker,
        cols: &[DynamicColumn],
    ) {
        let Some(col) = cols.get(col_idx) else {
            return;
        };
        if self
            .popover
            .as_ref()
            .is_some_and(|p| p.col_id == col.internal_id)
        {
            self.popover = None;
            return;
        }
        let Some(target) = self.active_target.clone() else {
            return;
        };
        self.distinct_req_seq = self.distinct_req_seq.wrapping_add(1);
        let req_id = self.distinct_req_seq;
        let existing = self
            .filter
            .columns
            .get(&col.internal_id)
            .cloned()
            .unwrap_or_default();

        let (select_all, checked_values, include_blanks, checklist_touched) =
            match &existing.selected_values {
                Some(vals) => (
                    false,
                    vals.iter().cloned().collect(),
                    existing.include_blanks,
                    true,
                ),
                None => (true, HashSet::new(), true, false),
            };

        let initial_search = existing.text_contains.clone();
        self.popover = Some(FilterPopoverState {
            col_id: col.internal_id.clone(),
            display_name: format!("{} ({})", col.display_header, col.internal_id),
            kind: col.inferred_kind,
            anchor,
            request_id: req_id,
            loading: true,
            error: None,
            items: Vec::new(),
            search_text: existing.text_contains,
            search_dirty_since: None,
            range_dirty_since: None,
            just_opened: true,
            checklist_touched,
            select_all,
            checked_values,
            include_blanks,
            min_val: existing.min_val,
            max_val: existing.max_val,
            non_zero_only: existing.non_zero_only,
            cell_type_filter: existing.cell_type_filter,
        });

        worker.send(WorkerRequest::QueryDistinct {
            request_id: req_id,
            target,
            col_id: col.internal_id.clone(),
            filter: self.filter.clone(),
            search: initial_search,
        });
    }

    fn apply_popover_filter(&mut self, worker: &DbWorker) {
        let Some(pop) = &self.popover else {
            return;
        };
        let col_id = pop.col_id.clone();
        let mut cf = ColumnFilter {
            text_contains: if pop.checklist_touched && !pop.select_all {
                String::new()
            } else {
                pop.search_text.clone()
            },
            selected_values: None,
            include_blanks: pop.include_blanks,
            min_val: pop.min_val.clone(),
            max_val: pop.max_val.clone(),
            non_zero_only: pop.non_zero_only,
            cell_type_filter: pop.cell_type_filter,
        };
        if pop.checklist_touched && !pop.select_all {
            let mut vals: Vec<String> = pop.checked_values.iter().cloned().collect();
            vals.sort();
            cf.selected_values = Some(vals);
        }
        if cf.is_empty() {
            self.filter.clear_column(&col_id);
        } else {
            self.filter.columns.insert(col_id, cf);
        }
        self.trigger_requery(worker);
    }

    fn render_filter_popover(&mut self, ctx: &egui::Context, worker: &DbWorker) {
        let Some(pop) = &mut self.popover else {
            return;
        };
        let mut auto_apply = false;

        if let Some(since) = pop.search_dirty_since {
            if since.elapsed().as_millis() >= DEBOUNCE_MS {
                pop.search_dirty_since = None;
                self.distinct_req_seq = self.distinct_req_seq.wrapping_add(1);
                pop.request_id = self.distinct_req_seq;
                pop.loading = true;
                if let Some(target) = self.active_target.clone() {
                    worker.send(WorkerRequest::QueryDistinct {
                        request_id: pop.request_id,
                        target,
                        col_id: pop.col_id.clone(),
                        filter: self.filter.clone(),
                        search: pop.search_text.clone(),
                    });
                }
                auto_apply = true;
            } else {
                ctx.request_repaint_after(Duration::from_millis(40));
            }
        }

        if let Some(since) = pop.range_dirty_since {
            if since.elapsed().as_millis() >= DEBOUNCE_MS {
                pop.range_dirty_since = None;
                auto_apply = true;
            } else {
                ctx.request_repaint_after(Duration::from_millis(40));
            }
        }

        let col_id = pop.col_id.clone();
        let display_name = pop.display_name.clone();
        let kind = pop.kind;
        let just_opened = pop.just_opened;
        pop.just_opened = false;
        let screen_rect = ctx.screen_rect();
        let pop_w = 285.0_f32;
        let clamped_x = pop
            .anchor
            .x
            .min(screen_rect.right() - pop_w - 12.0)
            .max(8.0);
        let clamped_y = pop.anchor.y.min(screen_rect.bottom() - 380.0).max(42.0);

        let mut close_pop = false;
        let mut clear_col = false;
        let mut set_sort: Option<Option<SortSpec>> = None;

        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            close_pop = true;
        }

        let area_resp = egui::Area::new(egui::Id::new("col_filter_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(clamped_x, clamped_y))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(BG_SURFACE)
                    .stroke(Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.75)))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(pop_w);
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("X").clicked() {
                                close_pop = true;
                            }
                            ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("Filter: {display_name}")).strong(),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&display_name);
                            });
                        });
                        ui.separator();

                        ui.horizontal(|ui| {
                            if ui.small_button("Sort Asc").clicked() {
                                set_sort = Some(Some(SortSpec {
                                    col_id: col_id.clone(),
                                    ascending: true,
                                }));
                            }
                            if ui.small_button("Sort Desc").clicked() {
                                set_sort = Some(Some(SortSpec {
                                    col_id: col_id.clone(),
                                    ascending: false,
                                }));
                            }
                            if self.sort.as_ref().is_some_and(|s| s.col_id == col_id)
                                && ui.small_button("Clear Sort").clicked()
                            {
                                set_sort = Some(None);
                            }
                        });
                        ui.add_space(4.0);

                        ui.label(RichText::new("Search values:").color(TEXT_MUTED).size(11.5));
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut pop.search_text)
                                    .hint_text("Type to filter...")
                                    .desired_width(pop_w - 8.0),
                            )
                            .changed()
                        {
                            pop.search_dirty_since = Some(Instant::now());
                        }

                        if kind.is_numeric() {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Min:").size(11.5).color(TEXT_MUTED));
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut pop.min_val)
                                            .desired_width(72.0),
                                    )
                                    .changed()
                                {
                                    pop.range_dirty_since = Some(Instant::now());
                                }
                                ui.label(RichText::new("Max:").size(11.5).color(TEXT_MUTED));
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut pop.max_val)
                                            .desired_width(72.0),
                                    )
                                    .changed()
                                {
                                    pop.range_dirty_since = Some(Instant::now());
                                }
                            });
                            if ui
                                .checkbox(&mut pop.non_zero_only, "Non-zero only (!= 0)")
                                .changed()
                            {
                                auto_apply = true;
                            }
                        }

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui.checkbox(&mut pop.select_all, "(Select All)").changed() {
                                pop.checklist_touched = true;
                                if pop.select_all {
                                    pop.checked_values =
                                        pop.items.iter().filter_map(|i| i.value.clone()).collect();
                                    pop.include_blanks = true;
                                } else {
                                    pop.checked_values.clear();
                                    pop.include_blanks = false;
                                }
                                auto_apply = true;
                            }
                            if pop.loading {
                                ui.spinner();
                            }
                        });

                        if let Some(err) = &pop.error {
                            ui.colored_label(DANGER, err);
                        }

                        egui::ScrollArea::vertical()
                            .id_salt("filter_pop_list")
                            .max_height(175.0)
                            .show(ui, |ui| {
                                for item in &pop.items {
                                    match &item.value {
                                        None => {
                                            ui.horizontal(|ui| {
                                                if ui
                                                    .checkbox(&mut pop.include_blanks, "(Blanks)")
                                                    .changed()
                                                {
                                                    pop.checklist_touched = true;
                                                    pop.select_all = false;
                                                    auto_apply = true;
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(Align::Center),
                                                    |ui| {
                                                        ui.label(
                                                            RichText::new(format_count(item.count))
                                                                .color(TEXT_MUTED)
                                                                .monospace()
                                                                .size(11.0),
                                                        );
                                                    },
                                                );
                                            });
                                        }
                                        Some(val) => {
                                            let mut checked = pop.checked_values.contains(val);
                                            ui.with_layout(
                                                egui::Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    ui.label(
                                                        RichText::new(format_count(item.count))
                                                            .color(TEXT_MUTED)
                                                            .monospace()
                                                            .size(11.0),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::left_to_right(Align::Center),
                                                        |ui| {
                                                            let short = truncate_display(val, 26);
                                                            let cb = ui
                                                                .checkbox(&mut checked, short.as_ref())
                                                                .on_hover_text(val);
                                                            if cb.changed() {
                                                                pop.checklist_touched = true;
                                                                pop.select_all = false;
                                                                if checked {
                                                                    pop.checked_values
                                                                        .insert(val.clone());
                                                                } else {
                                                                    pop.checked_values.remove(val);
                                                                }
                                                                auto_apply = true;
                                                            }
                                                        },
                                                    );
                                                },
                                            );
                                        }
                                    }
                                }
                            });

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Clear Filter").clicked() {
                                clear_col = true;
                            }
                            if ui.button("Done").clicked() {
                                close_pop = true;
                            }
                        });
                    });
            });

        if !just_opened && ctx.input(|i| i.pointer.primary_pressed()) {
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                if !area_resp.response.rect.contains(pos) {
                    close_pop = true;
                }
            }
        }

        let has_pending_dirty = self
            .popover
            .as_ref()
            .is_some_and(|p| p.search_dirty_since.is_some() || p.range_dirty_since.is_some());

        if let Some(new_sort) = set_sort {
            self.sort = new_sort;
            if has_pending_dirty {
                self.apply_popover_filter(worker);
            } else {
                self.trigger_requery(worker);
            }
            self.popover = None;
            return;
        }
        if clear_col {
            self.filter.clear_column(&col_id);
            self.popover = None;
            self.trigger_requery(worker);
            return;
        }
        if auto_apply || (close_pop && has_pending_dirty) {
            self.apply_popover_filter(worker);
        }
        if close_pop {
            self.popover = None;
        }
    }

    fn copy_selection_tsv(&mut self, ctx: &egui::Context) {
        let Some(range) = self.selection.range() else {
            return;
        };
        let cache_end = self.cache_offset + self.cached_rows.len();
        let has_any_cached_row = !self.cached_rows.is_empty()
            && range.r_max >= self.cache_offset
            && range.r_min < cache_end;
        if !has_any_cached_row {
            self.set_copy_flash("Selection is outside cached rows — scroll to it first".into());
            return;
        }
        let tsv = build_selection_tsv(
            range,
            self.cache_offset,
            &self.cached_rows,
            self.col_slice_start,
        );
        let cols = self.active_columns();
        let stats = compute_selection_stats(
            range,
            self.cache_offset,
            &self.cached_rows,
            self.col_slice_start,
            &cols,
        );
        ctx.copy_text(tsv);
        self.copied_range = Some(range);
        if stats.has_uncached {
            self.set_copy_flash(format!(
                "Copied {} cached cell(s) (partial — range exceeds cache)",
                format_count(stats.count as i64)
            ));
        } else {
            self.set_copy_flash(format!(
                "Copied {} cell(s) (full precision TSV)",
                format_count(stats.count as i64)
            ));
        }
    }
}

fn autoscroll_pace(overshoot: f32) -> (usize, u128) {
    if overshoot <= 24.0 {
        (1, 95)
    } else if overshoot <= 64.0 {
        (1, 50)
    } else if overshoot <= 130.0 {
        (2, 40)
    } else {
        (4, 35)
    }
}

fn h_autoscroll_pace(overshoot: f32) -> u128 {
    if overshoot <= 24.0 {
        110
    } else if overshoot <= 64.0 {
        65
    } else {
        40
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ManualColRef {
    internal_id: String,
    display_header: String,
    duplicate_occurrence: usize,
    excel_letter: String,
}

impl ManualColRef {
    fn from_col(c: &DynamicColumn) -> Self {
        Self {
            internal_id: c.internal_id.clone(),
            display_header: c.display_header.clone(),
            duplicate_occurrence: c.duplicate_occurrence,
            excel_letter: c.excel_letter.clone(),
        }
    }

    fn short_label(&self) -> String {
        if self.duplicate_occurrence > 0 {
            format!("{} [{}]", self.display_header, self.excel_letter)
        } else {
            self.display_header.clone()
        }
    }
}

fn truncate_display(s: &str, max_chars: usize) -> Cow<'_, str> {
    let has_nl = s.contains(['\r', '\n']);
    if !has_nl {
        let mut chars = s.chars();
        let _ = chars.by_ref().take(max_chars).count();
        if chars.next().is_none() {
            return Cow::Borrowed(s);
        }
    }
    let flat = if has_nl {
        Cow::Owned(s.replace(['\r', '\n'], " "))
    } else {
        Cow::Borrowed(s)
    };
    let mut chars = flat.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        Cow::Owned(format!("{prefix}…"))
    } else {
        flat
    }
}

fn resolve_col_ref(prev: &ManualColRef, cols: &[DynamicColumn]) -> Option<ManualColRef> {
    cols.iter()
        .find(|c| {
            c.display_header == prev.display_header
                && c.duplicate_occurrence == prev.duplicate_occurrence
        })
        .or_else(|| cols.iter().find(|c| c.display_header == prev.display_header))
        .map(ManualColRef::from_col)
}
