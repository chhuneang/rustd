mod cleaner;
mod db;
mod grid_selection;
mod header_mapper;
mod ingest;
mod sample_gen;
mod schema;
mod theme;
mod ui;
mod worker;

use anyhow::{Context, Result};
use std::path::PathBuf;

use ui::app::RustdApp;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("--generate-sample") {
        let dir = args
            .get(2)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("./gl_test_xlsx"));
        let rows_per_sheet: usize = args
            .get(3)
            .and_then(|s| s.parse().ok())
            .unwrap_or(250);
        sample_gen::generate_sample_dataset(&dir, rows_per_sheet)
            .with_context(|| format!("generating sample dataset in {}", dir.display()))?;
        println!(
            "Generated sample GL .xlsx files in {} ({} rows/base sheet)",
            dir.display(),
            rows_per_sheet
        );
        return Ok(());
    }

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("rustd v2 — Fast GL Cleaner & Mini-Excel Grid")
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
