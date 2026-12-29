use std::collections::BTreeMap;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::ident::RESERVED_COLUMNS;
use crate::model::{
    CellValue, ColumnSchema, RowData, RowId, build_default_row_values,
};
use crate::tree::{SORT_ORDER_STEP, TableSnapshot};

use super::{
    IMPORT_MAX_COLLECTED_ERRORS, ImportErrorKind, ImportRowError, MAX_IMPORT_BYTES,
    MAX_IMPORT_ROWS,
};

/// Hard clipboard byte-size guardrail for TSV/Excel paste (10 MiB).
pub const MAX_PASTE_BYTES: usize = MAX_IMPORT_BYTES;
/// Hard data-row guardrail for single-transaction TSV/Excel paste (5,000 rows).
pub const MAX_PASTE_ROWS: usize = MAX_IMPORT_ROWS;
/// Hard total-cell guardrail for single-transaction TSV/Excel paste (50,000 cells).
pub const MAX_PASTE_CELLS: usize = 50_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTsvRow {
    /// 1-based physical line number in the clipboard text (accounting for quoted newlines).
    pub source_line: usize,
    pub cells: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTsvGrid {
    pub rows: Vec<ParsedTsvRow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteTargetMode {
    /// Overwrite visible rows starting at `anchor_row_ix` and `start_col_idx`.
    /// Rows overflowing past the bottom of the visible table are appended as new root rows (1A).
    OverwriteFromAnchor {
        anchor_row_ix: usize,
        start_col_idx: usize,
    },
    /// Append all clipboard data rows as new root rows (`parent_id = None`) starting at `start_col_idx`.
    AppendRows { start_col_idx: usize },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedPasteUpdate {
    pub row_id: RowId,
    pub expected_row_version: i64,
    pub patch: BTreeMap<String, CellValue>,
    pub old_values: BTreeMap<String, CellValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedPasteInsert {
    pub source_line: usize,
    pub values: BTreeMap<String, CellValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PasteCommitPlan {
    pub updates: Vec<PlannedPasteUpdate>,
    pub inserts: Vec<PlannedPasteInsert>,
    pub skipped_header: bool,
    pub skipped_formula_cells: usize,
    pub ignored_overflow_columns: usize,
    pub target_cell_count: usize,
}

#[derive(Debug, Clone)]
pub struct PasteValidationReport {
    pub total_rows: usize,
    pub skipped_header: bool,
    pub skipped_formula_cells: usize,
    pub ignored_overflow_columns: usize,
    pub total_error_count: usize,
    pub errors: Vec<ImportRowError>,
    /// Strict all-or-nothing (1A) invariant: `Some` iff `total_error_count == 0`
    /// and there is at least one update or insert to execute.
    pub plan: Option<PasteCommitPlan>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PasteCommitResult {
    pub table: String,
    pub batch_id: String,
    pub updated_rows: Vec<RowData>,
    pub inserted_rows: Vec<RowData>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trigger_warnings: Vec<crate::formula::TriggerWarning>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PasteUndoRedoResult {
    pub updated_rows: Vec<RowData>,
    pub restored_rows: Vec<RowData>,
    pub deleted_count: u64,
}

/// Pure-Rust Excel / Google Sheets / Teabloom TSV clipboard parser.
///
/// - Enforces [`MAX_PASTE_BYTES`] (10 MiB) and streaming [`MAX_PASTE_ROWS`] (5,000 rows).
/// - Strips a leading UTF-8 BOM (`\u{FEFF}`) and a single trailing line ending (`\r\n`, `\n`, or `\r`)
///   so Excel/Sheets copy payloads do not produce a phantom empty trailing row.
/// - Supports Excel/Sheets quoting rules: fields beginning with `"` preserve embedded newlines,
///   tabs, and `""` escaped quotes; unquoted fields treat `"` as a literal character (e.g. `15" Monitor`).
pub fn parse_tsv_clipboard(raw: &str) -> std::result::Result<ParsedTsvGrid, ImportRowError> {
    if raw.len() > MAX_PASTE_BYTES {
        return Err(ImportRowError {
            kind: ImportErrorKind::FileTooLarge,
            source_line: None,
            column: None,
            raw_value: Some(format!("{} bytes", raw.len())),
            expected: Some(format!("<= {MAX_PASTE_BYTES} bytes (10 MiB)")),
            message: format!(
                "clipboard text ({} bytes) exceeds 10 MiB limit",
                raw.len()
            ),
        });
    }

    let text = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let text = if let Some(s) = text.strip_suffix("\r\n") {
        s
    } else if let Some(s) = text.strip_suffix('\n') {
        s
    } else if let Some(s) = text.strip_suffix('\r') {
        s
    } else {
        text
    };

    if text.trim().is_empty() {
        return Err(ImportRowError {
            kind: ImportErrorKind::EmptyFile,
            source_line: None,
            column: None,
            raw_value: None,
            expected: Some("non-empty TSV or text data".to_string()),
            message: "clipboard is empty".to_string(),
        });
    }

    let mut chars = text.chars().peekable();
    let mut line: usize = 1;
    let mut rows: Vec<ParsedTsvRow> = Vec::new();
    // Allow 1 extra row during parsing in case row 0 is an auto-skipped Teabloom header;
    // `validate_and_plan_tsv_paste` enforces `<= MAX_PASTE_ROWS` on effective data rows.
    let parse_row_cap = MAX_PASTE_ROWS + 1;

    while chars.peek().is_some() {
        let record_start_line = line;
        let mut fields: Vec<String> = Vec::new();

        loop {
            match chars.peek().copied() {
                Some('"') => {
                    let field_start_line = line;
                    chars.next(); // consume opening quote
                    let mut field = String::new();
                    let mut closed = false;
                    while let Some(ch) = chars.next() {
                        if ch == '"' {
                            if chars.peek() == Some(&'"') {
                                chars.next();
                                field.push('"');
                            } else {
                                closed = true;
                                break;
                            }
                        } else if ch == '\r' {
                            if chars.peek() == Some(&'\n') {
                                chars.next();
                                field.push('\n');
                            } else {
                                field.push('\r');
                            }
                            line += 1;
                        } else if ch == '\n' {
                            field.push('\n');
                            line += 1;
                        } else {
                            field.push(ch);
                        }
                    }

                    if !closed {
                        return Err(ImportRowError {
                            kind: ImportErrorKind::ParseSyntax,
                            source_line: Some(field_start_line),
                            column: None,
                            raw_value: None,
                            expected: Some("closing quote `\"`".to_string()),
                            message: format!(
                                "unterminated quoted field starting at line {field_start_line}"
                            ),
                        });
                    }

                    fields.push(field);

                    match chars.peek().copied() {
                        Some('\t') => {
                            chars.next();
                            continue;
                        }
                        Some('\r') => {
                            chars.next();
                            if chars.peek() == Some(&'\n') {
                                chars.next();
                            }
                            line += 1;
                            break;
                        }
                        Some('\n') => {
                            chars.next();
                            line += 1;
                            break;
                        }
                        None => break,
                        Some(other) => {
                            return Err(ImportRowError {
                                kind: ImportErrorKind::ParseSyntax,
                                source_line: Some(line),
                                column: None,
                                raw_value: Some(other.to_string()),
                                expected: Some("tab or newline after closing quote".to_string()),
                                message: format!(
                                    "unexpected character `{other}` after closing quote at line {line}"
                                ),
                            });
                        }
                    }
                }
                _ => {
                    // Unquoted field: `"` inside unquoted fields is preserved literally.
                    let mut field = String::new();
                    let mut ended_with_tab = false;
                    while let Some(ch) = chars.peek().copied() {
                        match ch {
                            '\t' => {
                                chars.next();
                                ended_with_tab = true;
                                break;
                            }
                            '\r' => {
                                chars.next();
                                if chars.peek() == Some(&'\n') {
                                    chars.next();
                                }
                                line += 1;
                                break;
                            }
                            '\n' => {
                                chars.next();
                                line += 1;
                                break;
                            }
                            _ => {
                                chars.next();
                                field.push(ch);
                            }
                        }
                    }
                    fields.push(field);
                    if ended_with_tab {
                        continue;
                    }
                    break;
                }
            }
        }

        if rows.len() >= parse_row_cap {
            return Err(ImportRowError {
                kind: ImportErrorKind::RowLimitExceeded,
                source_line: Some(record_start_line),
                column: None,
                raw_value: None,
                expected: Some(format!("<= {MAX_PASTE_ROWS} data rows")),
                message: format!("clipboard exceeds maximum of {MAX_PASTE_ROWS} rows"),
            });
        }

        rows.push(ParsedTsvRow {
            source_line: record_start_line,
            cells: fields,
        });
    }

    Ok(ParsedTsvGrid { rows })
}

fn matches_header_row(first_row_cells: &[String], target_cols: &[&ColumnSchema]) -> bool {
    if first_row_cells.is_empty() || target_cols.is_empty() {
        return false;
    }
    let mut matched_any = false;
    for (idx, cell) in first_row_cells.iter().enumerate() {
        let trimmed = cell.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(col) = target_cols.get(idx) else {
            return false;
        };
        let lower = trimmed.to_lowercase();
        if lower == col.display_name.trim().to_lowercase() || trimmed == col.name {
            matched_any = true;
        } else {
            return false;
        }
    }
    matched_any
}

/// Validate and build an atomic [`PasteCommitPlan`] against the active table snapshot and
/// visible column order.
///
/// Enforces:
/// - **1A** (strict all-or-nothing validation + bottom-of-table overflow appends new root rows)
/// - **2A** (strict enum validation + right-side overflow columns silently truncated & counted)
/// - Auto-skip of Teabloom multi-row copy header row when `rows.len() >= 2`
/// - Read-only formula column preservation & skip (blocking if every target column is read-only)
/// - `MAX_PASTE_ROWS` (5,000) and `MAX_PASTE_CELLS` (50,000) guardrails.
pub fn validate_and_plan_tsv_paste(
    snapshot: &TableSnapshot,
    visible_col_names: &[String],
    parsed: &ParsedTsvGrid,
    mode: PasteTargetMode,
) -> PasteValidationReport {
    let mut errors: Vec<ImportRowError> = Vec::new();
    let mut total_error_count: usize = 0;

    let push_error = |errors: &mut Vec<ImportRowError>,
                      total_error_count: &mut usize,
                      err: ImportRowError| {
        *total_error_count += 1;
        if errors.len() < IMPORT_MAX_COLLECTED_ERRORS {
            errors.push(err);
        }
    };

    let visible_cols: Vec<&ColumnSchema> = visible_col_names
        .iter()
        .filter_map(|name| snapshot.schema.column_by_name(name))
        .collect();

    let start_col_idx = match mode {
        PasteTargetMode::OverwriteFromAnchor { start_col_idx, .. }
        | PasteTargetMode::AppendRows { start_col_idx } => start_col_idx,
    };

    let target_cols: &[&ColumnSchema] = if start_col_idx < visible_cols.len() {
        &visible_cols[start_col_idx..]
    } else {
        &[]
    };

    if target_cols.is_empty() {
        push_error(
            &mut errors,
            &mut total_error_count,
            ImportRowError {
                kind: ImportErrorKind::NoMappedColumns,
                source_line: None,
                column: None,
                raw_value: None,
                expected: Some("at least 1 visible target column".to_string()),
                message: "no visible target columns available for paste".to_string(),
            },
        );
        return PasteValidationReport {
            total_rows: parsed.rows.len(),
            skipped_header: false,
            skipped_formula_cells: 0,
            ignored_overflow_columns: 0,
            total_error_count,
            errors,
            plan: None,
        };
    }

    let skipped_header =
        parsed.rows.len() >= 2 && matches_header_row(&parsed.rows[0].cells, target_cols);
    let data_rows: &[ParsedTsvRow] = if skipped_header {
        &parsed.rows[1..]
    } else {
        &parsed.rows[..]
    };

    let total_rows = data_rows.len();
    if total_rows == 0 {
        push_error(
            &mut errors,
            &mut total_error_count,
            ImportRowError {
                kind: ImportErrorKind::EmptyFile,
                source_line: None,
                column: None,
                raw_value: None,
                expected: Some("at least 1 data row".to_string()),
                message: "clipboard contains no data rows".to_string(),
            },
        );
        return PasteValidationReport {
            total_rows: 0,
            skipped_header,
            skipped_formula_cells: 0,
            ignored_overflow_columns: 0,
            total_error_count,
            errors,
            plan: None,
        };
    }

    if total_rows > MAX_PASTE_ROWS {
        push_error(
            &mut errors,
            &mut total_error_count,
            ImportRowError {
                kind: ImportErrorKind::RowLimitExceeded,
                source_line: None,
                column: None,
                raw_value: Some(total_rows.to_string()),
                expected: Some(format!("<= {MAX_PASTE_ROWS} rows")),
                message: format!(
                    "clipboard row count ({total_rows}) exceeds limit of {MAX_PASTE_ROWS}"
                ),
            },
        );
        return PasteValidationReport {
            total_rows,
            skipped_header,
            skipped_formula_cells: 0,
            ignored_overflow_columns: 0,
            total_error_count,
            errors,
            plan: None,
        };
    }

    let mut ignored_overflow_columns: usize = 0;
    let mut skipped_formula_cells: usize = 0;
    let mut target_cell_count: usize = 0;

    // Pre-scan cell counts and overflow columns so >50,000 cell pastes fail fast.
    for row in data_rows {
        if row.cells.len() > target_cols.len() {
            ignored_overflow_columns =
                ignored_overflow_columns.max(row.cells.len() - target_cols.len());
        }
        let usable = row.cells.len().min(target_cols.len());
        for col in &target_cols[..usable] {
            if col.is_virtual() || RESERVED_COLUMNS.contains(&col.name.as_str()) {
                skipped_formula_cells += 1;
            } else {
                target_cell_count += 1;
            }
        }
    }

    if target_cell_count == 0 {
        let kind = if skipped_formula_cells > 0 {
            ImportErrorKind::AllTargetColumnsReadOnly
        } else {
            ImportErrorKind::NoMappedColumns
        };
        push_error(
            &mut errors,
            &mut total_error_count,
            ImportRowError {
                kind,
                source_line: None,
                column: None,
                raw_value: None,
                expected: Some("at least 1 writable physical column".to_string()),
                message: if skipped_formula_cells > 0 {
                    "target paste range contains only read-only formula columns".to_string()
                } else {
                    "no writable target cells in paste range".to_string()
                },
            },
        );
        return PasteValidationReport {
            total_rows,
            skipped_header,
            skipped_formula_cells,
            ignored_overflow_columns,
            total_error_count,
            errors,
            plan: None,
        };
    }

    if target_cell_count > MAX_PASTE_CELLS {
        push_error(
            &mut errors,
            &mut total_error_count,
            ImportRowError {
                kind: ImportErrorKind::CellLimitExceeded,
                source_line: None,
                column: None,
                raw_value: Some(target_cell_count.to_string()),
                expected: Some(format!("<= {MAX_PASTE_CELLS} cells")),
                message: format!(
                    "clipboard cell count ({target_cell_count}) exceeds limit of {MAX_PASTE_CELLS}"
                ),
            },
        );
        return PasteValidationReport {
            total_rows,
            skipped_header,
            skipped_formula_cells,
            ignored_overflow_columns,
            total_error_count,
            errors,
            plan: None,
        };
    }

    let default_values = build_default_row_values(&snapshot.schema, None);
    let mut updates: Vec<PlannedPasteUpdate> = Vec::new();
    let mut inserts: Vec<PlannedPasteInsert> = Vec::new();
    let visible_count = snapshot.visible_count();

    for (data_idx, row) in data_rows.iter().enumerate() {
        let existing_row: Option<&RowData> = match mode {
            PasteTargetMode::OverwriteFromAnchor { anchor_row_ix, .. } => {
                let target_vis_ix = anchor_row_ix.saturating_add(data_idx);
                if target_vis_ix < visible_count {
                    snapshot
                        .visible_row(target_vis_ix)
                        .and_then(|vis| snapshot.row(vis.row_id))
                } else {
                    None
                }
            }
            PasteTargetMode::AppendRows { .. } => None,
        };

        let usable = row.cells.len().min(target_cols.len());
        let mut patch: BTreeMap<String, CellValue> = BTreeMap::new();

        for (cell_idx, col) in target_cols[..usable].iter().enumerate() {
            if col.is_virtual() || RESERVED_COLUMNS.contains(&col.name.as_str()) {
                continue;
            }
            let raw_str = &row.cells[cell_idx];
            match CellValue::parse_from_input(&col.name, col.col_type, raw_str, &col.options) {
                Ok(val) => {
                    patch.insert(col.name.clone(), val);
                }
                Err(err) => {
                    let (expected, detail) = match err {
                        CoreError::InvalidValue {
                            expected, detail, ..
                        } => (Some(expected), detail),
                        other => (None, other.to_string()),
                    };
                    push_error(
                        &mut errors,
                        &mut total_error_count,
                        ImportRowError {
                            kind: ImportErrorKind::InvalidCellValue,
                            source_line: Some(row.source_line),
                            column: Some(col.display_name.clone()),
                            raw_value: Some(raw_str.clone()),
                            expected,
                            message: detail,
                        },
                    );
                }
            }
        }

        if let Some(existing) = existing_row {
            if !patch.is_empty() {
                let mut old_values = BTreeMap::new();
                for col_name in patch.keys() {
                    let old_val = existing
                        .values
                        .get(col_name)
                        .cloned()
                        .unwrap_or(CellValue::Null);
                    old_values.insert(col_name.clone(), old_val);
                }
                updates.push(PlannedPasteUpdate {
                    row_id: existing.id,
                    expected_row_version: existing.row_version,
                    patch,
                    old_values,
                });
            }
        } else {
            let mut values = default_values.clone();
            for (k, v) in patch {
                values.insert(k, v);
            }
            inserts.push(PlannedPasteInsert {
                source_line: row.source_line,
                values,
            });
        }
    }

    let plan = if total_error_count == 0 && (!updates.is_empty() || !inserts.is_empty()) {
        Some(PasteCommitPlan {
            updates,
            inserts,
            skipped_header,
            skipped_formula_cells,
            ignored_overflow_columns,
            target_cell_count,
        })
    } else {
        None
    };

    PasteValidationReport {
        total_rows,
        skipped_header,
        skipped_formula_cells,
        ignored_overflow_columns,
        total_error_count,
        errors,
        plan,
    }
}

/// Apply a validated [`PasteCommitPlan`] locally onto an in-memory [`TableSnapshot`]
/// (`DemoInMemory` backend), advancing `next_id` for every appended row.
pub fn apply_paste_plan_local(
    snapshot: &mut TableSnapshot,
    next_id: &mut RowId,
    plan: &PasteCommitPlan,
) -> PasteCommitResult {
    let now = Utc::now();
    let mut updated_rows = Vec::with_capacity(plan.updates.len());
    for upd in &plan.updates {
        if let Some(row) = snapshot.rows.get_mut(&upd.row_id) {
            for (k, v) in &upd.patch {
                row.values.insert(k.clone(), v.clone());
            }
            row.row_version += 1;
            row.updated_at = now;
            row.sync_system_timestamps(&snapshot.schema);
            updated_rows.push(row.clone());
        }
    }

    let min_next = snapshot.rows.keys().copied().max().unwrap_or(0) + 1;
    if *next_id < min_next {
        *next_id = min_next;
    }
    let mut next_root_sort = snapshot
        .rows
        .values()
        .filter(|r| r.parent_id.is_none())
        .map(|r| r.sort_order)
        .fold(0.0_f64, f64::max);

    let mut inserted_rows = Vec::with_capacity(plan.inserts.len());
    for ins in &plan.inserts {
        let id = *next_id;
        *next_id += 1;
        next_root_sort += SORT_ORDER_STEP;
        let mut row = RowData {
            id,
            parent_id: None,
            sort_order: next_root_sort,
            row_version: 1,
            created_at: now,
            updated_at: now,
            values: ins.values.clone(),
        };
        row.sync_system_timestamps(&snapshot.schema);
        snapshot.rows.insert(id, row.clone());
        inserted_rows.push(row);
    }

    snapshot.rebuild_index();

    PasteCommitResult {
        table: snapshot.schema.name.clone(),
        batch_id: format!("local-paste-{}", now.timestamp_millis()),
        updated_rows,
        inserted_rows,
        trigger_warnings: Vec::new(),
    }
}
