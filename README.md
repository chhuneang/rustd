# rustd

**rustd** is a fast Windows desktop app for cleaning messy General Ledger (`.xlsx`) exports and exploring millions of rows in a mini-Excel grid—without watching Excel freeze or crash.

If you work in finance, accounting, or audit, you probably know the pain: a client sends over a folder of multi-sheet GL workbooks with slightly different column names, blank header rows, weird number formatting, and millions of lines. Opening them in Excel takes forever, and stitching them together by hand is miserable. **rustd** handles the heavy lifting locally on your machine using Rust, DuckDB, and Parquet.

---

## What it does

### 1. Clean & Import (Tab 1)
- **Fast header pre-scan:** Instead of blindly importing millions of rows, click **Scan Headers** first. It checks the top rows of every sheet in seconds, auto-detects where the real header row starts, and shows sample values from each column.
- **Interactive column mapping:** Map shifting ERP/client headers to a clean, standard GL schema (`posting_date`, `journal_id`, `account_code`, `account_name`, `cost_center`, `currency`, `debit`, `credit`, `fx_rate`, `memo`) or mark extra columns to ignore.
- **Reusable mapping profiles:** Save your column mappings as JSON files (`./mapping_profiles/`) so next month's export from the same client or ERP maps automatically.
- **Parallel cleaning:** Uses all CPU cores to clean and load workbooks into a local `.duckdb` database (with optional sharded Parquet output for very large datasets), while showing live progress and an audit log of row counts and dirty cells.

### 2. Grid View & Analysis (Tab 2)
- **Virtualized mini-Excel grid:** Scroll, sort, and filter across millions of rows smoothly—queries run in the background on DuckDB so the UI stays responsive.
- **Quick filters & live totals:** Filter by quick search, account code/name, cost center, currency, journal ID, or date range. A top KPI strip updates **Matching Rows**, **SUM(Debit)**, **SUM(Credit)**, and **Net (Dr - Cr)** automatically (turning green when balanced at `0.00`).
- **Real cell & range selection:** Click a cell or drag across a rectangular range just like Excel.
  - Press **`Ctrl+C`** to copy the selection as tab-separated values (full unrounded precision) ready to paste straight into Excel.
  - Watch the bottom status bar for instant **`Count`** and **`Sum`** of your selection—click either pill to copy the exact raw number to your clipboard.
- **Export when ready:** Export your filtered view straight to `.csv` or `.xlsx`, or open any previously created `.duckdb` / `.parquet` dataset anytime via **Open DB...**.

---

## Installing on a Windows Laptop

Because `rustd` compiles native Rust code (including bundled DuckDB), you need Rust and a C/C++ build toolchain on the machine you build it on. Once built, the resulting `rustd.exe` is a standalone binary.

### Prerequisites

1. **Git** — [git-scm.com](https://git-scm.com/downloads/win) (or `winget install Git.Git`)
2. **Rust (rustup)** — [rustup.rs](https://rustup.rs/) (or `winget install Rustlang.Rustup`)
3. **C/C++ Build Tools** (required to compile bundled DuckDB):
   - **Recommended:** Install [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) and check **"Desktop development with C++"**.
   - *(Alternative: if you use the `x86_64-pc-windows-gnu` Rust target with MinGW/WinLibs instead of MSVC, make sure `gcc` and `g++` are on your `PATH`.)*

### Build & Run

Open PowerShell or Command Prompt and run:

```powershell
git clone https://github.com/chhuneang/rustd.git
cd rustd
cargo build --release
```

> **Note:** The first release build takes a few minutes because it compiles DuckDB from source. Subsequent builds are much faster.

Once it finishes, launch the app:

```powershell
.\target\release\rustd.exe
```

If you want to run `rustd` from any terminal window without typing the full path, install it onto your `PATH`:

```powershell
cargo install --path .
```

### Updating Later

Whenever you push new changes to GitHub, pull and rebuild on your work laptop:

```powershell
cd rustd
git pull
cargo build --release
```

---

## Quick Walkthrough

1. **Try it with sample data (optional):**
   If you want to test the app before using real client workbooks, generate synthetic GL `.xlsx` files right from the command line:
   ```powershell
   .\target\release\rustd.exe --generate-sample ./gl_test_xlsx 250
   ```
2. **Scan & map headers:**
   Launch `rustd.exe`, stay on **1. Clean & Import**, select your `.xlsx` folder, and click **Scan Headers**. Check the detected column mappings and save a profile if you'll reuse that layout.
3. **Clean & load:**
   Click **Run Clean & Import** to generate your `.duckdb` dataset.
4. **Analyze:**
   Switch to **2. Grid View & Analysis** (or click **Open DB...** in the top-right to load an existing `.duckdb` or `.parquet` file). Filter, sort, drag-select cells, check live sums in the bottom bar, and copy or export what you need.

---

## Tech Stack

- **UI & Grid:** `eframe` / `egui` + `egui_extras`
- **Excel Parsing & Export:** `calamine` (read), `rust_xlsxwriter` & `csv` (export)
- **Parallelism:** `rayon`
- **Storage & Query Engine:** `duckdb` (`bundled`) + Parquet
