use std::collections::{BTreeMap, HashMap};

use teabloom_core::{CellValue, ChildDeletePolicy, RowData, RowId, TableSchema};

pub const MAX_UNDO_DEPTH: usize = 100;

/// Compute the physical-column diff `(old_values, new_values)` between two snapshots of the same
/// row. Captures both explicitly edited columns and any columns written by `trigger_formula`.
pub fn diff_row_physical_values(
    schema: &TableSchema,
    old_row: &RowData,
    new_row: &RowData,
) -> (BTreeMap<String, CellValue>, BTreeMap<String, CellValue>) {
    let mut old_values = BTreeMap::new();
    let mut new_values = BTreeMap::new();
    for col in &schema.columns {
        if col.is_virtual() {
            continue;
        }
        let old_v = old_row.get(&col.name);
        let new_v = new_row.get(&col.name);
        if old_v != new_v {
            old_values.insert(col.name.clone(), old_v.clone());
            new_values.insert(col.name.clone(), new_v.clone());
        }
    }
    (old_values, new_values)
}

/// Build the minimal [`UndoEntry`] capturing all physical-column changes between `old_row` and
/// `new_row` (`CellEdit` for 1 changed column, `RowFieldsEdit` for 2+ changed columns).
pub fn build_row_undo_entry(
    schema: &TableSchema,
    old_row: &RowData,
    new_row: &RowData,
) -> Option<UndoEntry> {
    let (old_values, new_values) = diff_row_physical_values(schema, old_row, new_row);
    if old_values.is_empty() {
        return None;
    }
    if old_values.len() == 1 {
        let (col_name, old_value) = old_values.into_iter().next()?;
        let new_value = new_values
            .into_iter()
            .next()
            .map(|(_, v)| v)
            .unwrap_or(CellValue::Null);
        Some(UndoEntry::CellEdit {
            row_id: new_row.id,
            col_name,
            old_value,
            new_value,
        })
    } else {
        Some(UndoEntry::RowFieldsEdit {
            row_id: new_row.id,
            old_values,
            new_values,
        })
    }
}

/// Reversible mutation recorded for per-table Undo / Redo.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchRowMove {
    pub row_id: RowId,
    pub old_parent_id: Option<RowId>,
    pub old_sort_order: f64,
    pub new_parent_id: Option<RowId>,
    pub new_sort_order: f64,
}

/// `(row_id, old_values, new_values)` for one overwritten row inside a [`UndoEntry::BatchPaste`].
pub type PasteRowDiff = (
    RowId,
    BTreeMap<String, CellValue>,
    BTreeMap<String, CellValue>,
);

#[derive(Debug, Clone)]
pub enum UndoEntry {
    CellEdit {
        row_id: RowId,
        col_name: String,
        old_value: CellValue,
        new_value: CellValue,
    },
    /// Atomic multi-column update on a single row (e.g., Gantt bar drag updating start + end dates).
    RowFieldsEdit {
        row_id: RowId,
        old_values: BTreeMap<String, CellValue>,
        new_values: BTreeMap<String, CellValue>,
    },
    RowCreated {
        row: RowData,
    },
    RowsDeleted {
        policy: ChildDeletePolicy,
        /// Deleted rows in parent-before-child order so restoring preserves hierarchy and original IDs.
        deleted_rows: Vec<RowData>,
        /// For `ChildDeletePolicy::Reparent`: `(child_id, old_parent_id, new_parent_id)`.
        reparented_children: Vec<(RowId, Option<RowId>, Option<RowId>)>,
    },
    RowMoved {
        row_id: RowId,
        old_parent_id: Option<RowId>,
        old_sort_order: f64,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
    },
    BatchCellEdit {
        col_name: String,
        /// `(row_id, old_value, new_value)`
        changes: Vec<(RowId, CellValue, CellValue)>,
    },
    /// Multi-row, multi-column batch edit (e.g., batch edit / fill handle that also fired triggers).
    BatchRowFieldsEdit {
        /// `(row_id, old_values, new_values)` across all affected physical columns.
        changes: Vec<PasteRowDiff>,
    },
    BatchRowsCreated {
        rows: Vec<RowData>,
        is_import: bool,
    },
    BatchRowsDeleted {
        policy: ChildDeletePolicy,
        /// Top-level target root IDs deleted in order (used for Redo).
        root_ids: Vec<RowId>,
        /// All deleted rows in parent-before-child order (used for Undo restore).
        deleted_rows: Vec<RowData>,
        /// For `ChildDeletePolicy::Reparent`: `(child_id, old_parent_id, new_parent_id)`.
        reparented_children: Vec<(RowId, Option<RowId>, Option<RowId>)>,
    },
    BatchRowsMoved {
        moves: Vec<BatchRowMove>,
    },
    BatchPaste {
        /// `(row_id, old_values, new_values)` for overwritten existing rows.
        updated_cells: Vec<PasteRowDiff>,
        /// Newly appended rows (with their assigned IDs for atomic Undo delete & Redo restore).
        inserted_rows: Vec<RowData>,
    },
}

impl UndoEntry {
    pub fn label(&self) -> &'static str {
        match self {
            Self::CellEdit { .. } => "cell edit",
            Self::RowFieldsEdit { .. } => "edit row",
            Self::RowCreated { .. } => "add row",
            Self::RowsDeleted { .. } => "delete row",
            Self::RowMoved { .. } => "move row",
            Self::BatchCellEdit { .. } | Self::BatchRowFieldsEdit { .. } => "batch edit",
            Self::BatchRowsCreated { is_import, .. } => {
                if *is_import {
                    "import rows"
                } else {
                    "duplicate rows"
                }
            }
            Self::BatchRowsDeleted { .. } => "batch delete",
            Self::BatchRowsMoved { .. } => "batch move",
            Self::BatchPaste { .. } => "paste",
        }
    }
}

#[derive(Debug, Default)]
struct TableUndoHistory {
    undo: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
}

/// Bounded per-table Undo / Redo history manager.
#[derive(Debug, Default)]
pub struct UndoManager {
    by_table: HashMap<String, TableUndoHistory>,
}

impl UndoManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a new user mutation on `table`, clearing any pending redo branch.
    pub fn record(&mut self, table: &str, entry: UndoEntry) {
        let hist = self.by_table.entry(table.to_string()).or_default();
        hist.redo.clear();
        hist.undo.push(entry);
        if hist.undo.len() > MAX_UNDO_DEPTH {
            let overflow = hist.undo.len() - MAX_UNDO_DEPTH;
            hist.undo.drain(0..overflow);
        }
    }

    pub fn pop_undo(&mut self, table: &str) -> Option<UndoEntry> {
        self.by_table.get_mut(table).and_then(|h| h.undo.pop())
    }

    pub fn push_redo(&mut self, table: &str, entry: UndoEntry) {
        let hist = self.by_table.entry(table.to_string()).or_default();
        hist.redo.push(entry);
        if hist.redo.len() > MAX_UNDO_DEPTH {
            let overflow = hist.redo.len() - MAX_UNDO_DEPTH;
            hist.redo.drain(0..overflow);
        }
    }

    pub fn pop_redo(&mut self, table: &str) -> Option<UndoEntry> {
        self.by_table.get_mut(table).and_then(|h| h.redo.pop())
    }

    /// Push back onto the undo stack after a Redo (without clearing remaining redo entries).
    pub fn push_undo_only(&mut self, table: &str, entry: UndoEntry) {
        let hist = self.by_table.entry(table.to_string()).or_default();
        hist.undo.push(entry);
        if hist.undo.len() > MAX_UNDO_DEPTH {
            let overflow = hist.undo.len() - MAX_UNDO_DEPTH;
            hist.undo.drain(0..overflow);
        }
    }

    pub fn can_undo(&self, table: &str) -> bool {
        self.by_table
            .get(table)
            .is_some_and(|h| !h.undo.is_empty())
    }

    pub fn can_redo(&self, table: &str) -> bool {
        self.by_table
            .get(table)
            .is_some_and(|h| !h.redo.is_empty())
    }

    pub fn clear_table(&mut self, table: &str) {
        self.by_table.remove(table);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell_edit(id: RowId, old: &str, new: &str) -> UndoEntry {
        UndoEntry::CellEdit {
            row_id: id,
            col_name: "title".to_string(),
            old_value: CellValue::Text(old.to_string()),
            new_value: CellValue::Text(new.to_string()),
        }
    }

    #[test]
    fn record_undo_redo_and_branch_reset() {
        let mut mgr = UndoManager::new();
        assert!(!mgr.can_undo("tasks"));
        assert!(!mgr.can_redo("tasks"));

        mgr.record("tasks", cell_edit(1, "A", "B"));
        mgr.record("tasks", cell_edit(1, "B", "C"));
        assert!(mgr.can_undo("tasks"));
        assert!(!mgr.can_redo("tasks"));

        let e = mgr.pop_undo("tasks").unwrap();
        mgr.push_redo("tasks", e);
        assert!(mgr.can_undo("tasks"));
        assert!(mgr.can_redo("tasks"));

        // Recording a new edit clears the redo stack.
        mgr.record("tasks", cell_edit(1, "B", "D"));
        assert!(!mgr.can_redo("tasks"));
    }

    #[test]
    fn enforces_max_depth_and_isolates_tables() {
        let mut mgr = UndoManager::new();
        for i in 0..(MAX_UNDO_DEPTH + 25) {
            mgr.record("a", cell_edit(i as i64, "x", "y"));
        }
        mgr.record("b", cell_edit(1, "1", "2"));

        let mut popped = 0;
        while mgr.pop_undo("a").is_some() {
            popped += 1;
        }
        assert_eq!(popped, MAX_UNDO_DEPTH);
        assert!(mgr.can_undo("b"));

        mgr.clear_table("b");
        assert!(!mgr.can_undo("b"));
    }

    #[test]
    fn batch_paste_undo_redo_lifecycle() {
        let mut mgr = UndoManager::new();
        let entry = UndoEntry::BatchPaste {
            updated_cells: vec![(
                1,
                BTreeMap::from([("title".to_string(), CellValue::Text("Old".to_string()))]),
                BTreeMap::from([("title".to_string(), CellValue::Text("New".to_string()))]),
            )],
            inserted_rows: Vec::new(),
        };
        assert_eq!(entry.label(), "paste");
        mgr.record("items", entry);
        assert!(mgr.can_undo("items"));
        let popped = mgr.pop_undo("items").expect("pop paste");
        assert_eq!(popped.label(), "paste");
        mgr.push_redo("items", popped);
        assert!(mgr.can_redo("items"));
    }
}
