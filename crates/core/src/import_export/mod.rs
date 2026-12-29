pub mod csv;
pub mod json;
pub mod planner;
pub mod tsv;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::model::{ColumnSchema, RowData, RowId};
use crate::tree::TableSnapshot;

pub use planner::{apply_import_plan_local, auto_map_columns, validate_and_plan_import};
pub use tsv::{
    MAX_PASTE_BYTES, MAX_PASTE_CELLS, MAX_PASTE_ROWS, ParsedTsvGrid, ParsedTsvRow,
    PasteCommitPlan, PasteCommitResult, PasteTargetMode, PasteUndoRedoResult,
    PasteValidationReport, PlannedPasteInsert, PlannedPasteUpdate, apply_paste_plan_local,
    parse_tsv_clipboard, validate_and_plan_tsv_paste,
};

/// Hard file-size guardrail for desktop CSV/JSON import (10 MiB).
pub const MAX_IMPORT_BYTES: usize = 10 * 1024 * 1024;
/// Hard row-count guardrail for single-transaction desktop CSV/JSON import.
pub const MAX_IMPORT_ROWS: usize = 5_000;
/// Number of sample rows displayed in the import preview sheet.
pub const IMPORT_PREVIEW_SAMPLE_ROWS: usize = 5;
/// Maximum number of validation errors shown inline in the import sheet.
pub const IMPORT_MAX_DISPLAY_ERRORS: usize = 20;
/// Maximum number of validation errors retained in memory during pre-validation.
pub const IMPORT_MAX_COLLECTED_ERRORS: usize = 100;
/// Standard UTF-8 Byte Order Mark prepended to exported CSV files for Excel compatibility.
pub const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataFileFormat {
    Csv,
    Json,
}

impl DataFileFormat {
    pub fn audit_detail(self) -> &'static str {
        match self {
            Self::Csv => "import_csv",
            Self::Json => "import_json",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Csv => "CSV",
            Self::Json => "JSON",
        }
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.trim().to_ascii_lowercase();
        match ext.as_str() {
            "csv" => Some(Self::Csv),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportScope {
    /// Follow the active view's filter, sort, and (optionally) visible column order.
    CurrentView,
    /// Export every row and column in natural schema / tree order.
    AllRows,
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub format: DataFileFormat,
    pub scope: ExportScope,
    pub include_formulas: bool,
    pub include_hierarchy: bool,
    pub exclude_hidden_columns: bool,
    pub visible_columns: Vec<String>,
    pub utf8_bom: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            format: DataFileFormat::Csv,
            scope: ExportScope::CurrentView,
            include_formulas: true,
            include_hierarchy: false,
            exclude_hidden_columns: true,
            visible_columns: Vec::new(),
            utf8_bom: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExportOutput {
    pub bytes: Vec<u8>,
    pub row_count: usize,
    pub column_count: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ImportRawCell {
    Csv(String),
    Json(serde_json::Value),
}

impl ImportRawCell {
    pub fn preview_string(&self) -> String {
        match self {
            Self::Csv(s) => s.clone(),
            Self::Json(v) => match v {
                serde_json::Value::Null => String::new(),
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Bool(b) => b.to_string(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Array(arr) => {
                    if arr.iter().all(|item| item.is_string()) {
                        arr.iter()
                            .filter_map(|item| item.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    } else {
                        v.to_string()
                    }
                }
                other => other.to_string(),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParsedImportRow {
    /// 1-based physical line number in CSV (accounting for header and quoted newlines),
    /// or 1-based element index in JSON array.
    pub source_line: usize,
    pub cells: Vec<ImportRawCell>,
}

#[derive(Debug, Clone)]
pub struct ParsedImportTable {
    pub format: DataFileFormat,
    pub headers: Vec<String>,
    pub rows: Vec<ParsedImportRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ImportColumnTarget {
    Ignore,
    Column(String),
    SourceId,
    SourceParentId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportColumnMapping {
    pub source_index: usize,
    pub source_header: String,
    pub target: ImportColumnTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportMappingConfig {
    pub restore_hierarchy: bool,
    pub mappings: Vec<ImportColumnMapping>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportErrorKind {
    FileTooLarge,
    RowLimitExceeded,
    CellLimitExceeded,
    InvalidUtf8,
    ParseSyntax,
    EmptyFile,
    DuplicateTargetMapping,
    ReadOnlyOrReservedTarget,
    AllTargetColumnsReadOnly,
    NoMappedColumns,
    MissingHierarchyColumn,
    InvalidCellValue,
    InvalidSourceId,
    DuplicateSourceId,
    DanglingParentId,
    HierarchyCycle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRowError {
    pub kind: ImportErrorKind,
    pub source_line: Option<usize>,
    pub column: Option<String>,
    pub raw_value: Option<String>,
    pub expected: Option<String>,
    pub message: String,
}

impl fmt::Display for ImportRowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(line) = self.source_line {
            write!(f, "Line {line}: ")?;
        }
        if let Some(col) = &self.column {
            write!(f, "[{col}] ")?;
        }
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ImportRowError {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedImportRow {
    pub source_line: usize,
    pub source_key: Option<String>,
    pub parent_source_key: Option<String>,
    pub depth: u16,
    pub values: BTreeMap<String, crate::model::CellValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportCommitPlan {
    pub restore_hierarchy: bool,
    /// Rows arranged in topological parent-before-child order, preserving source file order
    /// among siblings under the same parent.
    pub rows: Vec<PlannedImportRow>,
}

#[derive(Debug, Clone)]
pub struct ImportValidationReport {
    pub total_rows: usize,
    pub valid_rows: usize,
    pub total_error_count: usize,
    pub errors: Vec<ImportRowError>,
    /// Strict all-or-nothing (1A) invariant: `Some` if and only if `total_error_count == 0`
    /// and `total_rows > 0`.
    pub plan: Option<ImportCommitPlan>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportCommitResult {
    pub table: String,
    pub batch_id: String,
    pub inserted_count: usize,
    pub inserted_rows: Vec<RowData>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trigger_warnings: Vec<crate::formula::TriggerWarning>,
}

/// Export a `TableSnapshot` to CSV or JSON bytes according to `options`.
pub fn export_snapshot_to_bytes(
    snapshot: &TableSnapshot,
    options: &ExportOptions,
) -> Result<ExportOutput> {
    let columns = resolve_export_columns(snapshot, options);
    let row_ids = resolve_export_row_ids(snapshot, options);

    match options.format {
        DataFileFormat::Csv => csv::export_csv(snapshot, &columns, &row_ids, options),
        DataFileFormat::Json => json::export_json(snapshot, &columns, &row_ids, options),
    }
}

/// Parse raw UTF-8 CSV or JSON bytes into an intermediate `ParsedImportTable`.
pub fn parse_import_bytes(
    bytes: &[u8],
    format: DataFileFormat,
) -> std::result::Result<ParsedImportTable, ImportRowError> {
    if bytes.len() > MAX_IMPORT_BYTES {
        return Err(ImportRowError {
            kind: ImportErrorKind::FileTooLarge,
            source_line: None,
            column: None,
            raw_value: Some(format!("{} bytes", bytes.len())),
            expected: Some(format!("<= {MAX_IMPORT_BYTES} bytes (10 MiB)")),
            message: format!(
                "file size ({} bytes) exceeds 10 MiB limit",
                bytes.len()
            ),
        });
    }

    let text = std::str::from_utf8(bytes).map_err(|err| ImportRowError {
        kind: ImportErrorKind::InvalidUtf8,
        source_line: None,
        column: None,
        raw_value: None,
        expected: Some("UTF-8".to_string()),
        message: format!("file is not valid UTF-8: {err}"),
    })?;

    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    match format {
        DataFileFormat::Csv => csv::parse_csv_str(text),
        DataFileFormat::Json => json::parse_json_str(text),
    }
}

pub(crate) fn resolve_export_columns<'a>(
    snapshot: &'a TableSnapshot,
    options: &ExportOptions,
) -> Vec<&'a ColumnSchema> {
    let use_visible = options.scope == ExportScope::CurrentView
        && options.exclude_hidden_columns
        && !options.visible_columns.is_empty();

    let mut cols = Vec::new();
    if use_visible {
        let mut seen = HashSet::new();
        for name in &options.visible_columns {
            if let Some(col) = snapshot.schema.column_by_name(name)
                && (!col.is_formula || options.include_formulas)
                && seen.insert(col.id)
            {
                cols.push(col);
            }
        }
    } else {
        for col in &snapshot.schema.columns {
            if !col.is_formula || options.include_formulas {
                cols.push(col);
            }
        }
    }
    cols
}

pub(crate) fn resolve_export_row_ids(
    snapshot: &TableSnapshot,
    options: &ExportOptions,
) -> Vec<RowId> {
    match options.scope {
        ExportScope::CurrentView => {
            if snapshot.is_grouped() {
                snapshot.matched_row_ids.clone()
            } else {
                snapshot
                    .tree
                    .visible_rows
                    .iter()
                    .map(|vr| vr.row_id)
                    .collect()
            }
        }
        ExportScope::AllRows => {
            if !snapshot.schema.tree_enabled {
                let mut rows: Vec<&RowData> = snapshot.rows.values().collect();
                rows.sort_by(|a, b| {
                    a.sort_order
                        .total_cmp(&b.sort_order)
                        .then_with(|| a.id.cmp(&b.id))
                });
                return rows.into_iter().map(|r| r.id).collect();
            }

            // Full pre-order DFS of the entire tree (independent of collapse/filter/flat_mode)
            // so exported files always list parents before children in natural sibling order.
            let mut children_by_parent: HashMap<Option<RowId>, Vec<&RowData>> = HashMap::new();
            for row in snapshot.rows.values() {
                let effective_parent = row
                    .parent_id
                    .filter(|pid| *pid != row.id && snapshot.rows.contains_key(pid));
                children_by_parent
                    .entry(effective_parent)
                    .or_default()
                    .push(row);
            }
            for siblings in children_by_parent.values_mut() {
                siblings.sort_by(|a, b| {
                    a.sort_order
                        .total_cmp(&b.sort_order)
                        .then_with(|| a.id.cmp(&b.id))
                });
            }

            let mut out = Vec::with_capacity(snapshot.rows.len());
            let mut visited = HashSet::with_capacity(snapshot.rows.len());

            fn dfs(
                parent_id: Option<RowId>,
                children_by_parent: &HashMap<Option<RowId>, Vec<&RowData>>,
                visited: &mut HashSet<RowId>,
                out: &mut Vec<RowId>,
            ) {
                if let Some(children) = children_by_parent.get(&parent_id) {
                    for row in children {
                        if visited.insert(row.id) {
                            out.push(row.id);
                            dfs(Some(row.id), children_by_parent, visited, out);
                        }
                    }
                }
            }

            dfs(None, &children_by_parent, &mut visited, &mut out);

            // Cycle-safe fallback for any unreachable nodes.
            if out.len() < snapshot.rows.len() {
                let mut remaining: Vec<&RowData> = snapshot
                    .rows
                    .values()
                    .filter(|r| !visited.contains(&r.id))
                    .collect();
                remaining.sort_by(|a, b| {
                    a.sort_order
                        .total_cmp(&b.sort_order)
                        .then_with(|| a.id.cmp(&b.id))
                });
                for row in remaining {
                    if visited.insert(row.id) {
                        out.push(row.id);
                        dfs(Some(row.id), &children_by_parent, &mut visited, &mut out);
                    }
                }
            }
            out
        }
    }
}
