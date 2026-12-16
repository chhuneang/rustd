# rustd Architecture

This document describes the internal architecture engineered for **100% lossless cell/structure preservation**, **independent audit reconciliation**, and **bounded-memory scaling to 100M+ rows** on Windows 11 (32 GB RAM, local SSD).

---

## 1. Streaming OOXML Parser (`src/xlsx_stream.rs`)

Standard desktop Excel libraries often load entire sheets, string tables, and styles eagerly or coerce numbers/dates in ways that hide Excel types. `rustd` uses a custom streaming OOXML reader (`zip` + `quick-xml 0.42`):

- **Workbooks opened sequentially per bounded worker** so peak memory stays flat regardless of total folder size.
- **Shared String Table (`xl/sharedStrings.xml`)**: Parsed cleanly into a contiguous backing string buffer (`SharedStringTable`), preserving leading/trailing whitespace (`xml:space="preserve"`), unescaping `_xHHHH_` sequences, flattening rich-text `<r>` runs (while flagging `rich_text_formatting`), and ignoring phonetic annotations (`<rPh>`).
- **Styles & Dates (`xl/styles.xml` & `date1904`)**: Reads built-in Excel date format IDs (`14..=22`, `45..=47`) and parses custom `formatCode` tokens (stripping quoted literals, `[color]` brackets, and escaped chars) to distinguish real dates/timestamps from financial currencies (`"USD "#,##0.00`) and numbers.
- **Verbatim Numbers & Lossless Types**: Numeric `<v>` payloads are stored verbatim as `String` (preserving `-0`, trailing decimals, and arbitrary digit strings) alongside a compact ASCII type tag per column (`s`/`n`/`d`/`b`/`e`/`.`, uppercase `S`/`N`/`D`/`B`/`E`/`F` when a formula is present).
- **Row Gap Reconstruction**: Missing `<row>` indices between populated rows emit explicit blank rows (`_is_blank_row = true`) with exact original `_excel_row` positions preserved.
- **Formulas & Shared Formula Expansion**: Normal formulas (`<f>`) and `shared` formulas (`t="shared"`) are extracted alongside cached values (`<v>`), storing A1-translated shared slave expressions (`B3+C3`) while flagging `shared_formula_slave` transparently.
- **Fallback**: `.xls`, `.xlsb`, `.ods`, or non-OOXML workbooks delegate cleanly to `calamine` and automatically record `legacy_format_calamine_fallback` in `unsupported_features`.

---

## 2. Three-Layer Lossless Storage Design (`src/ingest.rs`, `src/db.rs`)

### Layer 1: Raw Data Layer (Immutable Source Truth)
Each worksheet is stored in its own wide DuckDB table or Parquet-backed view (`raw_sheet_XXXXXX`) **without renaming columns or dropping blank columns/rows**:
- System columns:
  - `_row_id BIGINT` — 1-based physical emission order within worksheet
  - `_excel_row BIGINT` — exact original 1-based Excel row index
  - `_row_kind VARCHAR` — `'pre_header'`, `'header'`, or `'data'` (titles/banners above headers are preserved)
  - `_is_blank_row BOOLEAN` — identifies originally blank rows inside source coordinates
  - `_cell_types VARCHAR` — compact per-column cell type code string aligned to `0..width`
- Source columns:
  - `"col_0001" .. "col_NNNN" VARCHAR` — stable internal identifiers mapped 1:1 to exact worksheet columns, decoupling SQL queries from blank/duplicate/special-character Excel headers.

Catalog & provenance metadata tables in DuckDB:
- `_rustd_meta` (`format_version`, `import_status`, `output_format`, `created_at_unix`)
- `_rustd_workbooks` (`workbook_id`, `filename`, `file_path`, `file_size`, `modified_secs`, `date_system`, `sheet_count`)
- `_rustd_sheets` (sheet dimensions, header boundaries, table/view names, `parquet_glob`, `validation_status`, `unsupported_features_json`, `header_signature`, `import_error`)
- `_rustd_columns` (column order, `excel_letter`, `internal_id`, `original_header`, `display_header`, blank/duplicate flags, `dominant_num_fmt`, `non_empty_count`, `numeric_count`, `optional_gl_role`)
- `_rustd_formulas` (`sheet_id`, `excel_row`, `col_pos`, `formula_expr`, `formula_kind`, `cached_value`, `cached_type`)
- `_rustd_merged_cells` (`sheet_id`, `start_row`, `start_col`, `end_row`, `end_col`, `ref_str`)
- `_rustd_styles` (`workbook_id`, `style_idx`, `num_fmt_id`, `format_code`, `is_date_fmt`)
- `_rustd_schema_groups` (`group_id`, `group_name`, `header_signature`, `sheet_ids_json`, `view_name`)
- `_rustd_audit_sheets` (full independent reconciliation audit trail per sheet)

### Layer 2: Parquet Layer (Staged / Persistent Sharded Storage)
To sustain 100M+ rows with bounded RAM and compact SSD footprint:
- Workers stream batches into isolated single-threaded in-memory DuckDB chunk buffers (`chunk_rows`), widen dynamically if late rows discover wider columns, and flush every `parquet_chunk_rows` rows (`250,000` default) atomically to `part_XXXX.parquet.tmp` -> `part_XXXX.parquet` using **ZSTD** compression (`ROW_GROUP_SIZE = 122,880`).
- **DuckDB Mode**: Loads staged Parquet parts sequentially via `read_parquet([...], union_by_name=true) ORDER BY _row_id`, then deletes temporary staging files atomically before promoting `tmp_db` to the final `.duckdb`.
- **Sharded Parquet Mode (`--sharded`)**: Retains `sheets/sheet_XXXXXX/part_XXXX.parquet` permanently on disk with per-sheet atomic `.checkpoint.json` markers, mounts `raw_sheet_XXXXXX` via `CREATE VIEW ... read_parquet(...)`, and writes `manifest.json`. Re-running with `resume_from_checkpoints` skips unchanged completed sheets safely.

### Layer 3: Analysis Layer (Non-Destructive Views & Read-Only Queries)
Raw tables are never modified during analysis:
- `v_sheet_XXXXXX`: Filtered view over `raw_sheet_XXXXXX` selecting `_row_kind = 'data'`.
- `v_combined_XXXX`: Optional `UNION ALL` view created **only** when 2+ sheets share an exact byte-for-byte `header_signature` (ordered sequence including `[Blank]` and duplicate positions), adding `_workbook` and `_sheet_name`.
- `v_gl_analysis_sheet_XXXXXX`: Optional derived GL view created only when a user or saved profile assigns optional GL roles (`Debit`, `Credit`, etc.), keeping raw columns untouched.
- Read-only SQL Analysis (`run_readonly_sql_analysis`) restricts user SQL strictly to `SELECT`, `WITH`, `EXPLAIN`, `DESCRIBE`, `SHOW`, or `SUMMARIZE` without semicolons or mutating keywords.

---

## 3. Header Detection & Schema Signatures (`src/header_detect.rs`)

- Folder scans stream only `DEFAULT_PREVIEW_ROWS = 50` top rows + `<mergeCells>` per worksheet across bounded threads (`max_workers.clamp(1, 8)`).
- Scoring evaluates string label density, non-empty consistency, low repetition, contrast with typed data below (`Date`, `Number`, numeric strings), and structural penalties against single-cell wide title banners.
- When `best_row` is dominated by numbers/dates or lacks contrast against row 1 data, `HeaderConfidence::HeaderlessSuggested` (`A, B, C...`) is proposed automatically.
- Subgroup merged headers immediately above data headers (`C2:D2` = `"Local Currency"` over `DR` / `CR`) combine into multi-row headers (`Local Currency / DR`, `Local Currency / CR`) while avoiding absorbing sheet-wide title banners (`A1:D1`).

---

## 4. Audit Reconciliation & Recovery (`src/audit.rs`, `src/ingest.rs`)

Every sheet produces a `SheetAuditRecord`:
- **Counts Verified**: Total raw rows (`_excel_row`), column count, non-empty cells across all `col_XXXX`, per-type counts (`_cell_types`), and `_rustd_formulas` count.
- **Value Spot-Checks**: Deterministically captures the first 500, every 500th, and final 500 populated cells into `CellSampleCheck` records and queries them back from DuckDB/Parquet to verify exact string value, cell type tag, and formula expression.
- **Statuses**:
  - `FAIL`: Import error (`broken.xlsx`), missing rows/columns/cells, formula count delta, or any value/type/formula mismatch.
  - `WARNING`: 100% of extracted tabular values match, but Excel features outside the tabular model (`comments`, `charts`, `vba_macros`, `shared_formula_slave`, `legacy_format_calamine_fallback`, etc.) or serial date edge warnings occurred.
  - `PASS`: 100% of rows, columns, populated cells, types, formulas, and sample spot-checks verified cleanly with zero unsupported feature flags.
- **Recovery & Atomicity**: Final `.duckdb` is constructed in `.{name}.rustd_tmp_{pid}.duckdb` and swapped atomically only after validation completes; incomplete runs clean temp DBs/parts, write diagnostic logs (`*_import.log`), and preserve completed sheet shards in `ShardedParquet` mode for `.checkpoint.json` resume.

---

## 5. Bounded-Memory Defaults (`PerformanceConfig::default_for_32gb`)

- `max_workers`: `cpus.clamp(2, 4)` (bounds concurrent DuckDB chunk buffers and ZIP readers to <= 4)
- `batch_size`: `25_000` rows per micro-batch append
- `parquet_chunk_rows`: `250_000` rows per Parquet chunk flush (keeps in-memory worker tables small even on 100M+ rows)
- `duckdb_memory_limit_mb`: `4096` MB cap (divided safely across workers)
- `compression`: `ParquetCompression::Zstd`
- `parquet_row_group_size`: `122_880` rows
- `use_parquet_staging_for_duckdb`: `true`

---

## 6. Interactive UI & Virtualized Worker (`src/worker.rs`, `src/ui/`)

UI threads never run DuckDB queries synchronously. `src/worker.rs` coalesces high-frequency scroll/filter/inspector requests on a background thread and returns:
- Only visible `col_slice_start..col_slice_start + visible_col_count` columns and visible row window (`offset..offset+limit`).
- Instant `Count`/`Sum` statistics (via viewport cache when contained, or exact DuckDB `query_range_stats` for multi-million-row selections).
- Throttled ~100 ms `ProgressSnapshot` ticks reporting stage (`1..7`), workbooks/sheets progress, rows/s, elapsed/ETA, and process RSS via `/proc/self/status` (Linux) or `K32GetProcessMemoryInfo` (Windows).
