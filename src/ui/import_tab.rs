use eframe::egui::{self, Color32, RichText, Stroke};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

use crate::audit::{ImportAuditReport, SheetAuditRecord, ValidationStatus};
use crate::header_detect::{scan_folder_structures, FolderScanResult, DEFAULT_PREVIEW_ROWS};
use crate::header_mapper::{
    apply_profile_to_scan, auto_match_profile, build_profile_from_scan, default_profiles_dir,
    load_profiles, save_profile, set_manual_optional_role, MappingProfile,
};
use crate::ingest::{
    format_file_size, repair_sheets_in_db, run_lossless_ingest, ImportStage, IngestConfig,
    OutputFormat, ParquetCompression, PerformanceConfig, ProgressSnapshot, RepairConfig,
    SheetRepairSpec,
};
use crate::sample_gen::generate_sample_dataset;
use crate::schema::{format_count, CanonicalCol};
use crate::theme::{
    self, ACCENT, BG_ELEVATED, BG_ROW_STRIPE, BORDER, DANGER, SUCCESS, TEXT_MUTED, TEXT_PRIMARY,
    WARNING,
};
use crate::xlsx_stream::{index_to_excel_col, scan_workbook_preview};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportPanelTab {
    StructurePreview,
    AuditReport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditStatusFilter {
    All,
    Failed,
    Warnings,
    Passed,
}

pub enum ImportAction {
    None,
    PrepareWriteDb,
    PrepareRepairDb(mpsc::Sender<()>),
    LoadDbAndNotify(PathBuf),
    SwitchToGrid,
}

struct ReplaceScanOutcome {
    target_sheet_id: i64,
    target_workbook_name: String,
    target_sheet_name: String,
    source_path: PathBuf,
    sheet_names: Vec<String>,
    error: Option<String>,
}

struct ReplaceSheetPickerState {
    target_sheet_id: i64,
    target_workbook_name: String,
    target_sheet_name: String,
    source_path: PathBuf,
    available_sheets: Vec<String>,
    selected_sheet_idx: usize,
}

enum ScanMsg {
    Progress {
        done: usize,
        total: usize,
        workbook: String,
    },
    Done(Result<FolderScanResult, String>),
}

pub struct ImportTabState {
    pub input_dir: String,
    pub output_path: String,
    pub output_format: OutputFormat,
    pub sharded_parquet_dir: String,
    pub resume_from_checkpoints: bool,

    pub perf: PerformanceConfig,
    pub show_perf_panel: bool,
    pub show_optional_gl_roles: bool,

    pub profiles_dir: PathBuf,
    pub profiles: Vec<MappingProfile>,
    pub selected_profile_idx: Option<usize>,
    pub profile_name_input: String,

    pub scan_result: Option<FolderScanResult>,
    pub selected_sheet_idx: usize,
    pub active_panel: ImportPanelTab,

    pub is_scanning: bool,
    pub is_running: bool,
    pub status_text: String,
    pub last_error: Option<String>,
    pub last_saved_path: Option<PathBuf>,
    pub last_saved_bytes: u64,

    pub progress: Option<ProgressSnapshot>,
    pub report: Option<ImportAuditReport>,
    pub audit_status_filter: AuditStatusFilter,

    cancel_flag: Arc<AtomicBool>,
    scan_rx: Option<Receiver<ScanMsg>>,
    ingest_rx: Option<Receiver<Result<ImportAuditReport, String>>>,
    progress_rx: Option<Receiver<ProgressSnapshot>>,
    replace_scan_rx: Option<Receiver<ReplaceScanOutcome>>,
    pending_sheet_picker: Option<ReplaceSheetPickerState>,
    pending_repair_specs: Option<(PathBuf, Vec<SheetRepairSpec>)>,
}

impl Default for ImportTabState {
    fn default() -> Self {
        let profiles_dir = default_profiles_dir();
        let profiles = load_profiles(&profiles_dir);
        Self {
            input_dir: "./gl_test_xlsx".to_string(),
            output_path: "./rustd_dataset.duckdb".to_string(),
            output_format: OutputFormat::DuckDb,
            sharded_parquet_dir: "./rustd_dataset_shards".to_string(),
            resume_from_checkpoints: true,
            perf: PerformanceConfig::default_for_32gb(),
            show_perf_panel: false,
            show_optional_gl_roles: false,
            profiles_dir,
            profiles,
            selected_profile_idx: None,
            profile_name_input: "optional_gl_roles".to_string(),
            scan_result: None,
            selected_sheet_idx: 0,
            active_panel: ImportPanelTab::StructurePreview,
            is_scanning: false,
            is_running: false,
            status_text: "Step 1: Select an Excel folder, then Scan or Import All Original Data."
                .to_string(),
            last_error: None,
            last_saved_path: None,
            last_saved_bytes: 0,
            progress: None,
            report: None,
            audit_status_filter: AuditStatusFilter::All,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            scan_rx: None,
            ingest_rx: None,
            progress_rx: None,
            replace_scan_rx: None,
            pending_sheet_picker: None,
            pending_repair_specs: None,
        }
    }
}

impl ImportTabState {
    pub fn load_existing_db_report(&mut self, db_path: PathBuf, report: ImportAuditReport) {
        if self.is_running || self.is_scanning {
            return;
        }
        self.output_path = db_path.display().to_string();
        self.output_format = if report.output_format == "sharded_parquet" {
            OutputFormat::ShardedParquet
        } else {
            OutputFormat::DuckDb
        };
        if let Some(ref sdir) = report.sharded_parquet_dir {
            self.sharded_parquet_dir = sdir.display().to_string();
        }
        self.last_saved_path = Some(db_path);
        self.last_saved_bytes = report.output_bytes;
        self.report = Some(report);
        self.active_panel = ImportPanelTab::AuditReport;
        self.audit_status_filter = AuditStatusFilter::All;
        self.last_error = None;
    }

    pub fn poll_progress(&mut self, ctx: &egui::Context) -> ImportAction {
        let mut finished_db: Option<PathBuf> = None;

        if let Some(rx) = &self.scan_rx {
            let mut done_msg = None;
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    ScanMsg::Progress {
                        done,
                        total,
                        workbook,
                    } => {
                        self.status_text =
                            format!("Scanning workbook structures {done}/{total}: {workbook}");
                    }
                    ScanMsg::Done(res) => {
                        done_msg = Some(res);
                    }
                }
            }
            if let Some(res) = done_msg {
                self.is_scanning = false;
                self.scan_rx = None;
                match res {
                    Ok(mut scan) => {
                        self.profiles = load_profiles(&self.profiles_dir);
                        if let Some(idx) = self.selected_profile_idx {
                            if let Some(p) = self.profiles.get(idx) {
                                apply_profile_to_scan(&mut scan, Some(p));
                            }
                        } else if let Some(matched) = auto_match_profile(&self.profiles, &scan) {
                            let name = matched.profile_name.clone();
                            self.selected_profile_idx =
                                self.profiles.iter().position(|p| p.profile_name == name);
                            apply_profile_to_scan(&mut scan, Some(matched));
                        }
                        self.selected_sheet_idx = 0;
                        self.active_panel = ImportPanelTab::StructurePreview;
                        self.status_text = format!(
                            "Scanned {} workbook(s), {} worksheet(s), {} matching schema group(s) in {:.2}s.",
                            scan.total_workbooks,
                            scan.total_worksheets,
                            scan.schema_groups.len(),
                            scan.elapsed_secs
                        );
                        self.last_error = None;
                        self.scan_result = Some(scan);
                    }
                    Err(e) => {
                        self.last_error = Some(e.clone());
                        self.status_text = format!("Scan stopped: {e}");
                    }
                }
            }
        }

        if let Some(rx) = &self.progress_rx {
            while let Ok(snap) = rx.try_recv() {
                self.status_text = snap.message.clone();
                self.progress = Some(snap);
            }
        }

        if let Some(rx) = &self.ingest_rx {
            if let Ok(res) = rx.try_recv() {
                self.is_running = false;
                self.ingest_rx = None;
                self.progress_rx = None;
                match res {
                    Ok(rep) => {
                        let out = rep.output_path.clone();
                        self.last_saved_path = Some(out.clone());
                        self.last_saved_bytes = rep.output_bytes;
                        self.status_text = format!(
                            "[{}] {} raw rows across {} sheet(s) in {:.2}s ({:.0} rows/s).",
                            rep.overall_status.as_str(),
                            format_count(rep.total_rows as i64),
                            rep.total_sheets,
                            rep.elapsed_secs,
                            rep.rows_per_sec
                        );
                        self.active_panel = ImportPanelTab::AuditReport;
                        self.report = Some(rep);
                        finished_db = Some(out);
                    }
                    Err(err) => {
                        self.last_error = Some(err.clone());
                        self.status_text = format!("Import stopped: {err}");
                    }
                }
            }
        }

        if let Some(rx) = &self.replace_scan_rx {
            if let Ok(outcome) = rx.try_recv() {
                self.replace_scan_rx = None;
                self.handle_replace_scan_outcome(outcome);
            }
        }

        if let Some((db_path, specs)) = self.pending_repair_specs.take() {
            let mut action = ImportAction::None;
            self.start_repair(ctx.clone(), db_path, specs, &mut action);
            return action;
        }

        if let Some(db) = finished_db {
            ImportAction::LoadDbAndNotify(db)
        } else {
            ImportAction::None
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> ImportAction {
        let mut action = ImportAction::None;

        self.render_config_and_actions(ui, ctx, &mut action);

        if let Some(err) = &self.last_error {
            ui.add_space(6.0);
            egui::Frame::new()
                .fill(DANGER.gamma_multiply(0.14))
                .stroke(Stroke::new(1.0_f32, DANGER.gamma_multiply(0.5)))
                .corner_radius(4)
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.colored_label(DANGER, format!("Error: {err}"));
                });
        }

        if self.is_running || self.progress.is_some() {
            ui.add_space(6.0);
            self.render_progress_card(ui);
        }

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            tab_pill(
                ui,
                &mut self.active_panel,
                ImportPanelTab::StructurePreview,
                "Steps 3–4: Worksheet & Header Preview",
            );
            tab_pill(
                ui,
                &mut self.active_panel,
                ImportPanelTab::AuditReport,
                "Step 7: Data Completeness & Audit Report",
            );
            if let Some(rep) = &self.report {
                ui.add_space(8.0);
                theme::validation_badge(ui, rep.overall_status.as_str());
            }
        });
        ui.add_space(4.0);

        match self.active_panel {
            ImportPanelTab::StructurePreview => {
                self.render_structure_preview_panel(ui);
            }
            ImportPanelTab::AuditReport => {
                self.render_audit_report_panel(ui, ctx, &mut action);
            }
        }

        self.render_replace_sheet_picker_modal(ctx, &mut action);

        action
    }

    fn render_config_and_actions(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        action: &mut ImportAction,
    ) {
        let busy = self.is_running || self.is_scanning;
        theme::card_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Lossless Audit Import Workflow");
                ui.label(
                    RichText::new(
                        "(No predefined GL headers required • Preserves all columns & values)",
                    )
                    .color(TEXT_MUTED)
                    .size(11.5),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.render_save_badge(ui);
                    ui.checkbox(&mut self.show_perf_panel, "Performance & Recovery");
                    ui.checkbox(&mut self.show_optional_gl_roles, "Optional GL Roles");
                });
            });

            ui.add_space(6.0);
            egui::Grid::new("import_cfg_grid")
                .num_columns(3)
                .spacing([10.0, 6.0])
                .show(ui, |ui| {
                    // Row 1: Step 1 Input Folder
                    ui.label(RichText::new("1. Excel Folder:").strong());
                    ui.add_sized(
                        [380.0, 22.0],
                        egui::TextEdit::singleline(&mut self.input_dir),
                    );
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!busy, egui::Button::new("Browse..."))
                            .clicked()
                        {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.input_dir = dir.display().to_string();
                            }
                        }
                        if ui
                            .add_enabled(!busy, egui::Button::new("Generate Sample"))
                            .on_hover_text("Create synthetic multi-schema Excel files in folder")
                            .clicked()
                        {
                            let target = PathBuf::from(self.input_dir.trim());
                            match generate_sample_dataset(&target, 250) {
                                Ok(()) => {
                                    self.last_error = None;
                                    self.status_text = format!(
                                        "Generated synthetic sample workbooks in {}",
                                        target.display()
                                    );
                                }
                                Err(e) => self.last_error = Some(format!("{e:#}")),
                            }
                        }
                        if ui
                            .add_enabled(!busy, egui::Button::new("2. Scan Workbooks & Sheets"))
                            .clicked()
                        {
                            self.start_scan(ctx.clone());
                        }
                    });
                    ui.end_row();

                    // Row 2: Step 5 Output Format & Path
                    ui.label(RichText::new("5. Output Format:").strong());
                    ui.horizontal(|ui| {
                        let prev = self.output_format;
                        if ui
                            .add_enabled(
                                !busy,
                                egui::SelectableLabel::new(
                                    self.output_format == OutputFormat::DuckDb,
                                    "DuckDB (.duckdb)",
                                ),
                            )
                            .clicked()
                        {
                            self.output_format = OutputFormat::DuckDb;
                        }
                        if ui
                            .add_enabled(
                                !busy,
                                egui::SelectableLabel::new(
                                    self.output_format == OutputFormat::ShardedParquet,
                                    "Sharded Parquet + DuckDB View (100M+)",
                                ),
                            )
                            .clicked()
                        {
                            self.output_format = OutputFormat::ShardedParquet;
                        }
                        let _ = prev;
                        ui.add_space(8.0);
                        ui.label("Output DB:");
                        ui.add_sized(
                            [240.0, 22.0],
                            egui::TextEdit::singleline(&mut self.output_path),
                        );
                        if ui
                            .add_enabled(!busy, egui::Button::new("Save As..."))
                            .clicked()
                        {
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter("DuckDB Database", &["duckdb"])
                                .set_file_name("rustd_dataset.duckdb")
                                .save_file()
                            {
                                self.output_path = p.display().to_string();
                            }
                        }
                    });
                    ui.label("");
                    ui.end_row();

                    if self.output_format == OutputFormat::ShardedParquet {
                        ui.label("Parquet Shards Dir:");
                        ui.add_sized(
                            [380.0, 22.0],
                            egui::TextEdit::singleline(&mut self.sharded_parquet_dir),
                        );
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!busy, egui::Button::new("Folder..."))
                                .clicked()
                            {
                                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                    self.sharded_parquet_dir = dir.display().to_string();
                                }
                            }
                            ui.checkbox(
                                &mut self.resume_from_checkpoints,
                                "Resume from verified sheet checkpoints",
                            );
                        });
                        ui.end_row();
                    }
                });

            if self.show_perf_panel {
                ui.add_space(6.0);
                egui::Frame::new()
                    .fill(BG_ELEVATED)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(4)
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Max Workers:");
                            ui.add(egui::DragValue::new(&mut self.perf.max_workers).range(1..=16));
                            ui.separator();
                            ui.label("Parquet Chunk Rows:");
                            ui.add(
                                egui::DragValue::new(&mut self.perf.parquet_chunk_rows)
                                    .range(10_000..=1_000_000)
                                    .speed(10_000),
                            );
                            ui.separator();
                            ui.label("DuckDB Mem Limit (MB):");
                            ui.add(
                                egui::DragValue::new(&mut self.perf.duckdb_memory_limit_mb)
                                    .range(512..=28_672)
                                    .speed(256),
                            );
                            ui.separator();
                            ui.label("Compression:");
                            egui::ComboBox::from_id_salt("parquet_comp_cb")
                                .selected_text(self.perf.compression.label())
                                .show_ui(ui, |ui| {
                                    for c in [
                                        ParquetCompression::Zstd,
                                        ParquetCompression::Snappy,
                                        ParquetCompression::Uncompressed,
                                    ] {
                                        ui.selectable_value(
                                            &mut self.perf.compression,
                                            c,
                                            c.label(),
                                        );
                                    }
                                });
                            ui.separator();
                            ui.checkbox(
                                &mut self.perf.use_parquet_staging_for_duckdb,
                                "Parallel Parquet staging for DuckDB",
                            );
                        });
                    });
            }

            if self.show_optional_gl_roles {
                ui.add_space(6.0);
                egui::Frame::new()
                    .fill(BG_ELEVATED)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(4)
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Optional GL Role Profile:")
                                    .color(TEXT_MUTED)
                                    .size(12.0),
                            );
                            let current_label = self
                                .selected_profile_idx
                                .and_then(|i| self.profiles.get(i))
                                .map(|p| p.profile_name.as_str())
                                .unwrap_or("Auto-Hint (Optional)");
                            let mut changed = None;
                            egui::ComboBox::from_id_salt("opt_gl_profile_cb")
                                .selected_text(current_label)
                                .width(170.0)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_label(
                                            self.selected_profile_idx.is_none(),
                                            "Auto-Hint (Optional)",
                                        )
                                        .clicked()
                                    {
                                        changed = Some(None);
                                    }
                                    for (idx, p) in self.profiles.iter().enumerate() {
                                        if ui
                                            .selectable_label(
                                                self.selected_profile_idx == Some(idx),
                                                &p.profile_name,
                                            )
                                            .clicked()
                                        {
                                            changed = Some(Some(idx));
                                        }
                                    }
                                });
                            if let Some(new_sel) = changed {
                                self.selected_profile_idx = new_sel;
                                if let Some(scan) = &mut self.scan_result {
                                    let prof = new_sel.and_then(|i| self.profiles.get(i));
                                    apply_profile_to_scan(scan, prof);
                                }
                            }
                            ui.add(
                                egui::TextEdit::singleline(&mut self.profile_name_input)
                                    .desired_width(140.0),
                            );
                            if ui
                                .add_enabled(
                                    self.scan_result.is_some(),
                                    egui::Button::new("Save Role Profile"),
                                )
                                .clicked()
                            {
                                self.save_optional_profile();
                            }
                        });
                    });
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!busy, theme::primary_button("6. Import All Original Data"))
                    .clicked()
                {
                    *action = ImportAction::PrepareWriteDb;
                    self.start_ingest(ctx.clone());
                }

                if busy {
                    if ui
                        .add(egui::Button::new(
                            RichText::new("Cancel").color(DANGER).strong(),
                        ))
                        .clicked()
                    {
                        self.cancel_flag.store(true, Ordering::Relaxed);
                        self.status_text = "Cancelling safely...".to_string();
                    }
                    ui.spinner();
                }

                if self.report.is_some()
                    && !busy
                    && ui.button("8. Open Grid View & Analysis ->").clicked()
                {
                    *action = ImportAction::SwitchToGrid;
                }

                ui.label(RichText::new(&self.status_text).color(TEXT_MUTED));
            });
        });
    }

    fn render_save_badge(&self, ui: &mut egui::Ui) {
        let cur = PathBuf::from(self.output_path.trim());
        if self.is_running {
            theme::pill_badge(ui, "Importing...", ACCENT.gamma_multiply(0.22), ACCENT);
            return;
        }
        if self
            .last_saved_path
            .as_ref()
            .is_some_and(|p| p == &cur && cur.is_file())
        {
            if ui.small_button("Open Folder").clicked() {
                reveal_in_explorer(&cur);
            }
            theme::pill_badge(
                ui,
                &format!("Saved ({})", format_file_size(self.last_saved_bytes)),
                SUCCESS.gamma_multiply(0.18),
                SUCCESS,
            );
        } else if cur.is_file() {
            let sz = std::fs::metadata(&cur).map(|m| m.len()).unwrap_or(0);
            theme::pill_badge(
                ui,
                &format!("On disk ({})", format_file_size(sz)),
                SUCCESS.gamma_multiply(0.12),
                SUCCESS,
            );
        } else {
            theme::pill_badge(
                ui,
                "Not imported yet",
                WARNING.gamma_multiply(0.15),
                WARNING,
            );
        }
    }

    fn render_progress_card(&self, ui: &mut egui::Ui) {
        let Some(p) = &self.progress else {
            return;
        };
        theme::card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                theme::pill_badge(ui, p.stage.label(), ACCENT.gamma_multiply(0.22), ACCENT);
                ui.separator();
                ui.label(format!(
                    "Workbooks: {}/{}",
                    p.completed_workbooks, p.total_workbooks
                ));
                ui.separator();
                ui.label(format!(
                    "Worksheets: {}/{}",
                    p.completed_worksheets, p.total_worksheets
                ));
                if !p.current_workbook.is_empty() {
                    ui.separator();
                    ui.label(
                        RichText::new(format!(
                            "Current: {} :: {}",
                            p.current_workbook, p.current_worksheet
                        ))
                        .color(TEXT_PRIMARY),
                    );
                }
            });

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let est_str = p
                    .estimated_total_rows
                    .map(|v| format_count(v as i64))
                    .unwrap_or_else(|| "Unknown".to_string());
                ui.label(
                    RichText::new(format!(
                        "Rows: {} / {}",
                        format_count(p.rows_processed as i64),
                        est_str
                    ))
                    .monospace()
                    .size(12.0),
                );
                ui.separator();
                ui.label(
                    RichText::new(format!("Speed: {:.0} rows/s", p.rows_per_sec))
                        .monospace()
                        .size(12.0),
                );
                ui.separator();
                ui.label(
                    RichText::new(format!("Elapsed: {:.1}s", p.elapsed_secs))
                        .monospace()
                        .size(12.0),
                );
                ui.separator();
                let eta_str = p
                    .eta_secs
                    .map(|e| format!("{e:.1}s"))
                    .unwrap_or_else(|| "Unknown".to_string());
                ui.label(
                    RichText::new(format!("ETA: {eta_str}"))
                        .monospace()
                        .size(12.0),
                );
                ui.separator();
                let rss_str = p
                    .memory_rss_bytes
                    .map(format_file_size)
                    .unwrap_or_else(|| "N/A".to_string());
                ui.label(
                    RichText::new(format!("Memory RSS: {rss_str}"))
                        .monospace()
                        .size(12.0),
                );
            });

            ui.add_space(5.0);
            if p.stage == ImportStage::Completed {
                ui.add(
                    egui::ProgressBar::new(1.0)
                        .text("100% — Completed")
                        .fill(SUCCESS.gamma_multiply(0.7)),
                );
            } else if let Some(total) = p.estimated_total_rows.filter(|&t| t > 0) {
                let frac = (p.rows_processed as f32 / total as f32).clamp(0.0, 0.99);
                ui.add(egui::ProgressBar::new(frac).text(format!(
                    "{:.1}% ({} / {})",
                    frac * 100.0,
                    format_count(p.rows_processed as i64),
                    format_count(total as i64)
                )));
            } else {
                theme::indeterminate_progress_bar(
                    ui,
                    18.0,
                    &format!(
                        "{} rows processed (total row count unknown)",
                        format_count(p.rows_processed as i64)
                    ),
                );
            }
        });
    }

    fn render_structure_preview_panel(&mut self, ui: &mut egui::Ui) {
        let Some(scan) = &mut self.scan_result else {
            theme::card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new(
                        "Click '2. Scan Workbooks & Sheets' to preview detected headers, adjust header rows (or set No Header Row), or click '6. Import All Original Data' directly for zero-config lossless import.",
                    )
                    .color(TEXT_MUTED),
                );
            });
            return;
        };

        let avail_h = ui.available_height().max(320.0);
        let sheets_len = scan.sheets.len();
        if self.selected_sheet_idx >= sheets_len {
            self.selected_sheet_idx = 0;
        }

        ui.horizontal_top(|ui| {
            // Left sheet list (~300px)
            theme::card_frame().show(ui, |ui| {
                ui.set_width(295.0);
                ui.set_min_height(avail_h - 24.0);
                ui.set_max_height(avail_h - 24.0);
                ui.strong(format!(
                    "Worksheets ({} in {} files)",
                    scan.total_worksheets, scan.total_workbooks
                ));
                if !scan.schema_groups.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "{} identical-header group(s) detected (optional combine)",
                            scan.schema_groups.len()
                        ))
                        .color(ACCENT)
                        .size(11.0),
                    );
                }
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("preview_sheet_list_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (idx, s) in scan.sheets.iter().enumerate() {
                            let selected = idx == self.selected_sheet_idx;
                            let hdr_badge = if s.error.is_some() {
                                "ERROR".to_string()
                            } else if !s.header_selection.has_header_row {
                                "No Header".to_string()
                            } else {
                                let hs = s.header_selection.header_start_row.unwrap_or(1);
                                let he = s.header_selection.header_end_row.unwrap_or(hs);
                                if hs == he {
                                    format!("Hdr R{hs}")
                                } else {
                                    format!("Hdr R{hs}-{he}")
                                }
                            };
                            let rows_txt = s
                                .declared_rows
                                .map(|r| format!("~{} rows", format_count(r as i64)))
                                .unwrap_or_else(|| "unknown rows".to_string());
                            let label = format!(
                                "{} :: {}\n{} • {} cols • {}",
                                s.workbook_name,
                                s.sheet_name,
                                hdr_badge,
                                s.columns.len(),
                                rows_txt
                            );
                            let txt_col = if s.error.is_some() {
                                DANGER
                            } else if selected {
                                Color32::WHITE
                            } else {
                                TEXT_PRIMARY
                            };
                            if ui
                                .selectable_label(
                                    selected,
                                    RichText::new(label).color(txt_col).size(11.5),
                                )
                                .clicked()
                            {
                                self.selected_sheet_idx = idx;
                            }
                        }
                    });
            });

            ui.add_space(6.0);

            // Right worksheet preview + header controls
            theme::card_frame().show(ui, |ui| {
                ui.set_min_width(ui.available_width().max(320.0));
                ui.set_min_height(avail_h - 24.0);
                ui.set_max_height(avail_h - 24.0);

                let sheet = &mut scan.sheets[self.selected_sheet_idx];
                if let Some(err) = &sheet.error {
                    ui.colored_label(
                        DANGER,
                        format!(
                            "Worksheet error ({} :: {}): {err}",
                            sheet.workbook_name, sheet.sheet_name
                        ),
                    );
                    return;
                }

                // Header selection controls
                let mut has_hdr = sheet.header_selection.has_header_row;
                let mut start_r = sheet.header_selection.header_start_row.unwrap_or(1);
                let mut end_r = sheet.header_selection.header_end_row.unwrap_or(start_r);
                let mut changed = false;

                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("{} :: {}", sheet.workbook_name, sheet.sheet_name));
                    theme::pill_badge(
                        ui,
                        sheet.header_selection.confidence.label(),
                        ACCENT.gamma_multiply(0.18),
                        ACCENT,
                    );
                    if !sheet.unsupported_features.is_empty() {
                        theme::pill_badge(
                            ui,
                            &format!("{} feature warning(s)", sheet.unsupported_features.len()),
                            WARNING.gamma_multiply(0.18),
                            WARNING,
                        );
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    if ui.checkbox(&mut has_hdr, "Has Header Row").changed() {
                        changed = true;
                    }
                    if has_hdr {
                        ui.label("Header Start Row:");
                        if ui
                            .add(egui::DragValue::new(&mut start_r).range(1..=200))
                            .changed()
                        {
                            if end_r < start_r {
                                end_r = start_r;
                            }
                            changed = true;
                        }
                        ui.label("End Row (multi-row):");
                        if ui
                            .add(egui::DragValue::new(&mut end_r).range(start_r..=200))
                            .changed()
                        {
                            changed = true;
                        }
                    }
                    ui.label(
                        RichText::new(format!(
                            "Data starts row {} • Click any preview row # below to set header",
                            if has_hdr { end_r + 1 } else { 1 }
                        ))
                        .color(TEXT_MUTED)
                        .size(11.5),
                    );
                });

                if changed {
                    sheet.set_header_selection(
                        has_hdr,
                        if has_hdr { Some(start_r) } else { None },
                        if has_hdr { Some(end_r) } else { None },
                        "Manually adjusted by user".to_string(),
                    );
                }

                if !sheet.unsupported_features.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "Detected Excel features with limited preservation: {}",
                            sheet.unsupported_features.join(", ")
                        ))
                        .color(WARNING)
                        .size(11.5),
                    );
                }

                ui.separator();

                // Top rows mini preview (click row number to pick header row)
                let body_h = (ui.available_height() - 14.0).max(160.0);
                let top_h = (body_h * 0.48).max(100.0);
                let bot_h = (body_h - top_h - 10.0).max(100.0);

                ui.label(
                    RichText::new("Top Rows Preview (blue = header, dim = pre-header metadata preserved in raw layer):")
                        .color(TEXT_MUTED)
                        .size(11.5),
                );
                let mut clicked_row_for_hdr: Option<u64> = None;
                let max_cols = sheet.columns.len().max(sheet.max_col_seen_in_preview).min(40);
                egui::ScrollArea::both()
                    .id_salt(("preview_rows_grid", self.selected_sheet_idx))
                    .max_height(top_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Grid::new(("prev_rows_tbl", self.selected_sheet_idx))
                            .striped(false)
                            .spacing([6.0, 2.0])
                            .show(ui, |ui| {
                                ui.strong("Row");
                                for c in 0..max_cols {
                                    ui.strong(index_to_excel_col(c));
                                }
                                ui.end_row();

                                for pr in &sheet.preview_rows {
                                    let is_hdr = sheet.header_selection.has_header_row
                                        && pr.excel_row
                                            >= sheet.header_selection.header_start_row.unwrap_or(1)
                                        && pr.excel_row
                                            <= sheet.header_selection.header_end_row.unwrap_or(1);
                                    let is_pre = sheet.header_selection.has_header_row
                                        && pr.excel_row
                                            < sheet.header_selection.header_start_row.unwrap_or(1);
                                    let row_btn_txt = format!("{}", pr.excel_row);
                                    let btn = egui::Button::new(
                                        RichText::new(row_btn_txt)
                                            .monospace()
                                            .size(11.0)
                                            .color(if is_hdr { Color32::WHITE } else { TEXT_MUTED }),
                                    )
                                    .fill(if is_hdr { ACCENT } else { BG_ELEVATED });
                                    if ui
                                        .add(btn)
                                        .on_hover_text("Click to set as header row")
                                        .clicked()
                                    {
                                        clicked_row_for_hdr = Some(pr.excel_row);
                                    }

                                    for c in 0..max_cols {
                                        let cell_txt = pr
                                            .cells
                                            .iter()
                                            .find(|cell| cell.col_pos == c)
                                            .and_then(|cell| cell.value.as_deref())
                                            .unwrap_or("");
                                        let col = if is_hdr {
                                            ACCENT
                                        } else if is_pre {
                                            TEXT_MUTED
                                        } else {
                                            TEXT_PRIMARY
                                        };
                                        ui.label(
                                            RichText::new(truncate_preview(cell_txt, 28))
                                                .color(col)
                                                .monospace()
                                                .size(11.0),
                                        );
                                    }
                                    ui.end_row();
                                }
                            });
                    });

                if let Some(r) = clicked_row_for_hdr {
                    sheet.set_header_selection(
                        true,
                        Some(r),
                        Some(r),
                        format!("Selected row {r} in preview"),
                    );
                }

                ui.add_space(6.0);
                ui.strong(format!("Detected Columns ({} preserved in exact order)", sheet.columns.len()));
                let show_gl = self.show_optional_gl_roles;
                let mut role_override: Option<(usize, Option<CanonicalCol>)> = None;

                egui::ScrollArea::both()
                    .id_salt(("preview_cols_tbl", self.selected_sheet_idx))
                    .max_height(bot_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Grid::new(("det_cols_grid", self.selected_sheet_idx))
                            .striped(true)
                            .spacing([10.0, 4.0])
                            .show(ui, |ui| {
                                ui.strong("Col");
                                ui.strong("Internal ID");
                                ui.strong("Original Header");
                                ui.strong("Flags");
                                ui.strong("Kind");
                                ui.strong("Sample Values");
                                if show_gl {
                                    ui.strong("Optional GL Role");
                                }
                                ui.end_row();

                                for col in &sheet.columns {
                                    ui.label(RichText::new(&col.excel_letter).monospace());
                                    ui.label(RichText::new(&col.internal_id).monospace().color(TEXT_MUTED));
                                    ui.label(RichText::new(&col.display_header).strong());
                                    let flags = if col.is_blank_header {
                                        "Blank".to_string()
                                    } else if col.is_duplicate_header {
                                        format!("Dup #{}", col.duplicate_occurrence)
                                    } else {
                                        "OK".to_string()
                                    };
                                    ui.label(RichText::new(flags).color(if col.is_blank_header || col.is_duplicate_header { WARNING } else { TEXT_MUTED }).size(11.5));
                                    ui.label(col.inferred_kind.as_str());
                                    let samp = if col.sample_values.is_empty() {
                                        "—".to_string()
                                    } else {
                                        col.sample_values.join(" | ")
                                    };
                                    ui.label(RichText::new(truncate_preview(&samp, 48)).monospace().color(TEXT_MUTED).size(11.0));
                                    if show_gl {
                                        let cur_lbl = col
                                            .optional_gl_role
                                            .map(|r| r.sql_name())
                                            .unwrap_or("(none)");
                                        egui::ComboBox::from_id_salt(("opt_role", self.selected_sheet_idx, col.col_pos))
                                            .selected_text(cur_lbl)
                                            .width(130.0)
                                            .show_ui(ui, |ui| {
                                                if ui.selectable_label(col.optional_gl_role.is_none(), "(none)").clicked() {
                                                    role_override = Some((col.col_pos, None));
                                                }
                                                for r in CanonicalCol::ALL {
                                                    if ui.selectable_label(col.optional_gl_role == Some(r), r.sql_name()).clicked() {
                                                        role_override = Some((col.col_pos, Some(r)));
                                                    }
                                                }
                                            });
                                    }
                                    ui.end_row();
                                }
                            });
                    });

                if let Some((cp, r_opt)) = role_override {
                    set_manual_optional_role(sheet, cp, r_opt);
                }
            });
        });

        // Recompute schema groups if user edited any header selection
        if let Some(scan) = &mut self.scan_result {
            scan.schema_groups = crate::header_detect::compute_schema_groups(&scan.sheets);
        }
    }

    fn render_audit_report_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        action: &mut ImportAction,
    ) {
        let Some(rep) = self.report.clone() else {
            theme::card_frame().show(ui, |ui| {
                ui.label(
                    RichText::new("Run '6. Import All Original Data' to generate the source-to-import audit reconciliation report.")
                        .color(TEXT_MUTED),
                );
            });
            return;
        };

        let busy = self.is_running || self.is_scanning || self.replace_scan_rx.is_some();
        let mut retry_specs: Vec<SheetRepairSpec> = Vec::new();
        let mut replace_target: Option<(i64, String, String, PathBuf)> = None;
        let mut missing_retry_names: Vec<String> = Vec::new();

        theme::card_frame().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong("Step 7: Data Completeness & Reconciliation Report");
                theme::validation_badge(ui, rep.overall_status.as_str());
                if rep.failed_sheets > 0
                    && ui
                        .add_enabled(
                            !busy,
                            theme::primary_button(&format!(
                                "Retry All Failed ({})",
                                rep.failed_sheets
                            )),
                        )
                        .on_hover_text("Re-import only failed sheets in-place inside the existing database")
                        .clicked()
                {
                    for s in &rep.sheets {
                        if s.validation_status == ValidationStatus::Fail {
                            if let Some(src) = self.resolve_sheet_source_path(s) {
                                retry_specs.push(SheetRepairSpec {
                                    sheet_id: s.sheet_id,
                                    source_path: src,
                                    source_sheet_name: s.sheet_name.clone(),
                                });
                            } else {
                                missing_retry_names
                                    .push(format!("{} :: {}", s.workbook_name, s.sheet_name));
                            }
                        }
                    }
                }
                if ui.button("Copy Report").clicked() {
                    ctx.copy_text(rep.to_plain_text());
                }
                if ui.button("Save JSON Report...").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("JSON", &["json"])
                        .set_file_name("rustd_audit_report.json")
                        .save_file()
                    {
                        if let Ok(json) = rep.to_json_pretty() {
                            let _ = std::fs::write(path, json);
                        }
                    }
                }
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                theme::kpi_card(
                    ui,
                    "Workbooks",
                    &rep.total_workbooks.to_string(),
                    TEXT_PRIMARY,
                );
                theme::kpi_card(
                    ui,
                    "Sheets (P/W/F)",
                    &format!(
                        "{}/{}/{}",
                        rep.passed_sheets, rep.warning_sheets, rep.failed_sheets
                    ),
                    if rep.failed_sheets > 0 {
                        DANGER
                    } else if rep.warning_sheets > 0 {
                        WARNING
                    } else {
                        SUCCESS
                    },
                );
                theme::kpi_card(
                    ui,
                    "Raw Rows",
                    &format_count(rep.total_rows as i64),
                    SUCCESS,
                );
                theme::kpi_card(
                    ui,
                    "Populated Cells",
                    &format_count(rep.total_non_empty_cells as i64),
                    TEXT_PRIMARY,
                );
                theme::kpi_card(
                    ui,
                    "Formulas",
                    &format_count(rep.total_formula_cells as i64),
                    TEXT_PRIMARY,
                );
                theme::kpi_card(
                    ui,
                    "Throughput",
                    &format!("{:.0} rows/s", rep.rows_per_sec),
                    ACCENT,
                );
                theme::kpi_card(
                    ui,
                    "Elapsed",
                    &format!("{:.2}s", rep.elapsed_secs),
                    TEXT_PRIMARY,
                );
            });

            if !rep.schema_groups.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Optional Combined Matching Views: {}",
                        rep.schema_groups
                            .iter()
                            .map(|g| format!("{} ({} sheets)", g.view_name, g.sheet_count))
                            .collect::<Vec<_>>()
                            .join(" | ")
                    ))
                    .color(ACCENT)
                    .size(12.0),
                );
            }

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Filter:").color(TEXT_MUTED).size(11.5));
                audit_filter_pill(
                    ui,
                    &mut self.audit_status_filter,
                    AuditStatusFilter::All,
                    &format!("All ({})", rep.total_sheets),
                    ACCENT,
                );
                audit_filter_pill(
                    ui,
                    &mut self.audit_status_filter,
                    AuditStatusFilter::Failed,
                    &format!("Failed ({})", rep.failed_sheets),
                    DANGER,
                );
                audit_filter_pill(
                    ui,
                    &mut self.audit_status_filter,
                    AuditStatusFilter::Warnings,
                    &format!("Warnings ({})", rep.warning_sheets),
                    WARNING,
                );
                audit_filter_pill(
                    ui,
                    &mut self.audit_status_filter,
                    AuditStatusFilter::Passed,
                    &format!("Passed ({})", rep.passed_sheets),
                    SUCCESS,
                );
            });

            ui.add_space(6.0);
            let avail_h = ui.available_height().max(180.0);
            egui::ScrollArea::both()
                .id_salt("audit_report_table_scroll")
                .max_height(avail_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Grid::new("audit_sheets_grid")
                        .striped(true)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.strong("Status");
                            ui.strong("Action");
                            ui.strong("Workbook");
                            ui.strong("Worksheet");
                            ui.strong("Dimension");
                            ui.strong("Rows (Imp/Src)");
                            ui.strong("Cols (Imp/Src)");
                            ui.strong("Cells (Imp/Src)");
                            ui.strong("Formulas");
                            ui.strong("Verified");
                            ui.strong("Notes / Warnings / Errors");
                            ui.end_row();

                            for s in &rep.sheets {
                                let matches_filter = match self.audit_status_filter {
                                    AuditStatusFilter::All => true,
                                    AuditStatusFilter::Failed => {
                                        s.validation_status == ValidationStatus::Fail
                                    }
                                    AuditStatusFilter::Warnings => {
                                        s.validation_status == ValidationStatus::Warning
                                    }
                                    AuditStatusFilter::Passed => {
                                        s.validation_status == ValidationStatus::Pass
                                    }
                                };
                                if !matches_filter {
                                    continue;
                                }

                                theme::validation_badge(ui, s.validation_status.as_str());

                                if s.validation_status == ValidationStatus::Fail {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        if ui
                                            .add_enabled(
                                                !busy,
                                                egui::Button::new(
                                                    RichText::new("Retry").size(11.0),
                                                ),
                                            )
                                            .on_hover_text(
                                                "Re-import this sheet from its original path",
                                            )
                                            .clicked()
                                        {
                                            if let Some(src) = self.resolve_sheet_source_path(s) {
                                                retry_specs.push(SheetRepairSpec {
                                                    sheet_id: s.sheet_id,
                                                    source_path: src,
                                                    source_sheet_name: s.sheet_name.clone(),
                                                });
                                            } else {
                                                missing_retry_names.push(format!(
                                                    "{} :: {}",
                                                    s.workbook_name, s.sheet_name
                                                ));
                                            }
                                        }
                                        if ui
                                            .add_enabled(
                                                !busy,
                                                egui::Button::new(
                                                    RichText::new("Replace File...").size(11.0),
                                                ),
                                            )
                                            .on_hover_text(
                                                "Pick a replacement Excel file to repair this sheet in-place",
                                            )
                                            .clicked()
                                        {
                                            if let Some(picked) = rfd::FileDialog::new()
                                                .add_filter(
                                                    "Excel Workbooks",
                                                    &["xlsx", "xlsm", "xls", "xlsb", "ods"],
                                                )
                                                .pick_file()
                                            {
                                                replace_target = Some((
                                                    s.sheet_id,
                                                    s.workbook_name.clone(),
                                                    s.sheet_name.clone(),
                                                    picked,
                                                ));
                                            }
                                        }
                                    });
                                } else {
                                    ui.label(RichText::new("—").color(TEXT_MUTED).size(11.0));
                                }

                                ui.label(&s.workbook_name);
                                ui.label(&s.sheet_name);
                                let dim = s
                                    .observed_dimension
                                    .as_deref()
                                    .or(s.declared_dimension.as_deref())
                                    .unwrap_or("-");
                                ui.label(RichText::new(dim).monospace());
                                ui.label(
                                    RichText::new(format!(
                                        "{}/{}",
                                        format_count(s.imported_row_count as i64),
                                        format_count(s.original_row_count as i64)
                                    ))
                                    .monospace(),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "{}/{}",
                                        s.imported_col_count, s.original_col_count
                                    ))
                                    .monospace(),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "{}/{}",
                                        format_count(s.imported_non_empty_cells as i64),
                                        format_count(s.original_non_empty_cells as i64)
                                    ))
                                    .monospace(),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "{}/{}",
                                        s.imported_formula_cells, s.original_formula_cells
                                    ))
                                    .monospace(),
                                );
                                ui.label(RichText::new(s.cells_verified.to_string()).monospace());

                                let mut notes = Vec::new();
                                if s.reused_cached_shard {
                                    notes.push("RESUMED FROM CHECKPOINT".to_string());
                                }
                                if let Some(err) = &s.import_error {
                                    notes.push(format!("ERROR: {err}"));
                                }
                                for m in &s.mismatches {
                                    notes.push(format!("MISMATCH: {m}"));
                                }
                                if !s.unsupported_features.is_empty() {
                                    notes.push(format!(
                                        "Unsupported: {}",
                                        s.unsupported_features.join(", ")
                                    ));
                                }
                                if !s.conversion_warnings.is_empty() {
                                    notes.push(format!(
                                        "Warnings: {}",
                                        s.conversion_warnings.join("; ")
                                    ));
                                }
                                let note_txt = if notes.is_empty() {
                                    "All source cells verified".to_string()
                                } else {
                                    notes.join(" | ")
                                };
                                let note_col = match s.validation_status {
                                    ValidationStatus::Fail => DANGER,
                                    ValidationStatus::Warning => WARNING,
                                    ValidationStatus::Pass => TEXT_MUTED,
                                };
                                ui.label(RichText::new(note_txt).color(note_col).size(11.5));
                                ui.end_row();
                            }
                        });
                });
        });

        if !missing_retry_names.is_empty() && retry_specs.is_empty() {
            self.last_error = Some(format!(
                "Source file(s) not found on disk for: {}. Use 'Replace File...' to select the fixed Excel file(s).",
                missing_retry_names.join(", ")
            ));
        } else if !missing_retry_names.is_empty() {
            self.status_text = format!(
                "Retrying {} sheet(s); skipped {} missing file(s) (use Replace File...).",
                retry_specs.len(),
                missing_retry_names.len()
            );
        }

        if !retry_specs.is_empty() {
            let db_path = self.active_repair_db_path(&rep);
            self.start_repair(ctx.clone(), db_path, retry_specs, action);
        } else if let Some((sheet_id, wb_name, sh_name, picked_path)) = replace_target {
            self.start_replace_preview_scan(ctx.clone(), sheet_id, wb_name, sh_name, picked_path);
        }
    }

    fn active_repair_db_path(&self, rep: &ImportAuditReport) -> PathBuf {
        if let Some(ref p) = self.last_saved_path {
            return p.clone();
        }
        if !rep.output_path.as_os_str().is_empty() {
            return rep.output_path.clone();
        }
        PathBuf::from(self.output_path.trim())
    }

    fn resolve_sheet_source_path(&self, s: &SheetAuditRecord) -> Option<PathBuf> {
        if let Some(ref p) = s.workbook_path {
            if p.is_file() {
                return Some(p.clone());
            }
        }
        let cand = PathBuf::from(self.input_dir.trim()).join(&s.workbook_name);
        if cand.is_file() {
            return Some(cand);
        }
        None
    }

    fn start_replace_preview_scan(
        &mut self,
        ctx: egui::Context,
        target_sheet_id: i64,
        target_workbook_name: String,
        target_sheet_name: String,
        source_path: PathBuf,
    ) {
        self.last_error = None;
        self.status_text = format!("Inspecting replacement file {}...", source_path.display());
        let (tx, rx) = mpsc::channel();
        self.replace_scan_rx = Some(rx);
        thread::spawn(move || {
            let prev = scan_workbook_preview(&source_path, 5);
            let outcome = if let Some(err) = prev.error {
                ReplaceScanOutcome {
                    target_sheet_id,
                    target_workbook_name,
                    target_sheet_name,
                    source_path,
                    sheet_names: Vec::new(),
                    error: Some(err),
                }
            } else {
                ReplaceScanOutcome {
                    target_sheet_id,
                    target_workbook_name,
                    target_sheet_name,
                    source_path,
                    sheet_names: prev.sheets.into_iter().map(|s| s.sheet_name).collect(),
                    error: None,
                }
            };
            let _ = tx.send(outcome);
            ctx.request_repaint();
        });
    }

    fn handle_replace_scan_outcome(&mut self, outcome: ReplaceScanOutcome) {
        if let Some(err) = outcome.error {
            self.last_error = Some(format!(
                "Could not open replacement workbook {}: {err}",
                outcome.source_path.display()
            ));
            return;
        }
        if outcome.sheet_names.is_empty() {
            self.last_error = Some(format!(
                "Replacement workbook {} contains no readable worksheets.",
                outcome.source_path.display()
            ));
            return;
        }

        let Some(rep) = &self.report else {
            return;
        };
        let db_path = self.active_repair_db_path(rep);

        // Case 1: Single-sheet replacement file -> map directly to the clicked failed sheet
        if outcome.sheet_names.len() == 1 {
            let spec = SheetRepairSpec {
                sheet_id: outcome.target_sheet_id,
                source_path: outcome.source_path,
                source_sheet_name: outcome.sheet_names[0].clone(),
            };
            self.pending_repair_specs = Some((db_path, vec![spec]));
            return;
        }

        // Case 2: Multiple sheets in replacement file; check if clicked failed sheet name matches
        let match_name = |target: &str| -> Option<String> {
            outcome
                .sheet_names
                .iter()
                .find(|n| n.as_str() == target)
                .or_else(|| {
                    outcome
                        .sheet_names
                        .iter()
                        .find(|n| n.eq_ignore_ascii_case(target))
                })
                .cloned()
        };

        if match_name(&outcome.target_sheet_name).is_some() {
            // Repair all failed sheets of this workbook that exist in the chosen replacement file
            let mut specs = Vec::new();
            for s in &rep.sheets {
                if s.validation_status == ValidationStatus::Fail
                    && s.workbook_name == outcome.target_workbook_name
                {
                    if let Some(matched) = match_name(&s.sheet_name) {
                        specs.push(SheetRepairSpec {
                            sheet_id: s.sheet_id,
                            source_path: outcome.source_path.clone(),
                            source_sheet_name: matched,
                        });
                    }
                }
            }
            if !specs.is_empty() {
                self.pending_repair_specs = Some((db_path, specs));
                return;
            }
        }

        // Case 3: Multi-sheet replacement file with no name match -> pop up sheet picker modal
        self.pending_sheet_picker = Some(ReplaceSheetPickerState {
            target_sheet_id: outcome.target_sheet_id,
            target_workbook_name: outcome.target_workbook_name,
            target_sheet_name: outcome.target_sheet_name,
            source_path: outcome.source_path,
            available_sheets: outcome.sheet_names,
            selected_sheet_idx: 0,
        });
    }

    fn render_replace_sheet_picker_modal(
        &mut self,
        ctx: &egui::Context,
        action: &mut ImportAction,
    ) {
        let Some(mut picker) = self.pending_sheet_picker.take() else {
            return;
        };
        let mut keep_open = true;
        let mut confirmed = false;

        egui::Window::new("Select Replacement Worksheet")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_min_width(360.0);
                ui.label(format!(
                    "Replacing failed sheet: {} :: {}",
                    picker.target_workbook_name, picker.target_sheet_name
                ));
                ui.label(
                    RichText::new(format!("From file: {}", picker.source_path.display()))
                        .color(TEXT_MUTED)
                        .size(11.5),
                );
                ui.add_space(6.0);
                ui.strong("Choose worksheet in replacement file:");
                for (idx, name) in picker.available_sheets.iter().enumerate() {
                    ui.radio_value(&mut picker.selected_sheet_idx, idx, name);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add(theme::primary_button("Replace Sheet")).clicked() {
                        confirmed = true;
                        keep_open = false;
                    }
                    if ui.button("Cancel").clicked() {
                        keep_open = false;
                    }
                });
            });

        if confirmed {
            if let Some(chosen) = picker
                .available_sheets
                .get(picker.selected_sheet_idx)
                .cloned()
            {
                if let Some(rep) = self.report.clone() {
                    let db_path = self.active_repair_db_path(&rep);
                    let spec = SheetRepairSpec {
                        sheet_id: picker.target_sheet_id,
                        source_path: picker.source_path,
                        source_sheet_name: chosen,
                    };
                    self.start_repair(ctx.clone(), db_path, vec![spec], action);
                }
            }
        } else if keep_open {
            self.pending_sheet_picker = Some(picker);
        }
    }

    fn start_repair(
        &mut self,
        ctx: egui::Context,
        db_path: PathBuf,
        repairs: Vec<SheetRepairSpec>,
        action: &mut ImportAction,
    ) {
        self.is_running = true;
        self.last_error = None;
        self.progress = None;
        self.cancel_flag.store(false, Ordering::Relaxed);
        self.status_text = format!(
            "Repairing {} failed sheet(s) in {}...",
            repairs.len(),
            db_path.display()
        );

        let (ack_tx, ack_rx) = mpsc::channel::<()>();
        *action = ImportAction::PrepareRepairDb(ack_tx);

        let (prog_tx, prog_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        self.progress_rx = Some(prog_rx);
        self.ingest_rx = Some(done_rx);

        let cancel = Arc::clone(&self.cancel_flag);
        let perf = self.perf.clone();
        thread::spawn(move || {
            let _ = ack_rx.recv_timeout(std::time::Duration::from_secs(5));
            let ctx_p = ctx.clone();
            let cfg = RepairConfig {
                db_path,
                repairs,
                perf,
            };
            let res = repair_sheets_in_db(cfg, cancel, move |snap| {
                let _ = prog_tx.send(snap);
                ctx_p.request_repaint();
            })
            .map_err(|e| format!("{e:#}"));
            let _ = done_tx.send(res);
            ctx.request_repaint();
        });
    }

    fn start_scan(&mut self, ctx: egui::Context) {
        self.is_scanning = true;
        self.last_error = None;
        self.cancel_flag.store(false, Ordering::Relaxed);
        self.status_text = "Scanning workbooks and worksheet structures...".to_string();

        let dir = PathBuf::from(self.input_dir.trim());
        let workers = self.perf.max_workers;
        let cancel = Arc::clone(&self.cancel_flag);
        let (tx, rx) = mpsc::channel();
        self.scan_rx = Some(rx);

        thread::spawn(move || {
            let tx_p = tx.clone();
            let ctx_p = ctx.clone();
            let res = scan_folder_structures(
                &dir,
                DEFAULT_PREVIEW_ROWS,
                workers,
                &cancel,
                move |done, total, wb| {
                    let _ = tx_p.send(ScanMsg::Progress {
                        done,
                        total,
                        workbook: wb.to_string(),
                    });
                    ctx_p.request_repaint();
                },
            )
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(ScanMsg::Done(res));
            ctx.request_repaint();
        });
    }

    fn save_optional_profile(&mut self) {
        let Some(scan) = &self.scan_result else {
            return;
        };
        let name = if self.profile_name_input.trim().is_empty() {
            "optional_gl_roles".to_string()
        } else {
            self.profile_name_input.trim().to_string()
        };
        let prof = build_profile_from_scan(name.clone(), scan.scan_rows, scan);
        match save_profile(&self.profiles_dir, &prof) {
            Ok(p) => {
                self.profiles = load_profiles(&self.profiles_dir);
                self.selected_profile_idx =
                    self.profiles.iter().position(|pr| pr.profile_name == name);
                self.status_text = format!("Saved optional GL role profile to {}", p.display());
            }
            Err(e) => self.last_error = Some(format!("{e:#}")),
        }
    }

    fn start_ingest(&mut self, ctx: egui::Context) {
        self.is_running = true;
        self.last_error = None;
        self.report = None;
        self.progress = None;
        self.cancel_flag.store(false, Ordering::Relaxed);
        self.status_text = "Starting lossless import...".to_string();

        let output_path = PathBuf::from(self.output_path.trim());
        let shard_dir = if self.output_format == OutputFormat::ShardedParquet
            && !self.sharded_parquet_dir.trim().is_empty()
        {
            Some(PathBuf::from(self.sharded_parquet_dir.trim()))
        } else {
            None
        };
        let sheet_plans = self.scan_result.as_ref().map(|s| s.sheets.clone());

        let config = IngestConfig {
            input_dir: PathBuf::from(self.input_dir.trim()),
            output_path,
            output_format: self.output_format,
            sharded_parquet_dir: shard_dir,
            resume_from_checkpoints: self.resume_from_checkpoints,
            sheet_plans,
            perf: self.perf.clone(),
        };

        let (prog_tx, prog_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        self.progress_rx = Some(prog_rx);
        self.ingest_rx = Some(done_rx);

        let cancel = Arc::clone(&self.cancel_flag);
        thread::spawn(move || {
            let ctx_p = ctx.clone();
            let res = run_lossless_ingest(config, cancel, move |snap| {
                let _ = prog_tx.send(snap);
                ctx_p.request_repaint();
            })
            .map_err(|e| format!("{e:#}"));
            let _ = done_tx.send(res);
            ctx.request_repaint();
        });
    }
}

fn tab_pill(ui: &mut egui::Ui, current: &mut ImportPanelTab, target: ImportPanelTab, label: &str) {
    let active = *current == target;
    let fill = if active { ACCENT } else { BG_ELEVATED };
    let text_col = if active { Color32::WHITE } else { TEXT_PRIMARY };
    let btn = egui::Button::new(RichText::new(label).color(text_col).size(12.0).strong())
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, if active { ACCENT } else { BORDER }));
    if ui.add(btn).clicked() {
        *current = target;
    }
}

fn audit_filter_pill(
    ui: &mut egui::Ui,
    current: &mut AuditStatusFilter,
    target: AuditStatusFilter,
    label: &str,
    accent_col: Color32,
) {
    let active = *current == target;
    let fill = if active {
        accent_col.gamma_multiply(0.24)
    } else {
        BG_ELEVATED
    };
    let text_col = if active { accent_col } else { TEXT_PRIMARY };
    let border_col = if active { accent_col } else { BORDER };
    let btn = egui::Button::new(RichText::new(label).color(text_col).size(11.5).strong())
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border_col));
    if ui.add(btn).clicked() {
        *current = target;
    }
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let single_line = s.replace(['\r', '\n'], " ");
    let count = single_line.chars().count();
    if count <= max_chars {
        single_line
    } else {
        let mut out: String = single_line
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        out.push('…');
        out
    }
}

fn reveal_in_explorer(path: &Path) {
    if let Ok(abs) = std::fs::canonicalize(path) {
        let s = abs.to_string_lossy();
        let cleaned = s.strip_prefix(r"\\?\").unwrap_or(&s);
        #[cfg(windows)]
        let _ = std::process::Command::new("explorer.exe")
            .arg(format!("/select,{cleaned}"))
            .spawn();
        #[cfg(target_os = "linux")]
        if let Some(dir) = Path::new(cleaned).parent() {
            let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
        }
    }
}

// Keep unused constant imported cleanly if needed later
#[allow(dead_code)]
const _ROW_STRIPE_REF: Color32 = BG_ROW_STRIPE;
