# Build Specification (v2): Rust Fast GL Cleaner & Virtualized Mini-Excel Grid App

## 1. Objective & Context

Upgrade the existing v1 Windows desktop application (`rustd`) in **Rust** for high-speed financial/audit General Ledger (GL) cleaning, unification, and mini-Excel grid analysis.

v1 already ingests ~5,000,000 rows in ~20 seconds with live progress and a non-blocking UI. **v2** scales the engine toward **100M+ rows**, introduces a **Header-Mapping Preview & Saved Profile** system to handle shifting GL columns across different client workbooks, and overhauls the **UI/UX** into a cohesive, mini-Excel workbench with true cell/range mouse selection and a live Excel-style bottom status bar.

---

## 2. Target Environment & Tech Stack

- **OS & Toolchain:** Windows (`x86_64`), `stable-x86_64-pc-windows-msvc`
- **GUI & Virtual Grid:** `eframe` / `egui` + `egui_extras` (`TableBuilder`)
- **Excel Parsing:** `calamine`
- **Parallelism:** `rayon`
- **Storage & Query Engine:** `duckdb` (`bundled`) + `parquet` (sharded Parquet output + DuckDB `read_parquet(...)` / unified view/table support)
- **Serialization & Utilities:** `serde` + `serde_json` (for saved header mapping profiles), `anyhow`, `chrono`, clipboard support (`egui` clipboard / `arboard`)

---

## 3. Core v2 Architecture & Engine Upgrades

### A. 100M+ Row Scalability & Sharded Parquet/DuckDB Pipeline

- **Batch / Sharded Parquet + Unified DuckDB Access:**
  - Support writing cleaned output into **sharded Parquet files** (e.g., per source workbook or batch chunk) and mounting/querying them seamlessly in DuckDB (`read_parquet(...)` or unified DuckDB table/view) so large datasets (100M+ rows) can be appended incrementally without re-parsing unchanged `.xlsx` files.
  - Retain fast transactional batch loading (`Appender` / batched Parquet writes) and live progress reporting per file/sheet.
- **Query Generation Guard & Debouncing (Zero Out-of-Order Flicker):**
  - Assign a monotonic `query_id: u64` to every filter, sort, or viewport slice request sent to the background DuckDB worker thread.
  - Debounce rapid text filter typing (~150ms) and discard any completed background query response whose `query_id` does not match the latest active `query_id` on the UI thread.
- **Number Display Precision (`.00` Display, Full Precision Copy/Export):**
  - Format displayed numeric amounts (`debit`, `credit`, `fx_rate`, KPI totals, and bottom-bar selection sums) to **2 decimal places (`.00`)** in the UI for clean readability.
  - Preserve **full unrounded numeric precision** when copying cells/ranges to the clipboard (`Ctrl+C`), clicking bottom-bar `Sum`, or exporting to `.csv` / `.xlsx`.

---

### B. Header-Mapping Preview & Saved Profile System (`src/header_mapper.rs`)

Because client GL workbooks frequently shift column positions or rename headers across files, sheets, or periods, v2 splits ingestion into a fast pre-flight header scan followed by full parallel cleaning:

1. **Fast Header-Only Pre-Scan (`Scan Headers`):**
   - Scan only the top ~20–25 rows of each sheet in the selected `.xlsx` folder using `calamine` (runs in milliseconds without reading millions of data rows).
   - Auto-detect the header row independently per sheet, extract sample values from the first 2–3 non-empty data rows below the header, and normalize raw header names (lowercase, trim, collapse spaces/underscores/punctuation).
2. **Interactive Mapping Preview & Override UI (Tab 1):**
   - Display a structured preview table showing:
     - `Source Header` (plus sheet/column position)
     - `Sample Values` (preview of actual cell data)
     - `Mapped Target` dropdown (`posting_date`, `journal_id`, `account_code`, `account_name`, `cost_center`, `currency`, `debit`, `credit`, `fx_rate`, `memo`, or `-- Ignore / Unmapped --`)
     - `Status Badge` (`Auto`, `Profile`, `Manual`, `Unmapped`)
   - Highlight missing core GL fields (e.g., `debit`, `credit`, `posting_date`) with a non-blocking warning banner so the user can fix mappings before starting a multi-million-row import.
3. **Saved JSON Mapping Profiles (`./mapping_profiles/*.json`):**
   - Support saving, loading, updating, and auto-matching JSON mapping profiles per client or ERP layout:
     - `profile_name`
     - `header_scan_rows` (default `25`)
     - `mappings` (alias lists per canonical field)
     - `explicit_overrides` (normalized raw header -> canonical target)
     - `ignored_headers` (list of headers to skip explicitly)
   - Once verified, pass the resolved `SheetMappingPlan` (detected header row index + column-index-to-`CanonicalField` map) directly to the parallel `rayon` cleaner so workers do not re-guess headers mid-ingestion.

---

## 4. v2 UI/UX Overhaul (Mini-Excel Workbench)

### A. Visual Theme & Layout Hierarchy

- **Color Palette & Surfaces:**
  - Deep dark slate/charcoal palette (`#0D0F13` app background, `#15181F` cards/panels, `#1E232D` elevated controls with crisp `1px` `#2A303C` borders) replacing raw flat `egui` boxes.
  - Accent colors: Indigo/blue (`#4F7CFF`) for active tabs/primary buttons, emerald (`#22C55E`) for balanced net variance (`0.00`), amber/red for out-of-balance variance or unmapped header warnings.
- **Typography & Alignment:**
  - Clean sans-serif UI font for labels/headers paired with monospace styling for numbers, codes, and logs.
  - **Right-align** all numeric columns (`debit`, `credit`, `fx_rate`, `row_num`) and KPI totals so decimals align vertically like Excel.
- **Compact Top Header Bar (`~38px`):**
  - Left: App title badge + segmented tab switcher (`1. Clean & Import` | `2. Grid View & Analysis`).
  - Right: Active `.duckdb` / Parquet dataset indicator pill + `Open DB...` button accessible from any tab.

---

### B. Tab 1 — Clean & Import Layout

- **Top Config Strip:** Input `.xlsx` folder (`./gl_test_xlsx` + `Browse...`), Output DuckDB file path, optional Sharded Parquet export toggle, Mapping Profile selector, and two-step action buttons (`1. Scan Headers` -> `2. Run Clean & Import`).
- **Split Workspace Body:**
  - **Main Area — Header Mapping Preview Table:** Inspect detected headers, sample cell values, and target dropdowns; click `Save Profile` to persist reusable JSON mappings.
  - **Bottom / Side Panel — Live Progress & Audit Log:** Progress bar, per-file/sheet ingested row counts, dirty numeric cell counts, unmapped headers, row count mismatches, and elapsed time.

---

### C. Tab 2 — Mini-Excel Grid View & Analysis Layout

Eliminate the cramped single-row filter bar and floating mid-screen totals from v1 by anchoring four clean regions:

1. **Collapsible Left Filter Rail (`~240px` wide):**
   - Stacked, cleanly labeled filter controls (`Quick Search`, `Account Code/Name`, `Cost Center`, `Currency`, `Journal ID`, `Date From`, `Date To`) with `Apply` and `Clear` buttons and a `Hide Filters` toggle to maximize grid width.
2. **Top KPI & Action Strip (Directly Above the Grid):**
   - Four compact metric cards side-by-side:
     - **Matching Rows**
     - **SUM(Debit)** (displayed to `.00`)
     - **SUM(Credit)** (displayed to `.00`)
     - **Net (Dr - Cr)** (displayed to `.00`, green when `0.00`, amber/red when non-zero)
   - Right-aligned action buttons on the same strip: `Copy Selection (TSV)`, `Export CSV...`, `Export XLSX...`.
3. **True Cell & Rectangular Range Selection in the Virtualized Grid:**
   - Replace row-only click highlighting with coordinate-based cell selection `(row_idx, col_idx)`:
     - **Single Cell Click:** Selects and highlights only that individual cell (`anchor_cell = Some((r, c))`, `active_cell = Some((r, c))`).
     - **Mouse Drag Selection:** Pressing mouse down on a cell and dragging across rows/columns updates `active_cell` continuously, highlighting the full **rectangular range** (`r_min..=r_max`, `c_min..=c_max`).
     - **Keyboard & Clipboard (`Ctrl+C`):** Copies the selected single cell or rectangular cell range as tab-separated (`\t`) rows and `\n` newlines (using full raw numeric precision) for direct pasting into Excel.
   - Include subtle alternating row striping, hover highlights, and clickable sortable column headers (`ORDER BY`).
4. **Excel-Style Bottom Status Bar (`~28px` tall):**
   - **Left Side:** Active dataset name, total matching rows, and last query execution latency (e.g., `Query: 14ms`).
   - **Right Side — Live Selection Stats with One-Click Copy:**
     - Computed instantaneously (`0ms`) from the cached viewport slice whenever 1 or more cells are selected:
       - **`Count: N`** (count of selected non-empty cells)
       - **`Sum: X,XXX.00`** (sum of numeric cells inside the selected range, formatted to `.00` in the bar; hidden or `0.00` if no numeric cells are selected)
     - **One-Click Copy:** Clicking directly on either the **`Count`** pill or **`Sum`** pill copies its exact, unformatted raw value to the Windows clipboard and briefly flashes a confirmation message (e.g., `Copied Sum: 125430.50`) in the status bar.

---

## 5. Deliverables & Verification Steps

1. Refactor and expand the Rust project cleanly (`src/header_mapper.rs`, `src/cleaner.rs`, `src/db.rs`, `src/grid_selection.rs`, `src/theme.rs`, `src/ui/`).
2. Build cleanly on `stable-x86_64-pc-windows-msvc` via `cargo check` and `cargo build --release` with zero panics/unwraps on untrusted `.xlsx` input.
3. Verify:
   - Scanning headers on `./gl_test_xlsx`, adjusting a mapping, saving/reloading a JSON profile, and running full ingestion.
   - Single-cell click, rectangular mouse-drag selection, live bottom-bar `Count` / `Sum` updates, one-click copying of `Count` / `Sum` values, and `Ctrl+C` TSV paste into Excel.
   - Smooth scrolling, sorting, and filtering without stale query flicker.
