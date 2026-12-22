use std::collections::{BTreeMap, HashMap};

use teabloom_core::{CellValue, RowData, RowId, TableSchema};

/// Action returned by [`RowWriteCoordinator::enqueue`] telling the caller whether to dispatch
/// a PostgreSQL `update_row` immediately or wait for the in-flight request to finish.
#[derive(Debug, Clone, PartialEq)]
pub enum WriteDispatch {
    /// No write is currently in flight for `(table, row_id)` — dispatch immediately.
    SendNow(Box<QueuedRowWrite>),
    /// A write is already in flight for `(table, row_id)` — edit was coalesced into the queue
    /// and will automatically drain with the committed `row_version` once the in-flight write returns.
    Coalesced,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueuedRowWrite {
    pub schema: TableSchema,
    pub table_name: String,
    pub row_id: RowId,
    pub expected_version: i64,
    pub patch: BTreeMap<String, CellValue>,
    /// Pre-mutation row snapshot (used to revert if the DB write fails).
    pub fallback_row: RowData,
    /// `(col_name, old_value, new_value)` entries for Undo recording once committed.
    pub undo_changes: Vec<(String, CellValue, CellValue)>,
}

#[derive(Debug, Clone)]
struct PendingBuffer {
    schema: TableSchema,
    patch: BTreeMap<String, CellValue>,
    undo_changes: Vec<(String, CellValue, CellValue)>,
}

/// Serializes optimistic cell updates per `(table_name, row_id)` so rapid clicks in the same
/// session (e.g. toggling a checkbox multiple times before PostgreSQL replies) never race with
/// their own stale `expected_row_version` and trigger false `VersionConflict` errors.
///
/// Real conflicts from *other* sessions or MCP remain strictly detected because the first
/// in-flight request still asserts the last confirmed DB `row_version`.
#[derive(Debug, Default)]
pub struct RowWriteCoordinator {
    in_flight: HashMap<(String, RowId), i64>,
    queued: HashMap<(String, RowId), PendingBuffer>,
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
impl RowWriteCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// True if `(table, row_id)` currently has an in-flight DB write or queued follow-up edits.
    /// Used to prevent stale `LISTEN/NOTIFY` refreshes from clobbering newer optimistic UI state.
    pub fn has_pending(&self, table: &str, row_id: RowId) -> bool {
        let key = (table.to_string(), row_id);
        self.in_flight.contains_key(&key) || self.queued.contains_key(&key)
    }

    /// True if any table/row currently has an in-flight DB write or queued follow-up edits.
    pub fn has_any_pending(&self) -> bool {
        !self.in_flight.is_empty() || !self.queued.is_empty()
    }

    /// Columns currently buffered in the queue for `(table, row_id)` (not yet sent to PG).
    pub fn queued_columns(&self, table: &str, row_id: RowId) -> Option<&BTreeMap<String, CellValue>> {
        self.queued
            .get(&(table.to_string(), row_id))
            .map(|b| &b.patch)
    }

    /// Enqueue a single-column cell mutation for `(table, row_id)`.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue(
        &mut self,
        schema: TableSchema,
        row_id: RowId,
        col_name: String,
        old_value: CellValue,
        new_value: CellValue,
        prev_row: RowData,
    ) -> WriteDispatch {
        let table_name = schema.name.clone();
        let key = (table_name.clone(), row_id);

        if self.in_flight.contains_key(&key) {
            let entry = self.queued.entry(key).or_insert_with(|| PendingBuffer {
                schema,
                patch: BTreeMap::new(),
                undo_changes: Vec::new(),
            });
            entry.patch.insert(col_name.clone(), new_value.clone());
            // Collapse repeated edits to the same column in the buffer while preserving original old_value.
            if let Some(existing) = entry.undo_changes.iter_mut().find(|(c, _, _)| c == &col_name) {
                existing.2 = new_value;
            } else if old_value != new_value {
                entry.undo_changes.push((col_name, old_value, new_value));
            }
            return WriteDispatch::Coalesced;
        }

        let expected_version = prev_row.row_version;
        self.in_flight.insert(key, expected_version);
        let mut patch = BTreeMap::new();
        patch.insert(col_name.clone(), new_value.clone());
        let undo_changes = if old_value != new_value {
            vec![(col_name, old_value, new_value)]
        } else {
            Vec::new()
        };
        WriteDispatch::SendNow(Box::new(QueuedRowWrite {
            schema,
            table_name,
            row_id,
            expected_version,
            patch,
            fallback_row: prev_row,
            undo_changes,
        }))
    }

    /// Mark the in-flight write for `(table, committed_row.id)` as succeeded and, if follow-up edits
    /// were queued while it was running, promote them into the next in-flight write using
    /// `committed_row.row_version`.
    ///
    /// Also returns a merged row suitable for upserting into the local UI snapshot without
    /// clobbering any queued optimistic column values.
    pub fn on_commit_ok(
        &mut self,
        table: &str,
        committed_row: &RowData,
    ) -> (RowData, Option<QueuedRowWrite>) {
        let key = (table.to_string(), committed_row.id);
        self.in_flight.remove(&key);

        let Some(buf) = self.queued.remove(&key) else {
            return (committed_row.clone(), None);
        };

        // Filter out columns whose queued value already matches what PostgreSQL just committed
        // (e.g. rapid `false -> true -> false -> true` where DB already settled on `true`).
        let mut effective_patch = BTreeMap::new();
        let mut effective_undo = Vec::new();
        for (col, desired) in buf.patch {
            let db_val = committed_row.get(&col);
            if db_val != &desired {
                effective_undo.push((col.clone(), db_val.clone(), desired.clone()));
                effective_patch.insert(col, desired);
            }
        }

        if effective_patch.is_empty() {
            return (committed_row.clone(), None);
        }

        let mut merged_for_ui = committed_row.clone();
        for (col, val) in &effective_patch {
            merged_for_ui.values.insert(col.clone(), val.clone());
        }

        let next_expected = committed_row.row_version;
        self.in_flight.insert(key, next_expected);
        let next_write = QueuedRowWrite {
            schema: buf.schema,
            table_name: table.to_string(),
            row_id: committed_row.id,
            expected_version: next_expected,
            patch: effective_patch,
            fallback_row: committed_row.clone(),
            undo_changes: effective_undo,
        };
        (merged_for_ui, Some(next_write))
    }

    /// Mark the in-flight write as failed/conflicted and drop any queued follow-up edits for that
    /// row so the UI cleanly reverts to the server state.
    pub fn on_commit_err(&mut self, table: &str, row_id: RowId) {
        let key = (table.to_string(), row_id);
        self.in_flight.remove(&key);
        self.queued.remove(&key);
    }

    /// Clear all tracking state for a table (e.g. when reconnecting or dropping a table).
    pub fn clear_all(&mut self) {
        self.in_flight.clear();
        self.queued.clear();
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use teabloom_core::{ColType, ColumnOptions, ColumnSchema};

    use super::*;

    fn test_schema() -> TableSchema {
        TableSchema {
            id: 1,
            name: "todos".to_string(),
            display_name: "Todos".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "done".to_string(),
                    display_name: "Done".to_string(),
                    col_type: ColType::Boolean,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                    width_px: 80.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "status".to_string(),
                    display_name: "Status".to_string(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 1,
                },
            ],
        }
    }

    fn row_v(version: i64, done: bool, status: &str) -> RowData {
        let now = Utc::now();
        RowData {
            id: 4,
            parent_id: None,
            sort_order: 1000.0,
            row_version: version,
            values: BTreeMap::from([
                ("done".into(), CellValue::Boolean(done)),
                ("status".into(), CellValue::Text(status.into())),
            ]),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn rapid_checkbox_toggles_serialize_and_advance_expected_version() {
        let mut coord = RowWriteCoordinator::new();
        let schema = test_schema();

        // Click 1: false -> true at v17 dispatches immediately with expected_version = 17.
        let d1 = coord.enqueue(
            schema.clone(),
            4,
            "done".into(),
            CellValue::Boolean(false),
            CellValue::Boolean(true),
            row_v(17, false, "Doing"),
        );
        match d1 {
            WriteDispatch::SendNow(w) => {
                assert_eq!(w.expected_version, 17);
                assert_eq!(w.patch.get("done"), Some(&CellValue::Boolean(true)));
            }
            WriteDispatch::Coalesced => panic!("first write must dispatch immediately"),
        }
        assert!(coord.has_pending("todos", 4));

        // Click 2 (before PG replies): true -> false coalesces instead of sending a conflicting v17 write.
        let d2 = coord.enqueue(
            schema,
            4,
            "done".into(),
            CellValue::Boolean(true),
            CellValue::Boolean(false),
            row_v(17, true, "Doing"),
        );
        assert_eq!(d2, WriteDispatch::Coalesced);

        // PG finishes Click 1 -> returns v18 (done = true).
        // Coordinator must preserve UI optimistic `done = false` and drain Click 2 with expected_version = 18!
        let committed_v18 = row_v(18, true, "Doing");
        let (ui_row, next) = coord.on_commit_ok("todos", &committed_v18);
        assert_eq!(ui_row.row_version, 18);
        assert_eq!(ui_row.get("done"), &CellValue::Boolean(false));
        let next = next.expect("queued false toggle must drain as follow-up write");
        assert_eq!(next.expected_version, 18);
        assert_eq!(next.patch.get("done"), Some(&CellValue::Boolean(false)));

        // PG finishes Click 2 -> returns v19 (done = false). Queue is now empty.
        let committed_v19 = row_v(19, false, "Doing");
        let (final_ui, next2) = coord.on_commit_ok("todos", &committed_v19);
        assert_eq!(final_ui.row_version, 19);
        assert_eq!(final_ui.get("done"), &CellValue::Boolean(false));
        assert!(next2.is_none());
        assert!(!coord.has_pending("todos", 4));
    }

    #[test]
    fn rapid_roundtrip_toggles_skip_redundant_followup_write() {
        let mut coord = RowWriteCoordinator::new();
        let schema = test_schema();

        // Click 1: false -> true (sent at v17)
        let _ = coord.enqueue(
            schema.clone(),
            4,
            "done".into(),
            CellValue::Boolean(false),
            CellValue::Boolean(true),
            row_v(17, false, "Doing"),
        );
        // Click 2: true -> false (coalesced)
        let _ = coord.enqueue(
            schema.clone(),
            4,
            "done".into(),
            CellValue::Boolean(true),
            CellValue::Boolean(false),
            row_v(17, true, "Doing"),
        );
        // Click 3: false -> true (coalesced back to true)
        let _ = coord.enqueue(
            schema,
            4,
            "done".into(),
            CellValue::Boolean(false),
            CellValue::Boolean(true),
            row_v(17, false, "Doing"),
        );

        // When Click 1 commits v18 with done=true, desired state already matches DB -> no extra RPC!
        let (ui_row, next) = coord.on_commit_ok("todos", &row_v(18, true, "Doing"));
        assert_eq!(ui_row.row_version, 18);
        assert_eq!(ui_row.get("done"), &CellValue::Boolean(true));
        assert!(next.is_none());
        assert!(!coord.has_pending("todos", 4));
    }

    #[test]
    fn external_conflict_clears_queued_buffer() {
        let mut coord = RowWriteCoordinator::new();
        let schema = test_schema();

        let _ = coord.enqueue(
            schema.clone(),
            4,
            "done".into(),
            CellValue::Boolean(false),
            CellValue::Boolean(true),
            row_v(17, false, "Doing"),
        );
        let _ = coord.enqueue(
            schema,
            4,
            "status".into(),
            CellValue::Text("Doing".into()),
            CellValue::Text("Done".into()),
            row_v(17, true, "Doing"),
        );

        coord.on_commit_err("todos", 4);
        assert!(!coord.has_pending("todos", 4));
    }
}
