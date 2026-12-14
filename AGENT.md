# Build Specification: Rust Fast GL Cleaner & Virtualized Excel-Like Grid App

## 1. Objective & Context
Build a fast, lightweight Windows desktop application in **Rust** tailored for financial/audit data workflows.

The user has messy `.xlsx` workbooks containing large General Ledger (GL) datasets (starting with ~5,000,000 rows across multiple files/sheets and scaling toward 100M+ rows) that cannot be opened together comfortably in Excel.

The app must solve two core problems at high speed:
1. **Clean & Unify `.xlsx` Files:** Read `.xlsx` files/sheets in parallel, skip title banners or blank rows above headers, normalize varied column names into a canonical schema (plus `source_file` and `sheet_name`), clean dirty numbers/dates safely without crashing, and log data-quality exceptions (unmapped columns, dirty cells, row count variances) while saving a unified local analytical dataset.
2. **Fast Excel-Like Grid UI:** Display and analyze millions of rows smoothly using virtual scrolling and SQL/columnar slicing so only visible rows render in memory—supporting search, column/text filtering, sorting, copying rows/cells to clipboard, live `SUM` / debit-credit / net totals on the active filter, and exporting filtered slices.

---

## 2. Target Environment & Toolchain
- **OS:** Windows (`x86_64`)
- **Toolchain:** Prefer `stable-x86_64-pc-windows-msvc` (ensure compatibility with native dependencies like `duckdb` bundled build).
- **Design Tone:** Practical, fast, crash-safe, and easy to operate from a clean desktop GUI without requiring the user to read or write Rust code during daily use.

---

## 3. Recommended Tech Stack
Use a clean, idiomatic Rust stack:
- **GUI & Virtual Grid:** `eframe` / `egui` + `egui_extras` (`TableBuilder`) (or `egui-data-table` if helpful) for smooth virtualized scrolling, column headers, selection, and clipboard copy.
- **Excel Parsing:** `calamine` for reading `.xlsx` workbooks and sheets.
- **Parallelism:** `rayon` for parallel sheet/file ingestion and cleaning.
- **Storage & Query Engine:** `duckdb` (`bundled`) for fast local querying, filtering, `COUNT(*)`, and `SUM` aggregations, optionally paired with `arrow` + `parquet` export/archive support.
- **Error Handling & Utilities:** `anyhow`, `chrono` (or safe string/date parsing), clipboard support (`egui` context clipboard / `arboard` if needed).

---

## 4. Core Features & Architecture (v1 Scope)

### A. Single Desktop App with Two Clear Workflows / Tabs
1. **Tab 1 — Clean & Import:**
   - Select an input folder of `.xlsx` files (defaulting to `./gl_test_xlsx` or user-picked folder) and output paths for the combined DuckDB database (and optional Parquet output).
   - Run parallel ingestion across all files and sheets with a progress/status indicator.
   - **Auto-detect header row:** Scan top rows (e.g., first 20–25 rows) past title banners or blank rows to find the real column header row.
   - **Normalize column headers:** Map messy variations/casing/punctuation into standard GL columns:
     - `posting_date`
     - `journal_id`
     - `account_code`
     - `account_name`
     - `cost_center`
     - `currency`
     - `debit`
     - `credit`
     - `fx_rate`
     - `memo` (description/narration)
     - Plus metadata columns: `source_file`, `sheet_name`, and `row_num` (or row ID).
   - **Safe type coercion (never panic on dirty data):**
     - Strip commas, spaces, or currency symbols when parsing numeric fields (`debit`, `credit`, `fx_rate`); turn blank/dash/error cells into `NULL` and count dirty numeric cells.
     - Normalize dates cleanly where possible without crashing on malformed strings.
     - Trim text fields and normalize obvious casing (such as currency codes) where appropriate.
   - **Cleaning & Audit Report:** Display a clear summary in the UI (and console/log) showing:
     - Total rows ingested per file and sheet
     - Any row count mismatches across sheets
     - Unmapped column headers per sheet
     - Count of dirty/unparseable cells
     - Total elapsed time

2. **Tab 2 — Grid View & Analysis:**
   - **Virtualized Viewport Rendering:** Never load millions of rows into UI widget memory at once. Query and cache only the visible viewport slice (plus a small buffer) from DuckDB based on scroll position.
   - **Search & Filtering:** Quick search / filter controls (e.g., filter by account code/name, currency, cost center, journal ID, or search text across key columns) that update row counts and visible rows rapidly.
   - **Sorting:** Clickable column headers to sort ascending/descending via SQL `ORDER BY`.
   - **Selection & Copy to Clipboard:** Support selecting rows/cells and copying formatted tab-separated (`TSV`) or readable text to the Windows clipboard for pasting directly into Excel.
   - **Live Totals / Summary Bar:** Compute and display live aggregates on the **currently filtered dataset** in DuckDB:
     - Matching row count
     - `SUM(debit)`
     - `SUM(credit)`
     - Net difference (`SUM(debit) - SUM(credit)`)
   - **Export Filtered Data:** Button to export the current filtered query result to `.csv` (and `.xlsx` if straightforward) so the user can open focused subsets in Excel.

---

## 5. Performance & Scale Requirements
- Must handle **5,000,000 rows** smoothly on a standard Windows work laptop and be structured so scaling toward **100M+ rows** does not require rewriting the architecture.
- Keep heavy DuckDB queries (`COUNT`, `SUM`, slice fetches) off the main UI render frame where possible (background worker thread + channel or fast non-blocking updates) so the window stays responsive while scrolling or typing filters.
- Use batched inserts / `Appender` inside a transaction when loading into DuckDB so multi-million-row loads finish quickly.

---

## 6. Deliverables Expected from You (The Coding Agent)
1. Scaffold the complete Rust project (`Cargo.toml` and modular `src/` files).
2. Implement the `.xlsx` cleaner/unifier, DuckDB loader, cleaning report, and virtualized `egui` grid with filtering, sorting, clipboard copy, live `SUM` totals, and export.
3. Run `cargo check` and `cargo build --release` using the `stable-x86_64-pc-windows-msvc` toolchain and fix any compilation or API version issues until it builds cleanly.
4. Provide clear instructions on how to launch the app, point it at `./gl_test_xlsx`, inspect the cleaning log, and test scrolling, filtering, copying, and totals.

---

## 7. Guardrails
- Do **not** overcomplicate v1 with full Excel formula evaluation engines, macros, or heavy multi-user cloud infrastructure.
- Never `.unwrap()` on untrusted cell values, missing headers, or malformed numbers/dates—log and handle dirty data gracefully.
- Keep code modular and readable so features like additional filters, custom audit checks, or Parquet partitioning can be added cleanly in v2.