//! Active parent-subtree block highlight computation for TreeGrid.
//!
//! Computes the inclusive display-row index span (`root_ix..=end_ix`) of the
//! top-level root block owning the currently focused/selected row(s) in tree
//! views, so that selecting a child (or an expanded parent with visible
//! children) visually groups the entire parent block and separates it cleanly
//! from sibling items below.

use std::collections::HashSet;

use teabloom_core::{RowId, TableSnapshot};

/// Inclusive display-row span of the currently highlighted top-level tree block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveSubtreeBlock {
    /// Display-row index of the top-level root (`depth == 0`) starting this block.
    pub root_ix: usize,
    /// Inclusive display-row index of the last visible descendant in this block.
    /// Always strictly greater than `root_ix` (standalone roots without visible
    /// descendants do not produce a block highlight).
    pub end_ix: usize,
    /// Display-row index of the direct parent of the focused child row, when
    /// single-row focused on a child (`depth > 0`). For depth-1 children this
    /// equals `root_ix`; for depth >= 2 it points to the immediate parent row.
    pub direct_parent_ix: Option<usize>,
    /// Inclusive display-row end index of the direct parent's subtree when the
    /// focused child is nested at `depth >= 2` (so `direct_parent_ix != root_ix`).
    pub direct_parent_end_ix: Option<usize>,
    /// Display-row index of the primary focused row, if visible in this block.
    pub focused_ix: Option<usize>,
}

impl ActiveSubtreeBlock {
    /// O(1) check whether `row_ix` belongs to the highlighted top-level block.
    #[inline]
    pub fn contains(&self, row_ix: usize) -> bool {
        row_ix >= self.root_ix && row_ix <= self.end_ix
    }

    /// O(1) check whether `row_ix` is the top-level root row of this block.
    #[inline]
    pub fn is_root(&self, row_ix: usize) -> bool {
        row_ix == self.root_ix
    }

    /// O(1) check whether `row_ix` is the last visible row of this block.
    #[inline]
    pub fn is_end(&self, row_ix: usize) -> bool {
        row_ix == self.end_ix
    }

    /// O(1) check whether `row_ix` is the direct parent of the focused child row.
    #[inline]
    pub fn is_direct_parent(&self, row_ix: usize) -> bool {
        self.direct_parent_ix == Some(row_ix)
    }

    /// O(1) check whether `row_ix` belongs to the immediate parent sub-block
    /// when a deeply nested (`depth >= 2`) child is focused.
    #[inline]
    pub fn in_direct_parent_subblock(&self, row_ix: usize) -> bool {
        match (self.direct_parent_ix, self.direct_parent_end_ix) {
            (Some(start), Some(end)) => row_ix >= start && row_ix <= end,
            _ => false,
        }
    }
}

/// Resolve the top-level root ancestor `RowId` for `row_id` using `snapshot.rows`.
/// Guards against defensive cycles with a visited-step bound.
fn root_ancestor_id(snapshot: &TableSnapshot, row_id: RowId) -> Option<RowId> {
    let mut cur = row_id;
    let max_hops = snapshot.rows.len().max(1);
    for _ in 0..max_hops {
        let row = snapshot.row(cur)?;
        match row.parent_id {
            Some(pid) if pid != cur && snapshot.rows.contains_key(&pid) => cur = pid,
            _ => return Some(cur),
        }
    }
    Some(cur)
}

/// Find the inclusive `[root_ix, end_ix]` display-row span for the top-level
/// root block containing `target_ix`. Returns `None` if the block has no
/// visible descendants (`end_ix == root_ix`).
fn root_block_bounds_at(snapshot: &TableSnapshot, target_ix: usize) -> Option<(usize, usize)> {
    let target = snapshot.data_row_at(target_ix)?;

    // Walk backward to the nearest depth-0 root row.
    let mut root_ix = target_ix;
    if target.depth > 0 {
        while root_ix > 0 {
            let prev_ix = root_ix - 1;
            if let Some(prev) = snapshot.data_row_at(prev_ix) {
                root_ix = prev_ix;
                if prev.depth == 0 {
                    break;
                }
            } else {
                break;
            }
        }
    }

    let root_depth = snapshot.data_row_at(root_ix)?.depth;
    let total = snapshot.display_count();
    let mut end_ix = root_ix;
    let mut i = root_ix + 1;
    while i < total {
        match snapshot.data_row_at(i) {
            Some(vis) if vis.depth > root_depth => {
                end_ix = i;
                i += 1;
            }
            _ => break,
        }
    }

    if end_ix > root_ix {
        Some((root_ix, end_ix))
    } else {
        None
    }
}

/// Compute the active parent-subtree block highlight for the current selection.
///
/// Rules:
/// - Active only in tree view (`snapshot.is_tree_view()`; disabled in Flat Grid & Group By).
/// - Single focused row (when `selected_rows` is empty): highlights its top-level root
///   plus all visible descendants, provided the root has at least 1 visible descendant.
///   Standalone top-level rows with no visible children return `None`.
/// - Multi-selection (`selected_rows` non-empty): highlights the shared top-level root
///   block only when all selected rows belong to the same top-level root; cross-block
///   multi-selection returns `None` to avoid visual clutter.
/// - Runs in O(N) on selection/layout change so row/cell rendering stays O(1).
pub fn compute_active_subtree_block(
    snapshot: &TableSnapshot,
    focused_row_id: Option<RowId>,
    selected_rows: &HashSet<RowId>,
) -> Option<ActiveSubtreeBlock> {
    if !snapshot.is_tree_view() || snapshot.display_count() == 0 {
        return None;
    }

    let (target_ix, is_single_focus) = if selected_rows.is_empty() {
        let rid = focused_row_id?;
        let ix = snapshot.display_index_of_row(rid)?;
        (ix, true)
    } else {
        // Verify every selected row shares the exact same top-level root ancestor.
        let mut shared_root: Option<RowId> = None;
        for &rid in selected_rows {
            let root_id = root_ancestor_id(snapshot, rid)?;
            match shared_root {
                None => shared_root = Some(root_id),
                Some(existing) if existing == root_id => {}
                Some(_) => return None, // Cross-block multi-selection -> disable highlight.
            }
        }
        let root_id = shared_root?;
        let root_ix = snapshot.display_index_of_row(root_id)?;
        let single_focus = selected_rows.len() == 1
            && focused_row_id.is_some_and(|fid| selected_rows.contains(&fid));
        if single_focus {
            let fid = focused_row_id?;
            let ix = snapshot.display_index_of_row(fid).unwrap_or(root_ix);
            (ix, true)
        } else {
            (root_ix, false)
        }
    };

    let (root_ix, end_ix) = root_block_bounds_at(snapshot, target_ix)?;

    let (direct_parent_ix, direct_parent_end_ix, focused_ix) = if is_single_focus {
        let focused_vis = snapshot.data_row_at(target_ix)?;
        if focused_vis.depth > 0 {
            let parent_depth = focused_vis.depth - 1;
            let mut dp_ix = None;
            let mut i = target_ix;
            while i > root_ix {
                i -= 1;
                if let Some(vis) = snapshot.data_row_at(i)
                    && vis.depth == parent_depth
                {
                    dp_ix = Some(i);
                    break;
                }
            }
            if dp_ix.is_none() && parent_depth == 0 {
                dp_ix = Some(root_ix);
            }
            let dp_end_ix = dp_ix.and_then(|start| {
                if start == root_ix {
                    None
                } else {
                    let mut last = start;
                    let mut j = start + 1;
                    while j <= end_ix {
                        match snapshot.data_row_at(j) {
                            Some(vis) if vis.depth > parent_depth => {
                                last = j;
                                j += 1;
                            }
                            _ => break,
                        }
                    }
                    Some(last)
                }
            });
            (dp_ix, dp_end_ix, Some(target_ix))
        } else {
            (None, None, Some(target_ix))
        }
    } else {
        (None, None, None)
    };

    Some(ActiveSubtreeBlock {
        root_ix,
        end_ix,
        direct_parent_ix,
        direct_parent_end_ix,
        focused_ix,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use teabloom_core::{
        CellValue, ColType, ColumnOptions, ColumnSchema, GroupByConfig, RowData, RowId,
        TableSchema, TableSnapshot,
    };

    use super::*;

    fn make_tree_schema(tree_enabled: bool) -> TableSchema {
        TableSchema {
            id: 1,
            name: "tasks".to_string(),
            display_name: "Tasks".to_string(),
            tree_enabled,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "title".to_string(),
                    display_name: "Title".to_string(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    position: 0,
                    width_px: 240.0,
                    options: ColumnOptions::default(),
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "status".to_string(),
                    display_name: "Status".to_string(),
                    col_type: ColType::SingleSelect,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    position: 1,
                    width_px: 120.0,
                    options: ColumnOptions::default(),
                },
            ],
        }
    }

    fn make_row(id: RowId, parent_id: Option<RowId>, sort: f64, title: &str, status: &str) -> RowData {
        let mut values = BTreeMap::new();
        values.insert("title".to_string(), CellValue::Text(title.to_string()));
        values.insert("status".to_string(), CellValue::Text(status.to_string()));
        let now = chrono::Utc::now();
        RowData {
            id,
            parent_id,
            sort_order: sort,
            row_version: 1,
            values,
            created_at: now,
            updated_at: now,
        }
    }

    /// Build a multi-level tree:
    /// 0: id=1 "SSO Refactor" (depth 0)
    /// 1:   id=2 "Phase 1" (depth 1)
    /// 2:     id=3 "Subtask 1.1" (depth 2)
    /// 3:     id=4 "Subtask 1.2" (depth 2)
    /// 4:   id=5 "Phase 2" (depth 1)
    /// 5: id=6 "Standalone Root" (depth 0, no children)
    /// 6: id=7 "Other Root" (depth 0)
    /// 7:   id=8 "Other Child" (depth 1)
    fn sample_multilevel_snapshot() -> TableSnapshot {
        let rows = vec![
            make_row(1, None, 1000.0, "SSO Refactor", "Active"),
            make_row(2, Some(1), 1000.0, "Phase 1", "Active"),
            make_row(3, Some(2), 1000.0, "Subtask 1.1", "Todo"),
            make_row(4, Some(2), 2000.0, "Subtask 1.2", "Done"),
            make_row(5, Some(1), 2000.0, "Phase 2", "Todo"),
            make_row(6, None, 2000.0, "Standalone Root", "Done"),
            make_row(7, None, 3000.0, "Other Root", "Active"),
            make_row(8, Some(7), 1000.0, "Other Child", "Todo"),
        ];
        TableSnapshot::new(make_tree_schema(true), rows)
    }

    #[test]
    fn selecting_depth1_child_highlights_entire_root_block() {
        let snap = sample_multilevel_snapshot();
        let empty = HashSet::new();

        let block = compute_active_subtree_block(&snap, Some(2), &empty)
            .expect("depth-1 child should highlight its top-level root block");
        assert_eq!(block.root_ix, 0);
        assert_eq!(block.end_ix, 4);
        assert_eq!(block.direct_parent_ix, Some(0));
        assert_eq!(block.direct_parent_end_ix, None);
        assert_eq!(block.focused_ix, Some(1));
        assert!(block.contains(0));
        assert!(block.contains(4));
        assert!(!block.contains(5));
    }

    #[test]
    fn selecting_depth2_grandchild_highlights_root_block_and_tracks_direct_parent() {
        let snap = sample_multilevel_snapshot();
        let empty = HashSet::new();

        let block = compute_active_subtree_block(&snap, Some(3), &empty)
            .expect("depth-2 grandchild should highlight root block");
        assert_eq!(block.root_ix, 0);
        assert_eq!(block.end_ix, 4);
        assert_eq!(block.direct_parent_ix, Some(1));
        assert_eq!(block.direct_parent_end_ix, Some(3));
        assert_eq!(block.focused_ix, Some(2));
        assert!(block.in_direct_parent_subblock(1));
        assert!(block.in_direct_parent_subblock(2));
        assert!(block.in_direct_parent_subblock(3));
        assert!(!block.in_direct_parent_subblock(0));
        assert!(!block.in_direct_parent_subblock(4));
    }

    #[test]
    fn selecting_expanded_root_with_children_highlights_its_block() {
        let snap = sample_multilevel_snapshot();
        let empty = HashSet::new();

        let block = compute_active_subtree_block(&snap, Some(1), &empty)
            .expect("expanded root with visible children should highlight its block");
        assert_eq!(block.root_ix, 0);
        assert_eq!(block.end_ix, 4);
        assert_eq!(block.direct_parent_ix, None);
        assert_eq!(block.direct_parent_end_ix, None);
        assert_eq!(block.focused_ix, Some(0));
    }

    #[test]
    fn selecting_standalone_root_without_children_returns_none() {
        let snap = sample_multilevel_snapshot();
        let empty = HashSet::new();

        assert_eq!(compute_active_subtree_block(&snap, Some(6), &empty), None);
    }

    #[test]
    fn selecting_collapsed_parent_returns_none() {
        let mut snap = sample_multilevel_snapshot();
        snap.toggle_expand(1); // Collapse root id=1
        let empty = HashSet::new();

        assert_eq!(compute_active_subtree_block(&snap, Some(1), &empty), None);
        // Selecting a hidden child also returns None.
        assert_eq!(compute_active_subtree_block(&snap, Some(2), &empty), None);
    }

    #[test]
    fn multi_select_within_same_root_block_highlights_block() {
        let snap = sample_multilevel_snapshot();
        let selected: HashSet<RowId> = [2, 3, 5].into_iter().collect();

        let block = compute_active_subtree_block(&snap, Some(5), &selected)
            .expect("multi-select within same root block should highlight it");
        assert_eq!(block.root_ix, 0);
        assert_eq!(block.end_ix, 4);
        assert_eq!(block.direct_parent_ix, None);
        assert_eq!(block.focused_ix, None);
    }

    #[test]
    fn multi_select_across_different_root_blocks_disables_highlight() {
        let snap = sample_multilevel_snapshot();
        let selected: HashSet<RowId> = [2, 8].into_iter().collect();

        assert_eq!(compute_active_subtree_block(&snap, Some(8), &selected), None);

        // Even combining a child with a standalone root disables highlight.
        let selected2: HashSet<RowId> = [2, 6].into_iter().collect();
        assert_eq!(
            compute_active_subtree_block(&snap, Some(6), &selected2),
            None
        );
    }

    #[test]
    fn disabled_in_flat_mode_and_group_by_and_non_tree_table() {
        let mut snap = sample_multilevel_snapshot();
        let empty = HashSet::new();

        // Flat mode
        snap.set_flat_mode(true);
        assert_eq!(compute_active_subtree_block(&snap, Some(2), &empty), None);
        snap.set_flat_mode(false);
        assert!(compute_active_subtree_block(&snap, Some(2), &empty).is_some());

        // Group By mode
        snap.set_group_by(Some(GroupByConfig {
            column: "status".to_string(),
            aggregations: BTreeMap::new(),
        }));
        assert_eq!(compute_active_subtree_block(&snap, Some(2), &empty), None);
        snap.set_group_by(None);
        assert!(compute_active_subtree_block(&snap, Some(2), &empty).is_some());

        // Non-tree table
        let non_tree = TableSnapshot::new(
            make_tree_schema(false),
            vec![make_row(1, None, 1000.0, "Row 1", "Active")],
        );
        assert_eq!(
            compute_active_subtree_block(&non_tree, Some(1), &empty),
            None
        );
    }

    #[test]
    fn filter_context_ancestor_preserves_root_block_bounds() {
        let mut snap = sample_multilevel_snapshot();
        // Filter matching only "Subtask 1.1" (id=3) keeps id=1 and id=2 as context ancestors.
        snap.set_filter("Subtask 1.1".to_string());
        let empty = HashSet::new();

        let block = compute_active_subtree_block(&snap, Some(3), &empty)
            .expect("filtered child with context ancestors should highlight its visible block");
        assert_eq!(block.root_ix, 0);
        assert_eq!(block.end_ix, 2); // [id=1, id=2, id=3]
        assert_eq!(block.direct_parent_ix, Some(1));
        assert_eq!(block.focused_ix, Some(2));
    }

    #[test]
    fn clearing_selection_returns_none() {
        let snap = sample_multilevel_snapshot();
        let empty = HashSet::new();
        assert_eq!(compute_active_subtree_block(&snap, None, &empty), None);
    }
}
