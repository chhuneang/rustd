use eframe::egui::{self, Align, Color32, Pos2, Rect, RichText, Stroke};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cleaner::{parse_clean_date_str, parse_clean_number_str, DateParse, NumericParse};
use crate::db::{
    CellEdit, ColumnFilter, DistinctValueItem, GridFilter, SortSpec, SummaryStats,
};
use crate::grid_selection::{
    build_selection_tsv, compute_selection_stats, CellCoord, CellRange, GridSelection,
    SelectionStats,
};
use crate::schema::{format_count, format_money, format_raw_f64, GlRow, GridColumn};
use crate::theme::{
    self, ACCENT, BG_APP, BG_ELEVATED, BG_ROW_HOVER, BG_ROW_STRIPE, BG_SURFACE, BORDER, DANGER,
    SUCCESS, TEXT_MUTED, TEXT_PRIMARY, WARNING,
};
use crate::worker::{DbWorker, WorkerRequest};

const CACHE_WINDOW_SIZE: usize = 500;
const PREFETCH_MARGIN: usize = 100;
const DEBOUNCE_MS: u128 = 150;

/// State of the Excel-style column filter dropdown popover.
struct FilterPopoverState {
    col: GridColumn,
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
}

pub struct GridTabState {
    pub db_path: Option<PathBuf>,
    pub db_ready: bool,
    pub db_is_writable: bool,
    pub status_msg: String,

    pub filter: GridFilter,
    pub sort: Option<SortSpec>,
    pub filter_dirty_since: Option<Instant>,
    pub query_id: u64,
    pub last_query_ms: f64,

    pub summary: SummaryStats,
    pub summary_loading: bool,

    pub cache_offset: usize,
    pub cached_rows: Vec<GlRow>,
    pub in_flight_range: Option<(u64, usize, usize)>,

    pub selection: GridSelection,
    pub copied_range: Option<CellRange>,
    pub pending_scroll_to: Option<(usize, Option<Align>)>,
    pub pending_hscroll_offset: Option<f32>,
    last_autoscroll: Instant,

    /// Exact DuckDB stats for selections spanning outside the 500-row cache.
    remote_range_stats: Option<(u64, CellRange, SelectionStats)>,
    in_flight_range_stats: Option<(u64, CellRange)>,

    /// Column filter popover & distinct value request tracking.
    popover: Option<FilterPopoverState>,
    distinct_req_seq: u64,

    /// In-memory session overlay (used for read-only Parquet views and instant paste display).
    session_overrides: HashMap<(i64, GridColumn), String>,
    undo_stack: Vec<Vec<CellEdit>>,

    pub export_status: Option<(String, Option<PathBuf>)>,
    pub copy_flash: Option<(String, Instant)>,
}

impl Default for GridTabState {
    fn default() -> Self {
        Self {
            db_path: None,
            db_ready: false,
            db_is_writable: false,
            status_msg: "No dataset loaded. Run Clean & Import or click Open DB...".into(),
            filter: GridFilter::default(),
            sort: None,
            filter_dirty_since: None,
            query_id: 1,
            last_query_ms: 0.0,
            summary: SummaryStats::default(),
            summary_loading: false,
            cache_offset: 0,
            cached_rows: Vec::new(),
            in_flight_range: None,
            selection: GridSelection::default(),
            copied_range: None,
            pending_scroll_to: None,
            pending_hscroll_offset: None,
            last_autoscroll: Instant::now(),
            remote_range_stats: None,
            in_flight_range_stats: None,
            popover: None,
            distinct_req_seq: 1,
            session_overrides: HashMap::new(),
            undo_stack: Vec::new(),
            export_status: None,
            copy_flash: None,
        }
    }
}

impl GridTabState {
    pub fn open_db(&mut self, worker: &DbWorker, path: PathBuf) {
        self.db_path = Some(path.clone());
        self.db_ready = false;
        self.db_is_writable = false;
        self.popover = None;
        self.session_overrides.clear();
        self.undo_stack.clear();
        self.status_msg = format!("Opening {}...", path.display());
        self.clear_cache_and_selection();
        worker.send(WorkerRequest::OpenDb(path));
    }

    pub fn close_db(&mut self, worker: &DbWorker) {
        self.db_ready = false;
        self.db_is_writable = false;
        self.popover = None;
        self.clear_cache_and_selection();
        worker.send(WorkerRequest::CloseDb);
    }

    pub fn on_db_opened(
        &mut self,
        worker: &DbWorker,
        path: PathBuf,
        is_writable: bool,
        result: Result<(), String>,
    ) {
        match result {
            Ok(()) => {
                self.db_path = Some(path.clone());
                self.db_ready = true;
                self.db_is_writable = is_writable;
                self.status_msg = format!("Loaded: {}", path.display());
                self.trigger_requery(worker);
            }
            Err(err) => {
                self.db_ready = false;
                self.db_is_writable = false;
                self.status_msg = err;
            }
        }
    }

    pub fn on_summary_ready(
        &mut self,
        query_id: u64,
        elapsed_ms: f64,
        result: Result<SummaryStats, String>,
    ) {
        if query_id != self.query_id {
            return;
        }
        self.summary_loading = false;
        self.last_query_ms = elapsed_ms;
        match result {
            Ok(stats) => self.summary = stats,
            Err(err) => self.status_msg = format!("Query error: {err}"),
        }
    }

    pub fn on_slice_ready(
        &mut self,
        query_id: u64,
        offset: usize,
        elapsed_ms: f64,
        mut rows: Vec<GlRow>,
        error: Option<String>,
    ) {
        if query_id != self.query_id {
            return;
        }
        self.in_flight_range = None;
        self.last_query_ms = elapsed_ms;
        if let Some(err) = error {
            self.status_msg = format!("Slice error: {err}");
            return;
        }
        if !self.session_overrides.is_empty() {
            for r in &mut rows {
                apply_overlay_to_row(r, &self.session_overrides);
            }
        }
        self.cache_offset = offset;
        self.cached_rows = rows;
    }

    pub fn on_distinct_ready(
        &mut self,
        request_id: u64,
        col: GridColumn,
        result: Result<Vec<DistinctValueItem>, String>,
    ) {
        let Some(pop) = &mut self.popover else {
            return;
        };
        if pop.request_id != request_id || pop.col != col {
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
            Err(e) => {
                pop.error = Some(e);
            }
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

    pub fn on_edits_applied(
        &mut self,
        worker: &DbWorker,
        count: usize,
        is_undo: bool,
        result: Result<(), String>,
    ) {
        match result {
            Ok(()) => {
                let verb = if is_undo { "Undid" } else { "Pasted" };
                self.set_copy_flash(format!("{verb} {count} cell(s) (saved to DuckDB)"));
                self.refresh_keep_selection(worker);
            }
            Err(e) => {
                self.set_copy_flash(format!("Paste failed: {e}"));
                self.refresh_keep_selection(worker);
            }
        }
    }

    pub fn on_export_done(&mut self, kind: &'static str, path: PathBuf, result: Result<String, String>) {
        match result {
            Ok(msg) => {
                self.export_status = Some((msg, Some(path)));
            }
            Err(err) => {
                self.export_status = Some((format!("{kind} export failed: {err}"), None));
            }
        }
    }

    fn clear_cache_and_selection(&mut self) {
        self.cache_offset = 0;
        self.cached_rows.clear();
        self.in_flight_range = None;
        self.selection.clear();
        self.copied_range = None;
        self.remote_range_stats = None;
        self.in_flight_range_stats = None;
    }

    pub fn trigger_requery(&mut self, worker: &DbWorker) {
        if !self.db_ready {
            return;
        }
        self.query_id = self.query_id.wrapping_add(1);
        self.filter_dirty_since = None;
        self.summary_loading = true;
        self.clear_cache_and_selection();

        worker.send(WorkerRequest::QuerySummary {
            query_id: self.query_id,
            filter: self.filter.clone(),
        });
        self.in_flight_range = Some((self.query_id, 0, CACHE_WINDOW_SIZE));
        worker.send(WorkerRequest::QuerySlice {
            query_id: self.query_id,
            filter: self.filter.clone(),
            sort: self.sort,
            offset: 0,
            limit: CACHE_WINDOW_SIZE,
        });
    }

    /// Re-fetches summary and current viewport window after paste/undo without wiping selection.
    fn refresh_keep_selection(&mut self, worker: &DbWorker) {
        if !self.db_ready {
            return;
        }
        self.query_id = self.query_id.wrapping_add(1);
        self.summary_loading = true;
        self.remote_range_stats = None;
        self.in_flight_range_stats = None;

        worker.send(WorkerRequest::QuerySummary {
            query_id: self.query_id,
            filter: self.filter.clone(),
        });
        let offset = self.cache_offset;
        self.in_flight_range = Some((self.query_id, offset, CACHE_WINDOW_SIZE));
        worker.send(WorkerRequest::QuerySlice {
            query_id: self.query_id,
            filter: self.filter.clone(),
            sort: self.sort,
            offset,
            limit: CACHE_WINDOW_SIZE,
        });
    }

    fn cached_row_at(&self, idx: usize) -> Option<&GlRow> {
        idx.checked_sub(self.cache_offset)
            .and_then(|rel| self.cached_rows.get(rel))
    }

    fn set_copy_flash(&mut self, msg: String) {
        self.copy_flash = Some((msg, Instant::now()));
    }

    /// Renders the full-width mini-Excel Grid View.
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

        // Compute live selection stats (0ms from cache, or exact DuckDB query for huge ranges)
        let sel_stats = self.resolve_selection_stats(worker);

        // Excel-style Bottom Status Bar (~30px, full window width)
        egui::TopBottomPanel::bottom("grid_status_bar")
            .exact_height(30.0)
            .frame(
                egui::Frame::new()
                    .fill(BG_SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .inner_margin(egui::Margin::symmetric(12, 4)),
            )
            .show(ctx, |ui| self.render_status_bar(ui, ctx, sel_stats));

        // CentralPanel: KPI + Action Strip -> Quick Search & Filter Chips -> Full-width Virtual Grid
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_APP)
                    .inner_margin(egui::Margin::same(10)),
            )
            .show(ctx, |ui| {
                self.render_kpi_and_action_strip(ui, ctx, worker);
                ui.add_space(6.0);
                self.render_quick_filter_strip(ui, worker);
                ui.add_space(6.0);

                if !self.db_ready {
                    ui.centered_and_justified(|ui| {
                        ui.label(RichText::new(&self.status_msg).color(TEXT_MUTED));
                    });
                    return;
                }

                if self.popover.is_none() {
                    self.handle_keyboard_shortcuts(ctx, worker);
                }
                self.render_virtual_grid(ui, ctx, worker);
            });

        // Render anchored Excel-style column filter dropdown popover (foreground overlay)
        self.render_filter_popover(ctx, worker);
    }

    fn resolve_selection_stats(
        &mut self,
        worker: &DbWorker,
    ) -> Option<(CellRange, SelectionStats, bool)> {
        let range = self.selection.range()?;
        let cached = compute_selection_stats(range, self.cache_offset, &self.cached_rows);
        if !cached.has_uncached {
            return Some((range, cached, false));
        }

        if let Some((qid, r, remote)) = self.remote_range_stats {
            if qid == self.query_id && r == range {
                return Some((range, remote, false));
            }
        }

        if !self.selection.is_dragging {
            let already_in_flight = self
                .in_flight_range_stats
                .is_some_and(|(qid, r)| qid == self.query_id && r == range);
            if !already_in_flight && self.db_ready {
                self.in_flight_range_stats = Some((self.query_id, range));
                worker.send(WorkerRequest::QueryRangeStats {
                    query_id: self.query_id,
                    range,
                    filter: self.filter.clone(),
                    sort: self.sort,
                });
            }
        }

        Some((range, cached, true))
    }

    fn render_kpi_and_action_strip(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        worker: &DbWorker,
    ) {
        ui.horizontal_wrapped(|ui| {
            theme::kpi_card(
                ui,
                "Matching Rows",
                &format_count(self.summary.row_count),
                TEXT_PRIMARY,
            );
            theme::kpi_card(
                ui,
                "SUM(Debit)",
                &format_money(self.summary.sum_debit),
                TEXT_PRIMARY,
            );
            theme::kpi_card(
                ui,
                "SUM(Credit)",
                &format_money(self.summary.sum_credit),
                TEXT_PRIMARY,
            );
            let balanced = self.summary.net.abs() < 0.005;
            theme::kpi_card(
                ui,
                "Net (Dr - Cr)",
                &format_money(self.summary.net),
                if balanced { SUCCESS } else { WARNING },
            );

            if self.summary_loading {
                ui.spinner();
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(self.db_ready, egui::Button::new("Export XLSX..."))
                    .clicked()
                {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Excel Workbook", &["xlsx"])
                        .set_file_name("gl_filtered.xlsx")
                        .save_file()
                    {
                        self.export_status = Some(("Saving XLSX to device...".into(), None));
                        worker.send(WorkerRequest::ExportXlsx {
                            filter: self.filter.clone(),
                            sort: self.sort,
                            path,
                        });
                    }
                }

                if ui
                    .add_enabled(self.db_ready, egui::Button::new("Export CSV..."))
                    .clicked()
                {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("CSV", &["csv"])
                        .set_file_name("gl_filtered.csv")
                        .save_file()
                    {
                        self.export_status = Some(("Saving CSV to device...".into(), None));
                        worker.send(WorkerRequest::ExportCsv {
                            filter: self.filter.clone(),
                            sort: self.sort,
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
                if ui
                    .add_enabled(has_sel && self.db_ready, egui::Button::new("Paste (Ctrl+V)"))
                    .clicked()
                {
                    self.paste_from_clipboard(worker);
                }
                if !self.undo_stack.is_empty() && ui.button("Undo (Ctrl+Z)").clicked() {
                    self.undo_last_paste(worker);
                }
            });
        });

        if let Some((msg, path_opt)) = &self.export_status {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let col = if path_opt.is_some() {
                    SUCCESS
                } else {
                    TEXT_MUTED
                };
                ui.label(RichText::new(msg).color(col).size(12.0));
                if let Some(path) = path_opt {
                    if ui.small_button("Open Folder").clicked() {
                        reveal_in_explorer(path);
                    }
                }
            });
        }
    }

    fn render_quick_filter_strip(&mut self, ui: &mut egui::Ui, worker: &DbWorker) {
        let mut clear_cols: Vec<GridColumn> = Vec::new();
        let mut clear_all = false;

        egui::Frame::new()
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(egui::CornerRadius::same(4))
            .inner_margin(egui::Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Quick Search:").color(TEXT_MUTED).size(12.0));
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.filter.quick_search)
                                .hint_text("Search account, memo, JE, currency, file...")
                                .desired_width(240.0),
                        )
                        .changed()
                    {
                        self.filter_dirty_since = Some(Instant::now());
                    }

                    for &col in &GridColumn::ALL {
                        if let Some(cf) = self.filter.columns.get(&col) {
                            if !cf.is_empty() {
                                let chip_text =
                                    format!("{}: {}  [x]", col.display_name(), cf.summary_badge());
                                let chip = egui::Button::new(
                                    RichText::new(chip_text).color(ACCENT).size(11.5).strong(),
                                )
                                .fill(ACCENT.gamma_multiply(0.16))
                                .stroke(Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.5)));
                                if ui.add(chip).clicked() {
                                    clear_cols.push(col);
                                }
                            }
                        }
                    }

                    if !self.filter.is_empty() && ui.small_button("Clear All Filters").clicked() {
                        clear_all = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(
                                "Click any column filter icon to filter | Drag cells to select",
                            )
                            .color(TEXT_MUTED)
                            .size(11.5),
                        );
                    });
                });
            });

        if clear_all {
            self.filter = GridFilter::default();
            self.popover = None;
            self.trigger_requery(worker);
        } else if !clear_cols.is_empty() {
            for c in clear_cols {
                self.filter.clear_column(c);
            }
            self.trigger_requery(worker);
        }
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

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some((_, stats, approx)) = sel_stats {
                    let approx_prefix = if approx { "~" } else { "" };
                    if stats.numeric_count > 0 {
                        ui.push_id("status_sum_btn", |ui| {
                            let sum_display =
                                format!("Sum: {approx_prefix}{}", format_money(stats.sum));
                            let sum_btn = egui::Button::new(
                                RichText::new(sum_display)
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
                                copy_text_both(ctx, &raw);
                                self.set_copy_flash(format!("Copied Sum: {raw}"));
                            }
                        });
                    }

                    ui.push_id("status_count_btn", |ui| {
                        let count_btn = egui::Button::new(
                            RichText::new(format!(
                                "Count: {approx_prefix}{}",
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
                            .add(count_btn)
                            .on_hover_text("Click to copy Count")
                            .clicked()
                        {
                            let raw = stats.count.to_string();
                            copy_text_both(ctx, &raw);
                            self.set_copy_flash(format!("Copied Count: {raw}"));
                        }
                    });
                } else {
                    ui.label(
                        RichText::new("Select cell or drag range for Count / Sum")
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

    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context, worker: &DbWorker) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let total_rows = self.summary.row_count.max(0) as usize;
        let total_cols = GridColumn::ALL.len();

        let (copy_pressed, paste_event_text, paste_key, undo_pressed, esc_pressed, shift, arrow) =
            ctx.input(|i| {
                let ctrl = i.modifiers.ctrl || i.modifiers.command;
                let mut ev_copy = false;
                let mut ev_paste: Option<String> = None;
                for ev in &i.events {
                    match ev {
                        egui::Event::Copy => ev_copy = true,
                        egui::Event::Paste(text) => ev_paste = Some(text.clone()),
                        _ => {}
                    }
                }
                let copy = ev_copy || (ctrl && i.key_pressed(egui::Key::C));
                let paste_k = ctrl && i.key_pressed(egui::Key::V);
                let undo = ctrl && i.key_pressed(egui::Key::Z);
                let esc = i.key_pressed(egui::Key::Escape);
                let shift = i.modifiers.shift;
                let arrow = if i.key_pressed(egui::Key::ArrowUp) {
                    Some((-1, 0))
                } else if i.key_pressed(egui::Key::ArrowDown) {
                    Some((1, 0))
                } else if i.key_pressed(egui::Key::ArrowLeft) {
                    Some((0, -1))
                } else if i.key_pressed(egui::Key::ArrowRight) {
                    Some((0, 1))
                } else if i.key_pressed(egui::Key::PageUp) {
                    Some((-20, 0))
                } else if i.key_pressed(egui::Key::PageDown) {
                    Some((20, 0))
                } else {
                    None
                };
                (copy, ev_paste, paste_k, undo, esc, shift, arrow)
            });

        if copy_pressed && self.selection.range().is_some() {
            self.copy_selection_tsv(ctx);
        } else if let Some(text) = paste_event_text {
            if self.selection.range().is_some() {
                self.paste_text_into_grid(&text, worker);
            }
        } else if paste_key && self.selection.range().is_some() {
            self.paste_from_clipboard(worker);
        } else if undo_pressed && !self.undo_stack.is_empty() {
            self.undo_last_paste(worker);
        } else if esc_pressed {
            self.selection.clear();
            self.copied_range = None;
        } else if let Some((dr, dc)) = arrow {
            self.selection.move_by(dr, dc, total_rows, total_cols, shift);
            if dr != 0 {
                if let Some(active) = self.selection.active {
                    self.pending_scroll_to = Some((active.row, None));
                }
            }
        }
    }

    fn render_virtual_grid(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        worker: &DbWorker,
    ) {
        use egui_extras::{Column, TableBuilder};

        let total_rows = self.summary.row_count.max(0) as usize;
        let mut clicked_sort: Option<GridColumn> = None;
        let mut clicked_filter: Option<(GridColumn, Pos2)> = None;
        let mut min_visible: Option<usize> = None;
        let mut max_visible: Option<usize> = None;

        let mut pending_begin: Option<(CellCoord, bool)> = None;
        let mut pending_extend: Option<CellCoord> = None;
        let mut pending_copy_cell: Option<String> = None;
        let mut pending_copy_sel = false;
        let mut pending_copy_row: Option<GlRow> = None;

        let mut col_x_ranges: [Option<(f32, f32)>; 14] = [None; 14];
        let mut sel_union_rect: Option<Rect> = None;
        let mut copied_union_rect: Option<Rect> = None;

        let (latest_pos, hover_pos, primary_pressed, primary_down, primary_released, shift) =
            ctx.input(|i| {
                (
                    i.pointer.latest_pos(),
                    i.pointer.hover_pos(),
                    i.pointer.primary_pressed(),
                    i.pointer.primary_down(),
                    i.pointer.primary_released(),
                    i.modifiers.shift,
                )
            });

        let scroll_req = self.pending_scroll_to.take();
        let hscroll_req = self.pending_hscroll_offset.take();

        let table_frame = egui::Frame::new()
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(egui::CornerRadius::same(4))
            .show(ui, |ui| {
                let mut hscroll = egui::ScrollArea::horizontal()
                    .id_salt("grid_hscroll")
                    .drag_to_scroll(false)
                    .auto_shrink([false, false]);
                if let Some(hx) = hscroll_req {
                    hscroll = hscroll.horizontal_scroll_offset(hx);
                }
                hscroll.show(ui, |ui| {
                    let mut builder = TableBuilder::new(ui)
                        .id_salt("main_gl_grid")
                        .drag_to_scroll(false)
                        .striped(false)
                        .resizable(true)
                        .cell_layout(egui::Layout::left_to_right(Align::Center));

                    if let Some((row_idx, align)) = scroll_req {
                        builder = builder.scroll_to_row(row_idx, align);
                    }

                    for &col in &GridColumn::ALL {
                        builder = builder.column(
                            Column::initial(col.default_width())
                                .at_least(58.0)
                                .resizable(true)
                                .clip(true),
                        );
                    }

                    builder
                        .header(26.0, |mut header| {
                            for (c_idx, &col) in GridColumn::ALL.iter().enumerate() {
                                header.col(|ui| {
                                    let bg_rect = ui.max_rect();
                                    col_x_ranges[c_idx] = Some((bg_rect.left(), bg_rect.right()));
                                    ui.painter().rect_filled(bg_rect, 0.0, BG_ELEVATED);
                                    ui.painter().line_segment(
                                        [bg_rect.right_top(), bg_rect.right_bottom()],
                                        Stroke::new(1.0_f32, BORDER),
                                    );

                                    let filter_btn_w = 18.0_f32;
                                    let filter_rect = Rect::from_min_size(
                                        Pos2::new(
                                            (bg_rect.right() - filter_btn_w - 4.0)
                                                .max(bg_rect.left()),
                                            bg_rect.center().y - 9.0,
                                        ),
                                        egui::vec2(18.0, 18.0),
                                    );
                                    let sort_rect = Rect::from_min_max(
                                        bg_rect.min,
                                        Pos2::new(filter_rect.left() - 2.0, bg_rect.bottom()),
                                    );

                                    let sort_resp = ui.interact(
                                        sort_rect,
                                        ui.id().with(("hdr_sort", c_idx)),
                                        egui::Sense::click(),
                                    );
                                    if sort_resp.hovered() {
                                        ui.painter().rect_filled(
                                            sort_rect,
                                            2.0,
                                            Color32::from_rgb(0x26, 0x2D, 0x3C),
                                        );
                                    }

                                    let sort_state = self.sort.filter(|s| s.col == col);
                                    let text_x = if col.is_numeric() {
                                        sort_rect.right()
                                            - if sort_state.is_some() { 16.0 } else { 6.0 }
                                    } else {
                                        sort_rect.left() + 6.0
                                    };
                                    let text_align = if col.is_numeric() {
                                        egui::Align2::RIGHT_CENTER
                                    } else {
                                        egui::Align2::LEFT_CENTER
                                    };
                                    let galley = ui.painter().layout_no_wrap(
                                        col.display_name().to_string(),
                                        egui::FontId::proportional(12.0),
                                        TEXT_PRIMARY,
                                    );
                                    let text_pos = Pos2::new(text_x, sort_rect.center().y);
                                    let text_rect = text_align.anchor_size(text_pos, galley.size());
                                    ui.painter().galley(text_rect.min, galley, TEXT_PRIMARY);

                                    if let Some(s) = sort_state {
                                        let tri_center = if col.is_numeric() {
                                            Pos2::new(sort_rect.right() - 8.0, sort_rect.center().y)
                                        } else {
                                            Pos2::new(
                                                (text_rect.right() + 9.0)
                                                    .min(sort_rect.right() - 6.0),
                                                sort_rect.center().y,
                                            )
                                        };
                                        theme::draw_sort_triangle(
                                            ui.painter(),
                                            tri_center,
                                            s.ascending,
                                            ACCENT,
                                        );
                                    }

                                    if sort_resp.clicked() {
                                        clicked_sort = Some(col);
                                    }

                                    let filt_resp = ui.interact(
                                        filter_rect,
                                        ui.id().with(("hdr_filt", c_idx)),
                                        egui::Sense::click(),
                                    );
                                    let is_active = self.filter.has_column_filter(col)
                                        || self.popover.as_ref().is_some_and(|p| p.col == col);
                                    theme::draw_filter_chevron(
                                        ui.painter(),
                                        filter_rect,
                                        is_active,
                                        filt_resp.hovered(),
                                    );
                                    if filt_resp.clicked() {
                                        clicked_filter = Some((
                                            col,
                                            Pos2::new(bg_rect.left(), bg_rect.bottom() + 2.0),
                                        ));
                                    }
                                });
                            }
                        })
                        .body(|body| {
                            body.rows(22.0, total_rows, |mut row| {
                                let row_idx = row.index();
                                min_visible =
                                    Some(min_visible.map_or(row_idx, |m| m.min(row_idx)));
                                max_visible =
                                    Some(max_visible.map_or(row_idx, |m| m.max(row_idx)));

                                let gl_opt = self.cached_row_at(row_idx).cloned();

                                for (col_idx, &col) in GridColumn::ALL.iter().enumerate() {
                                    row.col(|ui| {
                                        let cell_rect = ui.max_rect();
                                        let cell_clip = ui.clip_rect();
                                        let visible_cell_rect = cell_rect.intersect(cell_clip);
                                        col_x_ranges[col_idx] =
                                            Some((cell_rect.left(), cell_rect.right()));

                                        let row_hovered = hover_pos.is_some_and(|p| {
                                            visible_cell_rect.is_positive()
                                                && p.y >= visible_cell_rect.top()
                                                && p.y <= visible_cell_rect.bottom()
                                                && cell_clip.contains(p)
                                        });
                                        let coord = CellCoord {
                                            row: row_idx,
                                            col: col_idx,
                                        };

                                        let in_sel = self.selection.contains(row_idx, col_idx);
                                        let is_anchor = self.selection.is_anchor(row_idx, col_idx);
                                        let bg = if is_anchor {
                                            theme::accent_anchor_bg()
                                        } else if in_sel {
                                            theme::accent_cell_bg()
                                        } else if row_hovered {
                                            BG_ROW_HOVER
                                        } else if row_idx % 2 == 1 {
                                            BG_ROW_STRIPE
                                        } else {
                                            BG_SURFACE
                                        };
                                        ui.painter().rect_filled(cell_rect, 0.0, bg);
                                        ui.painter().line_segment(
                                            [cell_rect.left_bottom(), cell_rect.right_bottom()],
                                            Stroke::new(0.5_f32, BORDER.gamma_multiply(0.55)),
                                        );

                                        if in_sel {
                                            sel_union_rect = Some(match sel_union_rect {
                                                Some(r) => r.union(cell_rect),
                                                None => cell_rect,
                                            });
                                        }
                                        if let Some(cr) = self.copied_range {
                                            if row_idx >= cr.r_min
                                                && row_idx <= cr.r_max
                                                && col_idx >= cr.c_min
                                                && col_idx <= cr.c_max
                                            {
                                                copied_union_rect = Some(match copied_union_rect {
                                                    Some(r) => r.union(cell_rect),
                                                    None => cell_rect,
                                                });
                                            }
                                        }

                                        if self.popover.is_none() {
                                            if let Some(pos) = latest_pos {
                                                if visible_cell_rect.is_positive()
                                                    && visible_cell_rect.contains(pos)
                                                {
                                                    if primary_pressed {
                                                        pending_begin = Some((coord, shift));
                                                    } else if self.selection.is_dragging
                                                        && primary_down
                                                    {
                                                        pending_extend = Some(coord);
                                                    }
                                                }
                                            }
                                        }

                                        let display_text = match &gl_opt {
                                            Some(gl) => gl.cell_display(col),
                                            None => "...".to_string(),
                                        };

                                        let mut rich = RichText::new(&display_text)
                                            .color(TEXT_PRIMARY)
                                            .size(12.0);
                                        if col.is_monospace() {
                                            rich = rich.monospace();
                                        }

                                        let align = if col.is_numeric() {
                                            egui::Layout::right_to_left(Align::Center)
                                        } else {
                                            egui::Layout::left_to_right(Align::Center)
                                        };

                                        let resp = ui
                                            .with_layout(align, |ui| {
                                                ui.add(
                                                    egui::Label::new(rich)
                                                        .truncate()
                                                        .selectable(false)
                                                        .sense(egui::Sense::click()),
                                                )
                                            })
                                            .inner;

                                        if let Some(gl) = &gl_opt {
                                            let raw_cell = gl.cell_raw(col);
                                            resp.context_menu(|ui| {
                                                if ui.button("Copy Cell (Raw)").clicked() {
                                                    pending_copy_cell = Some(raw_cell.clone());
                                                    ui.close_menu();
                                                }
                                                if self.selection.range().is_some()
                                                    && ui.button("Copy Selection (TSV)").clicked()
                                                {
                                                    pending_copy_sel = true;
                                                    ui.close_menu();
                                                }
                                                if ui.button("Copy Row (TSV)").clicked() {
                                                    pending_copy_row = Some(gl.clone());
                                                    ui.close_menu();
                                                }
                                            });
                                        }
                                    });
                                }
                            });
                        })
                })
            });

        let hscroll_out = &table_frame.inner;
        let table_out = &hscroll_out.inner;
        let raw_viewport = table_out.inner_rect.intersect(hscroll_out.inner_rect);
        let body_viewport = if raw_viewport.is_positive() {
            raw_viewport
        } else {
            table_frame.response.rect
        };
        let painter = ui.painter().with_clip_rect(body_viewport);

        if let Some(cr_rect) = copied_union_rect {
            let phase = ctx.input(|i| i.time as f32 * 18.0_f32);
            theme::draw_dotted_rect(
                &painter,
                cr_rect.shrink(1.0_f32),
                SUCCESS.gamma_multiply(0.9),
                1.5_f32,
                phase,
            );
            ctx.request_repaint_after(Duration::from_millis(80));
        }

        if let Some(sel_rect) = sel_union_rect {
            theme::draw_dotted_rect(
                &painter,
                sel_rect.shrink(0.5_f32),
                theme::accent_dot_border(),
                1.5_f32,
                0.0_f32,
            );
        }

        if let Some((coord, is_shift)) = pending_begin {
            if latest_pos.is_some_and(|p| body_viewport.contains(p)) {
                if let Some(focused_id) = ctx.memory(|m| m.focused()) {
                    ctx.memory_mut(|m| m.surrender_focus(focused_id));
                }
                self.selection.begin_selection(coord, is_shift);
            }
        }
        if let Some(coord) = pending_extend {
            self.selection.extend_drag(coord);
        }

        // Smooth, controllable Excel-like edge auto-scroll (vertical + horizontal)
        if self.selection.is_dragging && primary_down && self.popover.is_none() && total_rows > 0 {
            if let (Some(pos), Some(vis_min), Some(vis_max)) =
                (latest_pos, min_visible, max_visible)
            {
                let target_col = col_at_x(pos.x, &col_x_ranges)
                    .unwrap_or_else(|| self.selection.active.map(|c| c.col).unwrap_or(0));

                let mut v_step_dir: Option<(isize, usize, u128)> = None;
                if pos.y > body_viewport.bottom() {
                    let over = pos.y - body_viewport.bottom();
                    let (step, ms) = autoscroll_pace(over);
                    v_step_dir = Some((1, step, ms));
                } else if pos.y < body_viewport.top() {
                    let over = body_viewport.top() - pos.y;
                    let (step, ms) = autoscroll_pace(over);
                    v_step_dir = Some((-1, step, ms));
                }

                let h_offset = hscroll_out.state.offset.x;
                let h_max = (hscroll_out.content_size.x - hscroll_out.inner_rect.width()).max(0.0);
                let mut h_delta: Option<(f32, u128)> = None;
                if pos.x > body_viewport.right() && h_offset < h_max {
                    let over = pos.x - body_viewport.right();
                    let (step, ms) = autoscroll_pace(over);
                    h_delta = Some((step as f32 * 16.0, ms));
                } else if pos.x < body_viewport.left() && h_offset > 0.0 {
                    let over = body_viewport.left() - pos.x;
                    let (step, ms) = autoscroll_pace(over);
                    h_delta = Some((-(step as f32 * 16.0), ms));
                }

                if v_step_dir.is_some() || h_delta.is_some() {
                    let wait_ms = match (v_step_dir, h_delta) {
                        (Some((_, _, vm)), Some((_, hm))) => vm.min(hm),
                        (Some((_, _, vm)), None) => vm,
                        (None, Some((_, hm))) => hm,
                        (None, None) => 95,
                    };
                    if self.last_autoscroll.elapsed().as_millis() >= wait_ms {
                        self.last_autoscroll = Instant::now();

                        if let Some((dir, step, _)) = v_step_dir {
                            let cur_row = self.selection.active.map(|c| c.row).unwrap_or(vis_max);
                            let next_row = if dir > 0 {
                                cur_row.max(vis_min).saturating_add(step).min(total_rows - 1)
                            } else {
                                cur_row.min(vis_max).saturating_sub(step)
                            };
                            self.selection.extend_drag(CellCoord {
                                row: next_row,
                                col: target_col,
                            });
                            let align = if dir > 0 {
                                Align::BOTTOM
                            } else {
                                Align::TOP
                            };
                            self.pending_scroll_to = Some((next_row, Some(align)));
                        } else if let Some(cur_row) = self.selection.active.map(|c| c.row) {
                            self.selection.extend_drag(CellCoord {
                                row: cur_row,
                                col: target_col,
                            });
                        }

                        if let Some((dx, _)) = h_delta {
                            self.pending_hscroll_offset =
                                Some((h_offset + dx).clamp(0.0, h_max));
                        }
                    }
                    ctx.request_repaint();
                }
            }
        }

        if primary_released {
            self.selection.end_drag();
        }

        if let Some((col, anchor)) = clicked_filter {
            self.open_column_filter_popover(col, anchor, worker);
            return;
        }

        if let Some(col) = clicked_sort {
            self.cycle_sort(col, worker);
            return;
        }

        if let Some(raw) = pending_copy_cell {
            copy_text_both(ctx, &raw);
            self.set_copy_flash(format!("Copied cell: {raw}"));
        } else if pending_copy_sel {
            self.copy_selection_tsv(ctx);
        } else if let Some(gl) = pending_copy_row {
            let tsv = format!("{}\n{}", GlRow::tsv_header(), gl.to_tsv_line());
            copy_text_both(ctx, &tsv);
            self.set_copy_flash("Copied row (TSV)".into());
        }

        // Virtualized slice prefetching when visible rows exit the cached window.
        if let (Some(vis_min), Some(vis_max)) = (min_visible, max_visible) {
            let cache_end = self.cache_offset + self.cached_rows.len();
            let near_top = self.cache_offset > 0 && vis_min < self.cache_offset + PREFETCH_MARGIN;
            let near_bottom = cache_end < total_rows && vis_max + PREFETCH_MARGIN >= cache_end;
            let miss = vis_min < self.cache_offset || vis_max >= cache_end;

            if (miss || near_top || near_bottom) && total_rows > 0 {
                let want_offset = vis_min.saturating_sub(150);
                let want_limit = CACHE_WINDOW_SIZE;
                let same_in_flight = self
                    .in_flight_range
                    .map(|(qid, o, l)| {
                        qid == self.query_id && o == want_offset && l == want_limit
                    })
                    .unwrap_or(false);
                if !same_in_flight {
                    self.in_flight_range = Some((self.query_id, want_offset, want_limit));
                    worker.send(WorkerRequest::QuerySlice {
                        query_id: self.query_id,
                        filter: self.filter.clone(),
                        sort: self.sort,
                        offset: want_offset,
                        limit: want_limit,
                    });
                }
            }
        }
    }

    fn cycle_sort(&mut self, col: GridColumn, worker: &DbWorker) {
        self.sort = match self.sort {
            Some(s) if s.col == col && s.ascending => Some(SortSpec {
                col,
                ascending: false,
            }),
            Some(s) if s.col == col && !s.ascending => None,
            _ => Some(SortSpec {
                col,
                ascending: true,
            }),
        };
        self.trigger_requery(worker);
    }

    fn open_column_filter_popover(
        &mut self,
        col: GridColumn,
        anchor: Pos2,
        worker: &DbWorker,
    ) {
        if self.popover.as_ref().is_some_and(|p| p.col == col) {
            self.popover = None;
            return;
        }
        self.distinct_req_seq = self.distinct_req_seq.wrapping_add(1);
        let req_id = self.distinct_req_seq;
        let existing = self.filter.columns.get(&col).cloned().unwrap_or_default();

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

        self.popover = Some(FilterPopoverState {
            col,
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
        });

        worker.send(WorkerRequest::QueryDistinct {
            request_id: req_id,
            col,
            filter: self.filter.clone(),
            search: String::new(),
        });
    }

    fn apply_popover_filter(&mut self, worker: &DbWorker) {
        let Some(pop) = &self.popover else {
            return;
        };
        let col = pop.col;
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
        };
        if pop.checklist_touched && !pop.select_all {
            let mut vals: Vec<String> = pop.checked_values.iter().cloned().collect();
            vals.sort();
            cf.selected_values = Some(vals);
        }
        if cf.is_empty() {
            self.filter.clear_column(col);
        } else {
            self.filter.columns.insert(col, cf);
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
                worker.send(WorkerRequest::QueryDistinct {
                    request_id: pop.request_id,
                    col: pop.col,
                    filter: self.filter.clone(),
                    search: pop.search_text.clone(),
                });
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

        let col = pop.col;
        let just_opened = pop.just_opened;
        pop.just_opened = false;
        let screen_rect = ctx.screen_rect();
        let pop_w = 276.0_f32;
        let clamped_x = pop.anchor.x.min(screen_rect.right() - pop_w - 12.0).max(8.0);
        let clamped_y = pop.anchor.y.min(screen_rect.bottom() - 360.0).max(42.0);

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
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(pop_w);

                        ui.horizontal(|ui| {
                            ui.strong(format!("Filter: {}", col.display_name()));
                            ui.with_layout(
                                egui::Layout::right_to_left(Align::Center),
                                |ui| {
                                    if ui.small_button("X").clicked() {
                                        close_pop = true;
                                    }
                                },
                            );
                        });
                        ui.separator();

                        // Sort shortcuts
                        ui.horizontal(|ui| {
                            if ui.small_button("Sort A-Z").clicked() {
                                set_sort = Some(Some(SortSpec {
                                    col,
                                    ascending: true,
                                }));
                            }
                            if ui.small_button("Sort Z-A").clicked() {
                                set_sort = Some(Some(SortSpec {
                                    col,
                                    ascending: false,
                                }));
                            }
                            if self.sort.is_some_and(|s| s.col == col)
                                && ui.small_button("Clear Sort").clicked()
                            {
                                set_sort = Some(None);
                            }
                        });
                        ui.add_space(4.0);

                        // Search box (auto-filters after 150ms)
                        ui.label(RichText::new("Search values:").color(TEXT_MUTED).size(11.5));
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut pop.search_text)
                                    .hint_text("Type to filter automatically...")
                                    .desired_width(pop_w - 8.0),
                            )
                            .changed()
                        {
                            pop.search_dirty_since = Some(Instant::now());
                        }

                        // Type-aware range filters (auto-filter after 150ms / on toggle)
                        if col.is_numeric() {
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
                        } else if col.is_date() {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("From:").size(11.5).color(TEXT_MUTED));
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut pop.min_val)
                                            .hint_text("YYYY-MM-DD")
                                            .desired_width(82.0),
                                    )
                                    .changed()
                                {
                                    pop.range_dirty_since = Some(Instant::now());
                                }
                                ui.label(RichText::new("To:").size(11.5).color(TEXT_MUTED));
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut pop.max_val)
                                            .hint_text("YYYY-MM-DD")
                                            .desired_width(82.0),
                                    )
                                    .changed()
                                {
                                    pop.range_dirty_since = Some(Instant::now());
                                }
                            });
                        }

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut pop.select_all, "(Select All)")
                                .changed()
                            {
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
                                            ui.horizontal(|ui| {
                                                if ui.checkbox(&mut checked, val).changed() {
                                                    pop.checklist_touched = true;
                                                    pop.select_all = false;
                                                    if checked {
                                                        pop.checked_values.insert(val.clone());
                                                    } else {
                                                        pop.checked_values.remove(val);
                                                    }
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

        // Close on click outside popover
        if !just_opened && ctx.input(|i| i.pointer.primary_pressed()) {
            if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                if !area_resp.response.rect.contains(pos) {
                    close_pop = true;
                }
            }
        }

        if let Some(new_sort) = set_sort {
            self.sort = new_sort;
            self.popover = None;
            self.trigger_requery(worker);
            return;
        }

        if clear_col {
            self.filter.clear_column(col);
            self.popover = None;
            self.trigger_requery(worker);
            return;
        }

        if auto_apply {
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
        let tsv = build_selection_tsv(range, self.cache_offset, &self.cached_rows);
        if !tsv.is_empty() {
            let stats = compute_selection_stats(range, self.cache_offset, &self.cached_rows);
            copy_text_both(ctx, &tsv);
            self.copied_range = Some(range);
            self.set_copy_flash(format!(
                "Copied {} cell(s) (TSV)",
                format_count(stats.count as i64)
            ));
        }
    }

    fn paste_from_clipboard(&mut self, worker: &DbWorker) {
        let clip_text = match arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
            Ok(t) => t,
            Err(e) => {
                self.set_copy_flash(format!("Clipboard read failed: {e}"));
                return;
            }
        };
        self.paste_text_into_grid(&clip_text, worker);
    }

    fn paste_text_into_grid(&mut self, clip_text: &str, worker: &DbWorker) {
        let Some(range) = self.selection.range() else {
            return;
        };
        let mut lines: Vec<&str> = clip_text.lines().collect();
        while lines.last().is_some_and(|l| l.is_empty()) && lines.len() > 1 {
            lines.pop();
        }
        if lines.is_empty() {
            return;
        }

        let start_row = range.r_min;
        let start_col = range.c_min;
        let mut edits = Vec::new();

        for (dr, line) in lines.iter().enumerate() {
            let target_row_idx = start_row + dr;
            let Some(gl_row) = self.cached_row_at(target_row_idx) else {
                continue;
            };
            for (dc, val) in line.split('\t').enumerate() {
                let target_col_idx = start_col + dc;
                let Some(&col) = GridColumn::ALL.get(target_col_idx) else {
                    continue;
                };
                if !col.is_editable() {
                    continue;
                }
                edits.push(CellEdit {
                    row_id: gl_row.row_id,
                    col,
                    old_raw: gl_row.cell_raw(col),
                    new_raw: val.to_string(),
                });
            }
        }

        if edits.is_empty() {
            self.set_copy_flash("Target cells are read-only metadata or outside viewport".into());
            return;
        }

        // Apply locally right away for instant feedback
        for edit in &edits {
            if let Some(local_row) = self
                .cached_rows
                .iter_mut()
                .find(|r| r.row_id == edit.row_id)
            {
                apply_raw_value_to_row(local_row, edit.col, &edit.new_raw);
            }
            self.session_overrides
                .insert((edit.row_id, edit.col), edit.new_raw.clone());
        }

        self.undo_stack.push(edits.clone());

        if self.db_is_writable {
            worker.send(WorkerRequest::ApplyEdits {
                edits,
                is_undo: false,
            });
        } else {
            self.set_copy_flash(format!(
                "Pasted {} cell(s) (session overlay — Parquet is read-only)",
                self.undo_stack.last().map(|v| v.len()).unwrap_or(0)
            ));
        }
    }

    fn undo_last_paste(&mut self, worker: &DbWorker) {
        let Some(last) = self.undo_stack.pop() else {
            return;
        };
        let revert_edits: Vec<CellEdit> = last
            .into_iter()
            .map(|e| CellEdit {
                row_id: e.row_id,
                col: e.col,
                old_raw: e.new_raw,
                new_raw: e.old_raw,
            })
            .collect();

        for edit in &revert_edits {
            if let Some(local_row) = self
                .cached_rows
                .iter_mut()
                .find(|r| r.row_id == edit.row_id)
            {
                apply_raw_value_to_row(local_row, edit.col, &edit.new_raw);
            }
            self.session_overrides
                .insert((edit.row_id, edit.col), edit.new_raw.clone());
        }

        if self.db_is_writable {
            worker.send(WorkerRequest::ApplyEdits {
                edits: revert_edits,
                is_undo: true,
            });
        } else {
            self.set_copy_flash(format!("Undid {} cell(s)", revert_edits.len()));
        }
    }
}

fn col_at_x(x: f32, ranges: &[Option<(f32, f32)>; 14]) -> Option<usize> {
    let mut first_col: Option<(usize, f32)> = None;
    let mut last_col: Option<(usize, f32)> = None;
    for (idx, item) in ranges.iter().enumerate() {
        let Some((left, right)) = *item else {
            continue;
        };
        if x >= left && x <= right {
            return Some(idx);
        }
        if first_col.is_none_or(|(_, l)| left < l) {
            first_col = Some((idx, left));
        }
        if last_col.is_none_or(|(_, r)| right > r) {
            last_col = Some((idx, right));
        }
    }
    if let Some((idx, left)) = first_col {
        if x < left {
            return Some(idx);
        }
    }
    last_col.map(|(idx, _)| idx)
}

fn copy_text_both(ctx: &egui::Context, text: &str) {
    ctx.copy_text(text.to_string());
}

fn apply_overlay_to_row(row: &mut GlRow, overrides: &HashMap<(i64, GridColumn), String>) {
    for &col in &GridColumn::ALL {
        if let Some(raw) = overrides.get(&(row.row_id, col)) {
            apply_raw_value_to_row(row, col, raw);
        }
    }
}

fn apply_raw_value_to_row(row: &mut GlRow, col: GridColumn, raw: &str) {
    let opt_str = || -> Option<String> {
        let t = raw.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    };
    match col {
        GridColumn::PostingDate => {
            row.posting_date = match parse_clean_date_str(raw) {
                DateParse::Normalized(d) => Some(d),
                DateParse::Null => None,
                DateParse::Dirty(s) => s,
            };
        }
        GridColumn::JournalId => row.journal_id = opt_str(),
        GridColumn::AccountCode => row.account_code = opt_str(),
        GridColumn::AccountName => row.account_name = opt_str(),
        GridColumn::CostCenter => row.cost_center = opt_str().map(|s| s.to_ascii_uppercase()),
        GridColumn::Currency => row.currency = opt_str().map(|s| s.to_ascii_uppercase()),
        GridColumn::Debit => {
            if let NumericParse::Value(v) = parse_clean_number_str(raw) {
                row.debit = Some(v);
            } else if matches!(parse_clean_number_str(raw), NumericParse::Null) {
                row.debit = None;
            }
        }
        GridColumn::Credit => {
            if let NumericParse::Value(v) = parse_clean_number_str(raw) {
                row.credit = Some(v);
            } else if matches!(parse_clean_number_str(raw), NumericParse::Null) {
                row.credit = None;
            }
        }
        GridColumn::FxRate => {
            if let NumericParse::Value(v) = parse_clean_number_str(raw) {
                row.fx_rate = Some(v);
            } else if matches!(parse_clean_number_str(raw), NumericParse::Null) {
                row.fx_rate = None;
            }
        }
        GridColumn::Memo => row.memo = opt_str(),
        GridColumn::RowId | GridColumn::SourceFile | GridColumn::SheetName | GridColumn::RowNum => {
        }
    }
}

/// Scales auto-scroll speed smoothly based on how far the pointer is dragged past an edge.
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

fn reveal_in_explorer(path: &Path) {
    if let Ok(abs) = std::fs::canonicalize(path) {
        let s = abs.to_string_lossy();
        let cleaned = s.strip_prefix(r"\\?\").unwrap_or(&s);
        let _ = std::process::Command::new("explorer.exe")
            .arg(format!("/select,{cleaned}"))
            .spawn();
    }
}
