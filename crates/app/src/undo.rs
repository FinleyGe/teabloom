use std::collections::HashMap;

use teabloom_core::{CellValue, ChildDeletePolicy, RowData, RowId};

pub const MAX_UNDO_DEPTH: usize = 100;

/// Reversible mutation recorded for per-table Undo / Redo.
#[derive(Debug, Clone)]
pub struct BatchRowMove {
    pub row_id: RowId,
    pub old_parent_id: Option<RowId>,
    pub old_sort_order: f64,
    pub new_parent_id: Option<RowId>,
    pub new_sort_order: f64,
}

#[derive(Debug, Clone)]
pub enum UndoEntry {
    CellEdit {
        row_id: RowId,
        col_name: String,
        old_value: CellValue,
        new_value: CellValue,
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
}

impl UndoEntry {
    pub fn label(&self) -> &'static str {
        match self {
            Self::CellEdit { .. } => "cell edit",
            Self::RowCreated { .. } => "add row",
            Self::RowsDeleted { .. } => "delete row",
            Self::RowMoved { .. } => "move row",
            Self::BatchCellEdit { .. } => "batch edit",
            Self::BatchRowsCreated { is_import, .. } => {
                if *is_import {
                    "import rows"
                } else {
                    "duplicate rows"
                }
            }
            Self::BatchRowsDeleted { .. } => "batch delete",
            Self::BatchRowsMoved { .. } => "batch move",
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
}
