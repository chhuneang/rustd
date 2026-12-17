use eframe::egui::{self, Color32, RichText, Stroke};

use crate::theme::{
    self, ACCENT, BG_ELEVATED, BG_SURFACE, BORDER, SUCCESS, TEXT_MUTED, TEXT_PRIMARY,
};
use crate::ui::grid_tab::GridTabState;
use crate::ui::import_tab::{ImportAction, ImportTabState};
use crate::worker::{DbWorker, WorkerResponse};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Import,
    Grid,
}

pub struct RustdApp {
    tab: ActiveTab,
    import_tab: ImportTabState,
    grid_tab: GridTabState,
    worker: DbWorker,
}

impl RustdApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::apply_theme(&cc.egui_ctx);
        let worker = DbWorker::spawn(cc.egui_ctx.clone());
        Self {
            tab: ActiveTab::Import,
            import_tab: ImportTabState::default(),
            grid_tab: GridTabState::default(),
            worker,
        }
    }

    fn drain_worker(&mut self) {
        while let Some(resp) = self.worker.try_recv() {
            match resp {
                WorkerResponse::DbOpened {
                    path,
                    result,
                    saved_report,
                } => {
                    self.grid_tab.on_db_opened(&self.worker, path.clone(), result);
                    if let Some(rep) = saved_report {
                        let keep_existing_session_report = self
                            .import_tab
                            .report
                            .as_ref()
                            .is_some_and(|r| r.output_path == path && r.elapsed_secs > 0.0);
                        if !keep_existing_session_report {
                            self.import_tab.load_existing_db_report(path, *rep);
                        }
                    }
                }
                WorkerResponse::SummaryReady {
                    query_id,
                    elapsed_ms,
                    result,
                } => {
                    self.grid_tab.on_summary_ready(query_id, elapsed_ms, result);
                }
                WorkerResponse::SliceReady {
                    query_id,
                    offset,
                    col_slice_start,
                    elapsed_ms,
                    rows,
                    error,
                } => {
                    self.grid_tab.on_slice_ready(
                        query_id,
                        offset,
                        col_slice_start,
                        elapsed_ms,
                        rows,
                        error,
                    );
                }
                WorkerResponse::DistinctReady {
                    request_id,
                    col_id,
                    result,
                } => {
                    self.grid_tab.on_distinct_ready(request_id, col_id, result);
                }
                WorkerResponse::RangeStatsReady {
                    query_id,
                    range,
                    result,
                } => {
                    self.grid_tab.on_range_stats_ready(query_id, range, result);
                }
                WorkerResponse::CellInspectorReady { request_id, result } => {
                    self.grid_tab.on_cell_inspector_ready(request_id, result);
                }
                WorkerResponse::SqlAnalysisReady { request_id, result } => {
                    self.grid_tab.on_sql_analysis_ready(request_id, result);
                }
                WorkerResponse::OptionalGlRolesUpdated { sheet_id, result } => {
                    self.grid_tab
                        .on_optional_roles_updated(&self.worker, sheet_id, result);
                }
                WorkerResponse::ExportDone { kind, path, result } => {
                    self.grid_tab.on_export_done(kind, path, result);
                }
            }
        }
    }
}

impl eframe::App for RustdApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_worker();

        match self.import_tab.poll_progress(ctx) {
            ImportAction::PrepareRepairDb(ack_tx) => {
                self.grid_tab.close_db_and_ack(&self.worker, ack_tx);
            }
            ImportAction::LoadDbAndNotify(db_path) => {
                self.grid_tab.open_db(&self.worker, db_path);
            }
            ImportAction::PrepareWriteDb | ImportAction::SwitchToGrid | ImportAction::None => {}
        }

        egui::TopBottomPanel::top("top_bar")
            .exact_height(38.0)
            .frame(
                egui::Frame::new()
                    .fill(BG_SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    theme::pill_badge(ui, "rustd v4.1", ACCENT.gamma_multiply(0.25), ACCENT);
                    ui.add_space(6.0);

                    tab_button(
                        ui,
                        &mut self.tab,
                        ActiveTab::Import,
                        "1. Import & Reconcile",
                    );
                    tab_button(
                        ui,
                        &mut self.tab,
                        ActiveTab::Grid,
                        "2. Grid View & Analysis",
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Open DB...").clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("DuckDB / Parquet", &["duckdb", "parquet"])
                                .pick_file()
                            {
                                self.grid_tab.open_db(&self.worker, path);
                                self.tab = ActiveTab::Grid;
                            }
                        }

                        if let Some(db) = &self.grid_tab.db_path {
                            let label =
                                db.file_name().and_then(|s| s.to_str()).unwrap_or("dataset");
                            if self.grid_tab.db_ready {
                                theme::pill_badge(ui, label, SUCCESS.gamma_multiply(0.18), SUCCESS);
                            } else {
                                theme::pill_badge(ui, label, BG_ELEVATED, TEXT_MUTED);
                            }
                        } else {
                            theme::pill_badge(ui, "No Dataset", BG_ELEVATED, TEXT_MUTED);
                        }
                    });
                });
            });

        match self.tab {
            ActiveTab::Import => {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::new()
                            .fill(theme::BG_APP)
                            .inner_margin(egui::Margin::same(12)),
                    )
                    .show(ctx, |ui| match self.import_tab.ui(ui, ctx) {
                        ImportAction::PrepareWriteDb => {
                            self.grid_tab.close_db(&self.worker);
                        }
                        ImportAction::PrepareRepairDb(ack_tx) => {
                            self.grid_tab.close_db_and_ack(&self.worker, ack_tx);
                        }
                        ImportAction::LoadDbAndNotify(db_path) => {
                            self.grid_tab.open_db(&self.worker, db_path);
                        }
                        ImportAction::SwitchToGrid => {
                            self.tab = ActiveTab::Grid;
                        }
                        ImportAction::None => {}
                    });
            }
            ActiveTab::Grid => {
                self.grid_tab.ui(ctx, &self.worker);
            }
        }
    }
}

fn tab_button(ui: &mut egui::Ui, current: &mut ActiveTab, target: ActiveTab, label: &str) {
    let active = *current == target;
    let fill = if active { ACCENT } else { BG_ELEVATED };
    let text_col = if active { Color32::WHITE } else { TEXT_PRIMARY };
    let btn = egui::Button::new(RichText::new(label).color(text_col).strong())
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, if active { ACCENT } else { BORDER }));
    if ui.add(btn).clicked() {
        *current = target;
    }
}
