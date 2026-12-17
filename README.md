# rustd v4.1

**rustd v4.1** is a lossless, high-performance desktop Excel data viewer and financial audit analysis workbench built in Rust with **DuckDB**, **Apache Parquet**, streaming OOXML parsing, and an interactive **egui/eframe** mini-Excel grid.

Designed for external/internal financial statement audits and massive General Ledger (`100M+` rows across hundreds of heterogeneous worksheets) analysis without requiring predefined column schemas or risking silent data modification.

---

## Key Capabilities

### Lossless, Schema-Agnostic Excel Ingestion
- **No predefined GL schema required:** Client headers such as `TRN_DT`, `TRN_REF_NO`, `AC_NO`, `AC_DESC`, `LCY_AMOUNT`, `USER_ID`, `AUTH_ID`, `EVENT` are imported **verbatim** in their exact original column order—never renamed, dropped, or forced into fixed GL fields.
- **Robust header handling:**
  - Structural auto-suggestion of the most likely header row below title/banner lines.
  - Interactive preview and manual adjustment (`header_start_row..=header_end_row`, multi-row merged headers, or **Headerless / No Header Row** mode).
  - Blank headers preserved as `[Blank]` with stable internal SQL identifiers (`col_0001..col_NNNN`).
  - Duplicate headers preserved verbatim (`AMOUNT`, `AMOUNT`, ...) and tracked uniquely internally.
  - Pre-header title/banner rows are **never discarded**; they remain accessible in Raw Sheet Mode (`_row_kind = 'pre_header'`).
- **100% value & positional fidelity:**
  - Preserves every worksheet, blank row gaps (`_excel_row`, `_is_blank_row`), blank columns, duplicate transactions, leading zeros (`"00101000"`), untrimmed spaces, full unrounded decimal strings (`-0.00`, large precision floats), 1900 & 1904 Excel dates/timestamps, invalid text-date strings, Excel errors (`#DIV/0!`, `#N/A`, `#REF!`), and cell formulas alongside cached values.
- **Heterogeneous multi-workbook support:**
  - Each worksheet remains an independent logical dataset (`v_sheet_XXXXXX` / `raw_sheet_XXXXXX`).
  - Worksheets sharing an identical **ordered header sequence** (including blank and duplicate positions) can optionally be queried together via combined views (`v_combined_XXXX`).

### 8-Step Clean & Import Workflow (Tab 1)
1. **Select Excel Folder** containing `.xlsx`, `.xlsm`, `.xls`, `.xlsb`, or `.ods` files.
2. **Scan Workbook & Worksheet Structures** in parallel using bounded preview streaming.
3. **Preview Detected Headers & Structures** (original headers, `[Blank]`, duplicates, merges, banner rows).
4. **Correct Header Selection (Optional)** if a sheet has custom banner offsets, multi-row headers, or no header row.
5. **Choose Output Format**: single-file `DuckDB` (staged via ZSTD Parquet) or persistent `Sharded Parquet` + DuckDB catalog with checkpoint resume.
6. **Import All Original Data** with live 7-stage progress reporting (workbooks, sheets, rows/s, ETA, RSS memory, indeterminate indicator when row count is unknown) and safe cancellation.
7. **Validate Completeness (Audit Reconciliation)** comparing source dimensions, row/column/cell counts, per-type counts (`_cell_types`), formulas, and deterministic sample spot-checks (`PASS`, `WARNING`, `FAIL`), with status filter pills (`All`, `Failed`, `Warnings`, `Passed`) and in-place **`Retry`**, **`Retry All Failed (N)`**, or **`Replace File...`** actions to repair failed sheets without re-running the entire import (also available when reopening any existing `.duckdb` via `Open DB...`).
8. **Open Grid View & Analysis** immediately with raw audit tables intact.

### 2D Virtualized Mini-Excel Grid & Audit Analysis (Tab 2)
- Fetches **only the visible row window and visible column slice** dynamically from DuckDB (`LIMIT/OFFSET` + projected `col_XXXX` slice)—handles tens/hundreds of millions of rows without loading datasets into RAM.
- Exact original headers in original order, Excel row numbers (`_excel_row`), column resizing, server-side sorting, multi-column search, literal wildcard escaping (`%`, `_`, `\`) in search/filters, Excel-style per-column value/range/type filters, rectangular cell drag selection (`Count` & `Sum`), and unrounded **`Ctrl+C`** TSV copy.
- **Manual `+ Sum Column` & `Net (A - B)` Pickers:** Select any column(s) to compute live filtered `SUM(<Header>)` totals or `Col A - Col B` net differences (safely filtering out non-finite `NaN`/`Infinity` strings), with click-to-copy full precision, amber warning tooltips when non-empty non-numeric text cells are skipped, and automatic carry-over when switching to worksheets or `Combined` views that share matching headers.
- **`Clean Numbers` Display Toggle (Off by Default):** Visually hides Excel IEEE-754 float noise (e.g. `34.98999999999999` -> `34.99`) on `Number` cells in the grid while preserving very small values, large integers, DuckDB storage, Cell Inspector, `Ctrl+C`, and CSV/XLSX/Parquet exports 100% raw and lossless.
- **`Dataset Explorer` Search & `Fail (N)` Filter:** Search worksheets by name or toggle straight to failed sheets.
- **Formula & Cell Inspector Bar:** Displays Excel coordinate, internal ID, original header, cell data type (`Text`, `Number`, `Date/Time`, `Boolean`, `Excel Error`), stored formula expression (`shared_master`, `shared_ref`, `normal`), and dominant Excel number format.
- **Read-Only SQL Analysis Drawer:** Run safe `SELECT` / `WITH` / `EXPLAIN` queries (including `REPLACE(...)` string expressions and quoted column identifiers) directly over any sheet or combined view while blocking mutating SQL statements and `PRAGMA` assignments.
- **Optional GL Role Views (`GL Roles (Opt)`):** Optionally tag columns (`Debit`, `Credit`, `Posting Date`, etc.) to power derived GL SQL views (`v_gl_analysis_sheet_*`) without altering raw tables.
- **Export:** Stream filtered/sorted views to **CSV**, **XLSX**, or **ZSTD Parquet**.

---

## Explicit Lossless Boundaries & Limitations

`rustd` **never silently claims an import is lossless** if Excel features outside raw tabular values/formulas exist. Unsupported or partially represented features are explicitly recorded per worksheet and elevate reconciliation status from `PASS` to **`WARNING`**:

- **OOXML Workbook/Sheet Features Flagged as `WARNING`:**
  - `vba_macros` (`xl/vbaProject.bin`), `external_workbook_links`, `pivot_tables`, `charts`, `drawings` / `drawings_or_images`, `comments` / `legacy_comments_or_controls`, `conditional_formatting`, `data_validations`, `hyperlinks`, `rich_text_formatting` (runs flattened to plain text; phonetic ruby `<rPh>` excluded), `custom_xml`, `excel_tables_metadata`, `hidden_sheet(...)`, `shared_formula_slave` (expanded by A1 offset), `array_formula`, `data_table_formula`.
- **Legacy / Binary Workbooks (`.xls`, `.xlsb`, `.ods`):** Parsed via `calamine` fallback and explicitly tagged `legacy_format_calamine_fallback` (`WARNING`), as exact raw `<v>` strings, formula strings, and style-level metadata are less granular than OOXML streaming.
- **Corrupted Workbooks / Interrupted Runs:** Corrupted files are isolated and explicitly reported as `FAIL` with error context while diagnostic logs (`<output>_import.log`) are preserved. Cancelled runs delete temp staging `.duckdb` files atomically so partial imports never look complete. Failed sheets in completed imports can be fixed in place from Step 7 (`Retry`, `Retry All Failed (N)`, or `Replace File...` with Smart Match / worksheet picker) without re-importing passing workbooks.

---

## Installing & Building

### Option 1: Instant Prebuilt Install (~5 seconds, No Rust or Visual Studio needed)
Download the standalone `rustd.exe` from [GitHub Releases](https://github.com/chhuneang/rustd/releases/latest) (includes DuckDB + Parquet built in), or install in one line from PowerShell:
```powershell
irm https://raw.githubusercontent.com/chhuneang/rustd/main/install.ps1 | iex
```
Maintainers: push a version tag (e.g. `git tag v4.1.0; git push origin v4.1.0`) or run the **Release Windows Binary** workflow via `workflow_dispatch` to populate `releases/latest` for `install.ps1`.

### Option 2: Fast Build from Source (~1 minute, Uses Prebuilt `duckdb.dll`)
Prerequisites:
1. **Git** (`winget install Git.Git`)
2. **Rust (`rustup`)** (`winget install Rustlang.Rustup`) with `x86_64-pc-windows-msvc`
3. **Visual Studio 2022 Build Tools** with **"Desktop development with C++"** (MSVC linker)

```powershell
git clone https://github.com/chhuneang/rustd.git
cd rustd
cargo build --release
.\target\release\rustd.exe
```
`build.rs` automatically places `duckdb.dll` beside `.\target\release\rustd.exe` on Windows MSVC so no manual DLL copying is required. (Windows MSVC, macOS, and Linux automatically download prebuilt `libduckdb` for ~1 minute builds; Windows GNU `x86_64-pc-windows-gnu` falls back to bundled compilation. If building from source with `x86_64-pc-windows-gnu` and WinLibs GCC 16.1.0, set `CXXFLAGS_x86_64_pc_windows_gnu=-D_GLIBCXX_ATOMIC_WORD_BUILTINS=1` to work around WinLibs GCC 16's `libstdc++` `shared_ptr` atomicity config bug.)

### Option 3: Standalone Single-EXE Build from Source (Compiles DuckDB C++)
If you want a zero-dependency single `rustd.exe` built locally from C++ source:
```powershell
cargo build --release --features bundled
.\target\release\rustd.exe
```

### CLI Automation Modes
```powershell
# Show CLI usage or version
.\target\release\rustd.exe --help
.\target\release\rustd.exe --version

# 1. Generate synthetic multi-schema GL workbooks (no confidential data)
.\target\release\rustd.exe --generate-sample .\sample_xlsx 500

# 2. Run headless lossless import into a single DuckDB database (exits non-zero if any sheet fails)
.\target\release\rustd.exe --import .\sample_xlsx .\audit_dataset.duckdb

# 3. Run headless import into Sharded ZSTD Parquet + DuckDB catalog (recommended for 100M+ rows)
.\target\release\rustd.exe --import .\sample_xlsx .\audit_sharded.duckdb --sharded

# 4. Run progressive synthetic benchmarks up to 1,000,000 rows
.\target\release\rustd.exe --benchmark 1000000
```

See [ARCHITECTURE.md](ARCHITECTURE.md) for the 3-layer storage schema and [BENCHMARKS.md](BENCHMARKS.md) for measured throughput and memory profiles.
