use eframe::egui::{self, Color32, RichText, Stroke};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use crate::header_mapper::{
    apply_profile, auto_match_profile, build_ingestion_plans, build_profile_from_scan,
    default_profiles_dir, load_profiles, missing_core_fields_by_sheet, save_profile,
    scan_folder_headers, set_manual_mapping, HeaderScanResult, MappingProfile, MappingSource,
    DEFAULT_SCAN_ROWS,
};
use crate::ingest::{
    format_file_size, run_ingest, CleaningReport, IngestConfig, IngestProgress, OutputFormat,
};
use crate::sample_gen::generate_sample_dataset;
use crate::schema::{format_count, CanonicalCol};
use crate::theme::{
    self, ACCENT, BG_ELEVATED, BORDER, DANGER, SUCCESS, TEXT_MUTED, TEXT_PRIMARY, WARNING,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    Simple,
    Advanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimpleOutputFormat {
    DuckDb,
    Parquet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdvancedPanelView {
    Preview,
    Report,
    Split,
}

pub struct ImportTabState {
    pub mode: ImportMode,
    pub simple_format: SimpleOutputFormat,
    pub advanced_view: AdvancedPanelView,

    pub input_dir: String,
    pub output_path: String,
    pub use_sharded_parquet: bool,
    pub sharded_parquet_dir: String,
    pub incremental_skip_unchanged: bool,

    pub last_saved_path: Option<PathBuf>,
    pub last_saved_bytes: u64,

    pub profiles_dir: PathBuf,
    pub profiles: Vec<MappingProfile>,
    pub selected_profile_idx: Option<usize>,
    pub profile_name_input: String,
    pub scan_result: Option<HeaderScanResult>,
    pub selected_sheet_filter: Option<usize>,

    pub is_running: bool,
    pub status_text: String,
    pub total_files: usize,
    pub sheets_done: usize,
    pub rows_so_far: u64,
    pub last_error: Option<String>,
    pub report: Option<CleaningReport>,

    progress_rx: Option<Receiver<IngestProgress>>,
}

impl Default for ImportTabState {
    fn default() -> Self {
        let profiles_dir = default_profiles_dir();
        let profiles = load_profiles(&profiles_dir);
        Self {
            mode: ImportMode::Simple,
            simple_format: SimpleOutputFormat::DuckDb,
            advanced_view: AdvancedPanelView::Split,
            input_dir: "./gl_test_xlsx".to_string(),
            output_path: "./gl_unified.duckdb".to_string(),
            use_sharded_parquet: false,
            sharded_parquet_dir: "./gl_parquet_shards".to_string(),
            incremental_skip_unchanged: true,
            last_saved_path: None,
            last_saved_bytes: 0,
            profiles_dir,
            profiles,
            selected_profile_idx: None,
            profile_name_input: "default_gl_profile".to_string(),
            scan_result: None,
            selected_sheet_filter: None,
            is_running: false,
            status_text: "Select an .xlsx folder and click Clean & Import.".to_string(),
            total_files: 0,
            sheets_done: 0,
            rows_so_far: 0,
            last_error: None,
            report: None,
            progress_rx: None,
        }
    }
}

pub enum ImportAction {
    None,
    PrepareWriteDb,
    LoadDbAndNotify(PathBuf),
    SwitchToGrid,
}

impl ImportTabState {
    pub fn poll_progress(&mut self) -> ImportAction {
        let mut finished_db: Option<PathBuf> = None;
        let mut disconnect = false;

        if let Some(rx) = &self.progress_rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    IngestProgress::Started { total_files } => {
                        self.total_files = total_files;
                        self.sheets_done = 0;
                        self.rows_so_far = 0;
                        self.status_text =
                            format!("Cleaning {total_files} .xlsx workbook(s) in parallel...");
                    }
                    IngestProgress::SheetDone {
                        file,
                        sheet,
                        rows_so_far,
                        sheets_done,
                    } => {
                        self.sheets_done = sheets_done;
                        self.rows_so_far = rows_so_far;
                        self.status_text = format!(
                            "Processed {sheets_done} sheet(s) ({} rows) — last: {file} :: {sheet}",
                            format_count(rows_so_far as i64)
                        );
                    }
                    IngestProgress::WritingOutput => {
                        self.status_text =
                            "Finalizing and saving output file to device...".to_string();
                    }
                    IngestProgress::Finished(report) => {
                        let out_path = report.output_path.clone();
                        self.last_saved_path = Some(out_path.clone());
                        self.last_saved_bytes = report.output_bytes;
                        self.status_text = format!(
                            "Saved to device ({}): {} rows across {} sheet(s) in {:.2}s.",
                            format_file_size(report.output_bytes),
                            format_count(report.total_rows as i64),
                            report.sheets_processed,
                            report.elapsed_secs
                        );
                        self.report = Some(report);
                        self.is_running = false;
                        disconnect = true;
                        finished_db = Some(out_path);
                    }
                    IngestProgress::Failed(err) => {
                        self.last_error = Some(err.clone());
                        self.status_text = format!("Import failed: {err}");
                        self.is_running = false;
                        disconnect = true;
                    }
                }
            }
        }

        if disconnect {
            self.progress_rx = None;
        }

        if let Some(db) = finished_db {
            ImportAction::LoadDbAndNotify(db)
        } else {
            ImportAction::None
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> ImportAction {
        let mut action = ImportAction::None;

        self.render_mode_and_config(ui, ctx, &mut action);

        if let Some(err) = &self.last_error {
            ui.add_space(6.0);
            ui.colored_label(DANGER, format!("Error: {err}"));
        }

        ui.add_space(8.0);

        match self.mode {
            ImportMode::Simple => {
                let avail_h = ui.available_height().max(180.0);
                theme::card_frame().show(ui, |ui| {
                    ui.set_min_height(avail_h);
                    self.render_report_panel(ui, ctx, "simple_audit_table", avail_h - 90.0);
                });
            }
            ImportMode::Advanced => {
                self.render_advanced_body(ui, ctx);
            }
        }

        action
    }

    fn render_mode_and_config(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        action: &mut ImportAction,
    ) {
        theme::card_frame().show(ui, |ui| {
            // Mode Switcher row
            ui.horizontal(|ui| {
                ui.label(RichText::new("Workflow Mode:").color(TEXT_MUTED).size(12.0));
                mode_pill(ui, &mut self.mode, ImportMode::Simple, "Simple (1-Click)");
                mode_pill(
                    ui,
                    &mut self.mode,
                    ImportMode::Advanced,
                    "Advanced (Mapping & Shards)",
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.render_save_status_badge(ui);
                });
            });

            ui.separator();

            egui::Grid::new("import_config_grid")
                .num_columns(4)
                .spacing([10.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Input .xlsx Folder:");
                    ui.add_sized(
                        [360.0, 22.0],
                        egui::TextEdit::singleline(&mut self.input_dir),
                    );
                    ui.horizontal(|ui| {
                        if ui.button("Browse...").clicked() && !self.is_running {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.input_dir = dir.display().to_string();
                            }
                        }
                        if ui
                            .button("Generate Sample")
                            .on_hover_text("Create messy sample GL .xlsx files in input folder")
                            .clicked()
                            && !self.is_running
                        {
                            let target = PathBuf::from(self.input_dir.trim());
                            match generate_sample_dataset(&target, 250) {
                                Ok(()) => {
                                    self.last_error = None;
                                    self.status_text = format!(
                                        "Generated sample messy .xlsx files in {}",
                                        target.display()
                                    );
                                }
                                Err(e) => self.last_error = Some(format!("{e:#}")),
                            }
                        }
                    });
                    if self.mode == ImportMode::Advanced {
                        ui.horizontal(|ui| {
                            ui.label("Profile:");
                            let current_label = self
                                .selected_profile_idx
                                .and_then(|i| self.profiles.get(i))
                                .map(|p| p.profile_name.as_str())
                                .unwrap_or("Auto (Built-in)");
                            let mut changed_profile = None;
                            egui::ComboBox::from_id_salt("profile_selector")
                                .selected_text(current_label)
                                .width(150.0)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_label(
                                            self.selected_profile_idx.is_none(),
                                            "Auto (Built-in)",
                                        )
                                        .clicked()
                                    {
                                        changed_profile = Some(None);
                                    }
                                    for (idx, p) in self.profiles.iter().enumerate() {
                                        if ui
                                            .selectable_label(
                                                self.selected_profile_idx == Some(idx),
                                                &p.profile_name,
                                            )
                                            .clicked()
                                        {
                                            changed_profile = Some(Some(idx));
                                        }
                                    }
                                });
                            if let Some(new_sel) = changed_profile {
                                self.selected_profile_idx = new_sel;
                                if let Some(scan) = &mut self.scan_result {
                                    let prof = new_sel.and_then(|i| self.profiles.get(i));
                                    apply_profile(scan, prof);
                                }
                            }
                            if ui.button("Reload").clicked() {
                                self.profiles = load_profiles(&self.profiles_dir);
                            }
                        });
                    } else {
                        ui.label("");
                    }
                    ui.end_row();

                    ui.label("Output Format:");
                    ui.horizontal(|ui| {
                        let prev_fmt = self.simple_format;
                        if ui
                            .selectable_label(
                                self.simple_format == SimpleOutputFormat::DuckDb,
                                "DuckDB (.duckdb) [Default]",
                            )
                            .clicked()
                            && !self.is_running
                        {
                            self.simple_format = SimpleOutputFormat::DuckDb;
                        }
                        if ui
                            .selectable_label(
                                self.simple_format == SimpleOutputFormat::Parquet,
                                "Parquet (.parquet)",
                            )
                            .clicked()
                            && !self.is_running
                        {
                            self.simple_format = SimpleOutputFormat::Parquet;
                            if self.mode == ImportMode::Simple {
                                self.use_sharded_parquet = false;
                            }
                        }
                        if self.simple_format != prev_fmt {
                            self.sync_output_extension();
                        }
                    });
                    ui.label("");
                    if self.mode == ImportMode::Advanced {
                        ui.horizontal(|ui| {
                            ui.label("Save Profile:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.profile_name_input)
                                    .desired_width(115.0),
                            );
                            if ui
                                .add_enabled(self.scan_result.is_some(), egui::Button::new("Save"))
                                .clicked()
                            {
                                self.save_current_profile();
                            }
                        });
                    } else {
                        ui.label("");
                    }
                    ui.end_row();

                    ui.label("Output File:");
                    ui.add_sized(
                        [360.0, 22.0],
                        egui::TextEdit::singleline(&mut self.output_path),
                    );
                    if ui.button("Save As...").clicked() && !self.is_running {
                        let (filter_name, ext, default_name) = match self.effective_output_format() {
                            OutputFormat::SingleParquet => {
                                ("Parquet File", "parquet", "gl_unified.parquet")
                            }
                            OutputFormat::DuckDb | OutputFormat::ShardedParquet => {
                                ("DuckDB Database", "duckdb", "gl_unified.duckdb")
                            }
                        };
                        if let Some(file) = rfd::FileDialog::new()
                            .add_filter(filter_name, &[ext])
                            .set_file_name(default_name)
                            .save_file()
                        {
                            self.output_path = file.display().to_string();
                            self.last_saved_path = None;
                        }
                    }
                    ui.label("");
                    ui.end_row();

                    if self.mode == ImportMode::Advanced {
                        ui.checkbox(&mut self.use_sharded_parquet, "Sharded Parquet:");
                        ui.add_enabled(
                            self.use_sharded_parquet,
                            egui::TextEdit::singleline(&mut self.sharded_parquet_dir)
                                .desired_width(360.0),
                        );
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    self.use_sharded_parquet && !self.is_running,
                                    egui::Button::new("Folder..."),
                                )
                                .clicked()
                            {
                                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                    self.sharded_parquet_dir = dir.display().to_string();
                                }
                            }
                            ui.add_enabled(
                                self.use_sharded_parquet,
                                egui::Checkbox::new(
                                    &mut self.incremental_skip_unchanged,
                                    "Skip unchanged",
                                ),
                            );
                        });
                        ui.label("");
                        ui.end_row();
                    }
                });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                match self.mode {
                    ImportMode::Simple => {
                        if ui
                            .add_enabled(
                                !self.is_running,
                                theme::primary_button("Clean & Import"),
                            )
                            .clicked()
                        {
                            *action = ImportAction::PrepareWriteDb;
                            self.start_ingest(ctx.clone(), false);
                        }
                    }
                    ImportMode::Advanced => {
                        if ui
                            .add_enabled(!self.is_running, egui::Button::new("1. Scan Headers"))
                            .clicked()
                        {
                            self.run_header_scan();
                        }
                        if ui
                            .add_enabled(
                                !self.is_running,
                                theme::primary_button("2. Run Clean & Import"),
                            )
                            .clicked()
                        {
                            *action = ImportAction::PrepareWriteDb;
                            self.start_ingest(ctx.clone(), true);
                        }
                    }
                }

                if self.report.is_some() && !self.is_running {
                    if ui.button("Open in Grid View ->").clicked() {
                        *action = ImportAction::SwitchToGrid;
                    }
                }

                if self.is_running {
                    ui.spinner();
                }
                ui.label(RichText::new(&self.status_text).color(TEXT_MUTED));
            });
        });
    }

    fn render_save_status_badge(&self, ui: &mut egui::Ui) {
        let cur_path = PathBuf::from(self.output_path.trim());
        if self.is_running {
            theme::pill_badge(ui, "Saving...", ACCENT.gamma_multiply(0.22), ACCENT);
            return;
        }

        let matches_saved = self
            .last_saved_path
            .as_ref()
            .is_some_and(|p| p == &cur_path && cur_path.is_file());

        if matches_saved {
            if ui.small_button("Open Folder").clicked() {
                reveal_in_explorer(&cur_path);
            }
            let size = std::fs::metadata(&cur_path)
                .map(|m| m.len())
                .unwrap_or(self.last_saved_bytes);
            theme::pill_badge(
                ui,
                &format!("Saved to device ({})", format_file_size(size)),
                SUCCESS.gamma_multiply(0.18),
                SUCCESS,
            );
        } else if cur_path.is_file() {
            if ui.small_button("Open Folder").clicked() {
                reveal_in_explorer(&cur_path);
            }
            let size = std::fs::metadata(&cur_path).map(|m| m.len()).unwrap_or(0);
            theme::pill_badge(
                ui,
                &format!("On disk ({})", format_file_size(size)),
                SUCCESS.gamma_multiply(0.12),
                SUCCESS,
            );
        } else {
            theme::pill_badge(
                ui,
                "Not saved yet",
                WARNING.gamma_multiply(0.15),
                WARNING,
            );
        }
    }

    fn render_advanced_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("View:").color(TEXT_MUTED).size(12.0));
            view_pill(
                ui,
                &mut self.advanced_view,
                AdvancedPanelView::Preview,
                "Header Mapping Preview",
            );
            view_pill(
                ui,
                &mut self.advanced_view,
                AdvancedPanelView::Report,
                "Cleaning & Audit Report",
            );
            view_pill(
                ui,
                &mut self.advanced_view,
                AdvancedPanelView::Split,
                "Split View",
            );
        });
        ui.add_space(4.0);

        let avail_h = ui.available_height().max(220.0);
        match self.advanced_view {
            AdvancedPanelView::Preview => {
                theme::card_frame().show(ui, |ui| {
                    ui.set_min_height(avail_h);
                    self.render_header_preview_panel(ui, (avail_h - 110.0).max(120.0));
                });
            }
            AdvancedPanelView::Report => {
                theme::card_frame().show(ui, |ui| {
                    ui.set_min_height(avail_h);
                    self.render_report_panel(ui, ctx, "adv_audit_table", (avail_h - 110.0).max(120.0));
                });
            }
            AdvancedPanelView::Split => {
                let top_h = ((avail_h - 10.0) * 0.52).max(180.0);
                let bot_h = (avail_h - top_h - 10.0).max(160.0);
                ui.push_id("adv_split_top", |ui| {
                    theme::card_frame().show(ui, |ui| {
                        ui.set_min_height(top_h);
                        ui.set_max_height(top_h);
                        self.render_header_preview_panel(ui, (top_h - 95.0).max(90.0));
                    });
                });
                ui.add_space(8.0);
                ui.push_id("adv_split_bottom", |ui| {
                    theme::card_frame().show(ui, |ui| {
                        ui.set_min_height(bot_h);
                        ui.set_max_height(bot_h);
                        self.render_report_panel(
                            ui,
                            ctx,
                            "adv_audit_table",
                            (bot_h - 95.0).max(80.0),
                        );
                    });
                });
            }
        }
    }

    fn render_header_preview_panel(&mut self, ui: &mut egui::Ui, max_table_h: f32) {
        ui.horizontal(|ui| {
            ui.strong("Header Mapping Preview");
            if let Some(scan) = &self.scan_result {
                ui.label(
                    RichText::new(format!(
                        "({} sheet(s) in {})",
                        scan.sheets.len(),
                        scan.input_dir.display()
                    ))
                    .color(TEXT_MUTED)
                    .size(12.0),
                );
                ui.separator();
                ui.label("Sheet:");
                let sel_label = self
                    .selected_sheet_filter
                    .and_then(|i| scan.sheets.get(i))
                    .map(|s| format!("{} :: {}", s.source_file, s.sheet_name))
                    .unwrap_or_else(|| "All Sheets".to_string());
                egui::ComboBox::from_id_salt("sheet_filter_preview")
                    .selected_text(sel_label)
                    .width(250.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(self.selected_sheet_filter.is_none(), "All Sheets")
                            .clicked()
                        {
                            self.selected_sheet_filter = None;
                        }
                        for (idx, s) in scan.sheets.iter().enumerate() {
                            let lbl = format!("{} :: {}", s.source_file, s.sheet_name);
                            if ui
                                .selectable_label(self.selected_sheet_filter == Some(idx), lbl)
                                .clicked()
                            {
                                self.selected_sheet_filter = Some(idx);
                            }
                        }
                    });
            }
        });

        let Some(scan) = &mut self.scan_result else {
            ui.add_space(12.0);
            ui.label(
                RichText::new(
                    "Click '1. Scan Headers' to inspect detected headers, sample cell values, and override target mappings before importing.",
                )
                .color(TEXT_MUTED),
            );
            return;
        };

        let missing = missing_core_fields_by_sheet(scan);
        if !missing.is_empty() {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(WARNING.gamma_multiply(0.14))
                .stroke(Stroke::new(1.0_f32, WARNING.gamma_multiply(0.5)))
                .corner_radius(egui::CornerRadius::same(4))
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    let summary = missing
                        .iter()
                        .map(|(sheet, cols)| {
                            let names: Vec<&str> = cols.iter().map(|c| c.sql_name()).collect();
                            format!("{sheet} missing [{}]", names.join(", "))
                        })
                        .collect::<Vec<_>>()
                        .join("  |  ");
                    ui.label(
                        RichText::new(format!("Core GL field warning: {summary}"))
                            .color(WARNING)
                            .size(12.0),
                    );
                });
        }

        ui.add_space(6.0);

        let mut row_refs: Vec<(usize, usize)> = Vec::new();
        for (s_idx, sheet) in scan.sheets.iter().enumerate() {
            if self
                .selected_sheet_filter
                .is_some_and(|filter_idx| filter_idx != s_idx)
            {
                continue;
            }
            for c_idx in 0..sheet.columns.len() {
                row_refs.push((s_idx, c_idx));
            }
        }

        let mut pending_override: Option<(usize, usize, Option<CanonicalCol>)> = None;

        // Horizontal-only ScrollArea + distinct TableBuilder id_salt prevents scroll-coupling.
        egui::ScrollArea::horizontal()
            .id_salt("preview_hscroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                use egui_extras::{Column, TableBuilder};
                TableBuilder::new(ui)
                    .id_salt("adv_header_preview_table")
                    .max_scroll_height(max_table_h)
                    .striped(true)
                    .resizable(true)
                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                    .column(Column::initial(220.0).resizable(true).clip(true))
                    .column(Column::initial(165.0).resizable(true).clip(true))
                    .column(Column::initial(260.0).resizable(true).clip(true))
                    .column(Column::initial(175.0).resizable(true))
                    .column(Column::initial(95.0))
                    .header(24.0, |mut h| {
                        for title in [
                            "Sheet / Col",
                            "Source Header",
                            "Sample Values",
                            "Mapped Target",
                            "Status",
                        ] {
                            h.col(|ui| {
                                ui.strong(title);
                            });
                        }
                    })
                    .body(|body| {
                        body.rows(24.0, row_refs.len(), |mut row| {
                            let (s_idx, col_vec_idx) = row_refs[row.index()];
                            let sheet = &scan.sheets[s_idx];
                            let col = &sheet.columns[col_vec_idx];

                            row.col(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} :: {} [C{}]",
                                        sheet.source_file,
                                        sheet.sheet_name,
                                        col.col_idx + 1
                                    ))
                                    .color(TEXT_MUTED)
                                    .size(12.0),
                                );
                            });
                            row.col(|ui| {
                                ui.label(RichText::new(&col.raw_header).strong());
                            });
                            row.col(|ui| {
                                let sample = if col.sample_values.is_empty() {
                                    "—".to_string()
                                } else {
                                    col.sample_values.join(" | ")
                                };
                                ui.label(
                                    RichText::new(sample)
                                        .color(TEXT_MUTED)
                                        .monospace()
                                        .size(11.5),
                                );
                            });
                            row.col(|ui| {
                                let target_label = col
                                    .mapped_target
                                    .map(|c| c.sql_name())
                                    .unwrap_or("-- Ignore / Unmapped --");
                                egui::ComboBox::from_id_salt(("map_dd", s_idx, col.col_idx))
                                    .selected_text(target_label)
                                    .width(160.0)
                                    .show_ui(ui, |ui| {
                                        if ui
                                            .selectable_label(
                                                col.mapped_target.is_none(),
                                                "-- Ignore / Unmapped --",
                                            )
                                            .clicked()
                                        {
                                            pending_override = Some((s_idx, col.col_idx, None));
                                        }
                                        for &cand in &CanonicalCol::ALL {
                                            if ui
                                                .selectable_label(
                                                    col.mapped_target == Some(cand),
                                                    cand.sql_name(),
                                                )
                                                .clicked()
                                            {
                                                pending_override =
                                                    Some((s_idx, col.col_idx, Some(cand)));
                                            }
                                        }
                                    });
                            });
                            row.col(|ui| {
                                let (bg, fg) = match col.source {
                                    MappingSource::Auto => (ACCENT.gamma_multiply(0.18), ACCENT),
                                    MappingSource::Profile => {
                                        (SUCCESS.gamma_multiply(0.18), SUCCESS)
                                    }
                                    MappingSource::Manual => (
                                        Color32::from_rgb(0x63, 0x66, 0xF1).gamma_multiply(0.22),
                                        Color32::from_rgb(0xA5, 0xB4, 0xFC),
                                    ),
                                    MappingSource::Unmapped => {
                                        (WARNING.gamma_multiply(0.18), WARNING)
                                    }
                                };
                                theme::pill_badge(ui, col.source.label(), bg, fg);
                            });
                        });
                    });
            });

        if let Some((s_idx, col_idx, target)) = pending_override {
            if let Some(sheet) = scan.sheets.get_mut(s_idx) {
                set_manual_mapping(sheet, col_idx, target);
            }
        }
    }

    fn render_report_panel(
        &self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        table_salt: &str,
        max_table_h: f32,
    ) {
        if let Some(report) = &self.report {
            ui.horizontal(|ui| {
                ui.strong("Cleaning & Audit Report");
                if ui.button("Copy Report").clicked() {
                    ctx.copy_text(report.to_plain_text());
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                theme::kpi_card(ui, "Files", &report.files_scanned.to_string(), TEXT_PRIMARY);
                theme::kpi_card(ui, "Sheets", &report.sheets_processed.to_string(), TEXT_PRIMARY);
                theme::kpi_card(
                    ui,
                    "Rows Ingested",
                    &format_count(report.total_rows as i64),
                    SUCCESS,
                );
                theme::kpi_card(
                    ui,
                    "Dirty Cells",
                    &format_count(report.total_dirty_cells as i64),
                    if report.total_dirty_cells > 0 {
                        WARNING
                    } else {
                        TEXT_PRIMARY
                    },
                );
                theme::kpi_card(
                    ui,
                    "Output Size",
                    &format_file_size(report.output_bytes),
                    ACCENT,
                );
                theme::kpi_card(
                    ui,
                    "Elapsed",
                    &format!("{:.2}s", report.elapsed_secs),
                    TEXT_PRIMARY,
                );
            });

            if !report.variance_notes.is_empty() {
                ui.add_space(4.0);
                egui::Frame::new()
                    .fill(WARNING.gamma_multiply(0.12))
                    .stroke(Stroke::new(1.0_f32, WARNING.gamma_multiply(0.45)))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        for note in &report.variance_notes {
                            ui.label(
                                RichText::new(format!("• {note}"))
                                    .color(WARNING)
                                    .size(12.0),
                            );
                        }
                    });
            }

            ui.add_space(4.0);
            egui::ScrollArea::horizontal()
                .id_salt((table_salt, "hscroll"))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    use egui_extras::{Column, TableBuilder};
                    TableBuilder::new(ui)
                        .id_salt(table_salt)
                        .max_scroll_height(max_table_h)
                        .striped(true)
                        .resizable(true)
                        .column(Column::initial(155.0).resizable(true))
                        .column(Column::initial(115.0).resizable(true))
                        .column(Column::initial(65.0))
                        .column(Column::initial(95.0))
                        .column(Column::initial(85.0))
                        .column(Column::initial(110.0))
                        .column(Column::remainder().at_least(200.0))
                        .header(22.0, |mut h| {
                            for title in [
                                "Source File",
                                "Sheet",
                                "Hdr Row",
                                "Ingested",
                                "Blanks",
                                "Dirty (N/D/E)",
                                "Unmapped / Status",
                            ] {
                                h.col(|ui| {
                                    ui.strong(title);
                                });
                            }
                        })
                        .body(|body| {
                            body.rows(20.0, report.sheets.len(), |mut row| {
                                let s = &report.sheets[row.index()];
                                row.col(|ui| {
                                    ui.label(&s.source_file);
                                });
                                row.col(|ui| {
                                    ui.label(&s.sheet_name);
                                });
                                row.col(|ui| {
                                    ui.label(s.header_row_1based.to_string());
                                });
                                row.col(|ui| {
                                    ui.label(
                                        RichText::new(format_count(s.ingested_rows as i64))
                                            .monospace(),
                                    );
                                });
                                row.col(|ui| {
                                    ui.label(
                                        RichText::new(format_count(s.skipped_blank_rows as i64))
                                            .monospace(),
                                    );
                                });
                                row.col(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "{}/{}/{}",
                                            s.dirty_numeric_cells,
                                            s.dirty_date_cells,
                                            s.dirty_error_cells
                                        ))
                                        .monospace(),
                                    );
                                });
                                row.col(|ui| {
                                    if let Some(err) = &s.error {
                                        ui.colored_label(DANGER, err);
                                    } else if s.reused_cached_shard {
                                        ui.colored_label(ACCENT, "Reused cached Parquet shard");
                                    } else if s.unmapped_headers.is_empty() {
                                        ui.label(RichText::new("—").color(TEXT_MUTED));
                                    } else {
                                        ui.label(s.unmapped_headers.join(", "));
                                    }
                                });
                            });
                        });
                });
        } else {
            ui.horizontal(|ui| {
                ui.strong("Live Progress & Audit Log");
                ui.add_space(12.0);
                if self.is_running {
                    ui.spinner();
                }
                ui.label(RichText::new(&self.status_text).color(TEXT_MUTED));
            });
        }
    }

    fn effective_output_format(&self) -> OutputFormat {
        if self.mode == ImportMode::Advanced && self.use_sharded_parquet {
            OutputFormat::ShardedParquet
        } else if self.simple_format == SimpleOutputFormat::Parquet {
            OutputFormat::SingleParquet
        } else {
            OutputFormat::DuckDb
        }
    }

    fn sync_output_extension(&mut self) {
        let desired_ext = match self.effective_output_format() {
            OutputFormat::SingleParquet => "parquet",
            OutputFormat::DuckDb | OutputFormat::ShardedParquet => "duckdb",
        };
        let mut p = PathBuf::from(self.output_path.trim());
        p.set_extension(desired_ext);
        self.output_path = p.display().to_string();
        self.last_saved_path = None;
    }

    fn run_header_scan(&mut self) {
        self.last_error = None;
        self.selected_sheet_filter = None;
        let dir = PathBuf::from(self.input_dir.trim());
        match scan_folder_headers(&dir, DEFAULT_SCAN_ROWS) {
            Ok(mut scan) => {
                self.profiles = load_profiles(&self.profiles_dir);
                if let Some(idx) = self.selected_profile_idx {
                    if let Some(p) = self.profiles.get(idx) {
                        apply_profile(&mut scan, Some(p));
                    }
                } else if let Some(matched) = auto_match_profile(&self.profiles, &scan) {
                    let matched_name = matched.profile_name.clone();
                    self.selected_profile_idx = self
                        .profiles
                        .iter()
                        .position(|p| p.profile_name == matched_name);
                    apply_profile(&mut scan, Some(matched));
                }
                self.status_text = format!(
                    "Header scan complete: {} sheet(s) ready for review.",
                    scan.sheets.len()
                );
                self.scan_result = Some(scan);
            }
            Err(e) => {
                self.last_error = Some(format!("{e:#}"));
            }
        }
    }

    fn save_current_profile(&mut self) {
        let Some(scan) = &self.scan_result else {
            return;
        };
        let name = if self.profile_name_input.trim().is_empty() {
            "custom_profile".to_string()
        } else {
            self.profile_name_input.trim().to_string()
        };
        let profile = build_profile_from_scan(name.clone(), scan.scan_rows, scan);
        match save_profile(&self.profiles_dir, &profile) {
            Ok(path) => {
                self.profiles = load_profiles(&self.profiles_dir);
                self.selected_profile_idx = self
                    .profiles
                    .iter()
                    .position(|p| p.profile_name == name);
                self.last_error = None;
                self.status_text = format!("Saved mapping profile to {}", path.display());
            }
            Err(e) => {
                self.last_error = Some(format!("{e:#}"));
            }
        }
    }

    fn start_ingest(&mut self, ctx: egui::Context, use_scan_plans: bool) {
        self.is_running = true;
        self.last_error = None;
        self.report = None;
        self.status_text = "Starting ingestion...".to_string();

        let output_format = self.effective_output_format();
        let mapping_plans = if use_scan_plans {
            self.scan_result.as_ref().map(build_ingestion_plans)
        } else {
            None
        };
        let sharded_parquet_dir = if output_format == OutputFormat::ShardedParquet
            && !self.sharded_parquet_dir.trim().is_empty()
        {
            Some(PathBuf::from(self.sharded_parquet_dir.trim()))
        } else {
            None
        };

        let config = IngestConfig {
            input_dir: PathBuf::from(self.input_dir.trim()),
            output_path: PathBuf::from(self.output_path.trim()),
            output_format,
            sharded_parquet_dir,
            incremental_skip_unchanged: self.incremental_skip_unchanged,
            mapping_plans,
        };

        let (tx, rx) = mpsc::channel();
        self.progress_rx = Some(rx);

        thread::spawn(move || {
            let tx_prog = tx.clone();
            let ctx_prog = ctx.clone();
            let res = run_ingest(config, move |ev| {
                let _ = tx_prog.send(ev);
                ctx_prog.request_repaint();
            });
            match res {
                Ok(report) => {
                    println!("{}", report.to_plain_text());
                    let _ = tx.send(IngestProgress::Finished(report));
                }
                Err(err) => {
                    let _ = tx.send(IngestProgress::Failed(format!("{err:#}")));
                }
            }
            ctx.request_repaint();
        });
    }
}

fn mode_pill(ui: &mut egui::Ui, current: &mut ImportMode, target: ImportMode, label: &str) {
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

fn view_pill(
    ui: &mut egui::Ui,
    current: &mut AdvancedPanelView,
    target: AdvancedPanelView,
    label: &str,
) {
    let active = *current == target;
    let fill = if active {
        ACCENT.gamma_multiply(0.28)
    } else {
        BG_ELEVATED
    };
    let text_col = if active { ACCENT } else { TEXT_PRIMARY };
    let btn = egui::Button::new(RichText::new(label).color(text_col).size(11.5).strong())
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, if active { ACCENT } else { BORDER }));
    if ui.add(btn).clicked() {
        *current = target;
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
