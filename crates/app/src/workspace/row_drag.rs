use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::Utc;
use gpui_kit::{Context, Window};
use teabloom_core::tree::{MIN_SORT_ORDER_GAP, SORT_ORDER_STEP};
use teabloom_core::{
    AuditContext, BatchRowOp, CellValue, ColType, ColumnSchema, CoreError, MAX_BATCH_ROW_OPS,
    RowData, RowId, TableSnapshot, VisibleRow, build_default_row_values,
};

use crate::i18n::current_locale;
use crate::undo::{BatchRowMove, UndoEntry};

use super::*;

/// Horizontal offset past the gutter columns within which pulling left promotes a nested drop
/// target to top-level root (`parent_id = None`, `indicator_depth = 0`).
pub const ROW_DRAG_OUTDENT_THRESHOLD_OFFSET_PX: f32 = 12.0;

/// Vertical drop zone relative to a target row during TreeGrid row drag-and-drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDropPosition {
    /// Insert before the target row as a sibling.
    Before,
    /// Insert as the last child of the target row (tree-enabled views).
    Into,
    /// Insert after the target row (or as first child when target is expanded with children in tree view).
    After,
}

/// Which surface owns the active row-drag drop indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDropAnchor {
    /// Targeting a concrete data row.
    Row(RowId),
    /// Targeting the top root drop zone (table header / above first row).
    TopRoot,
    /// Targeting the bottom root drop zone (quick-add row / empty space below last row).
    BottomRoot,
}

/// Explicit reason why a candidate drop location is rejected (rendered as forbidden feedback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDropBlockReason {
    /// Dropping onto one of the dragged rows itself or any of its descendants (would create cycle).
    SelfOrDescendant,
    /// Dropping onto a row in a different Group By bucket (CTO Constraint 2: prevent snap-back).
    CrossGroup,
    /// Active sort prevents manual same-parent sibling reordering (reparenting remains allowed).
    SortActiveSameParent,
}

/// Drag payload carried by GPUI's native `on_drag` / `on_drag_move` / `on_drop` pipeline.
#[derive(Clone, Debug)]
pub struct RowDragPayload {
    /// Ancestor-deduplicated top-level row IDs to move, in preserved relative display order.
    pub dragged_row_ids: Vec<RowId>,
    pub title: String,
    /// Total count of non-root descendants carried along with `dragged_row_ids`.
    pub descendant_count: usize,
}

/// Resolved valid drop target previewed during drag and committed on drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowDropTarget {
    pub anchor: RowDropAnchor,
    pub position: RowDropPosition,
    pub new_parent_id: Option<RowId>,
    pub after_sibling: Option<RowId>,
    /// Tree indentation level used to draw the horizontal insertion line (`0` = root).
    pub indicator_depth: usize,
    /// True when the drop promotes at least one nested row out to top-level root (`parent_id = None`).
    pub promotes_to_root: bool,
    /// True for within-group flat reordering where each dragged row keeps its existing `parent_id`.
    pub preserve_parent: bool,
}

/// Visual preview state stored on `TreeGridDelegate` while dragging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDropPreview {
    Allowed(RowDropTarget),
    Blocked {
        anchor: RowDropAnchor,
        reason: RowDropBlockReason,
    },
}

impl RowDropPreview {
    pub fn anchor(&self) -> RowDropAnchor {
        match self {
            Self::Allowed(t) => t.anchor,
            Self::Blocked { anchor, .. } => *anchor,
        }
    }

    pub fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked { .. })
    }
}

/// Full tri-state outcome of resolving a candidate drop location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowDropResolution {
    Allowed(RowDropTarget),
    Blocked {
        anchor: RowDropAnchor,
        reason: RowDropBlockReason,
    },
    NoOp,
}

impl RowDropResolution {
    pub fn into_preview(self) -> Option<RowDropPreview> {
        match self {
            Self::Allowed(t) => Some(RowDropPreview::Allowed(t)),
            Self::Blocked { anchor, reason } => Some(RowDropPreview::Blocked { anchor, reason }),
            Self::NoOp => None,
        }
    }
}

/// Planned atomic batch move generated from a resolved row drag-and-drop operation.
#[derive(Debug, Clone)]
pub struct PlannedRowDragBatch {
    /// Ordered `BatchRowOp::MoveNode` ops executed inside ONE `batch_write_rows` transaction.
    pub ops: Vec<BatchRowOp>,
    /// Reversible move records stored into ONE `UndoEntry` (includes any rebalanced siblings).
    pub undo_moves: Vec<BatchRowMove>,
    /// Deduplicated row IDs (moved rows + old parents + new parent) for formula recomputation.
    pub recompute_ids: Vec<RowId>,
}

/// Returns true when the pointer X offset within a row has been pulled left past the root-outdent
/// threshold (into the gutter or left of depth-1 indentation).
pub fn is_pull_left_to_root(x_in_row: f32, gutter_px: f32) -> bool {
    x_in_row <= gutter_px + ROW_DRAG_OUTDENT_THRESHOLD_OFFSET_PX
}

/// Classify the vertical pointer ratio `[0.0, 1.0]` within a row into a drop zone.
///
/// - Tree-nesting view (`allow_into == true`): top 25% = `Before`, middle 50% = `Into`, bottom 25% = `After`.
/// - Flat view (`allow_into == false`): top 50% = `Before`, bottom 50% = `After` (no `Into`).
/// - Context ancestor placeholder rows (under active filter): only `Into` is allowed when `allow_into`.
pub fn classify_drop_zone(
    y_ratio: f32,
    allow_into: bool,
    is_context_ancestor: bool,
) -> Option<RowDropPosition> {
    if is_context_ancestor {
        return allow_into.then_some(RowDropPosition::Into);
    }
    let ratio = y_ratio.clamp(0.0, 1.0);
    if allow_into {
        if ratio < 0.25 {
            Some(RowDropPosition::Before)
        } else if ratio > 0.75 {
            Some(RowDropPosition::After)
        } else {
            Some(RowDropPosition::Into)
        }
    } else if ratio < 0.5 {
        Some(RowDropPosition::Before)
    } else {
        Some(RowDropPosition::After)
    }
}

/// Deduplicate `ordered_ids` by removing duplicates, missing rows, and any row whose ancestor is
/// also present in `ordered_ids`. Preserves the exact relative order of the surviving top-level
/// roots so subtrees move intact without redundant descendant moves.
pub fn dedupe_drag_roots(snap: &TableSnapshot, ordered_ids: &[RowId]) -> Vec<RowId> {
    let mut unique_ordered = Vec::with_capacity(ordered_ids.len());
    let mut present = HashSet::with_capacity(ordered_ids.len());
    for &id in ordered_ids {
        if snap.rows.contains_key(&id) && present.insert(id) {
            unique_ordered.push(id);
        }
    }
    if !snap.schema.tree_enabled || snap.flat_mode || unique_ordered.len() <= 1 {
        return unique_ordered;
    }

    let mut roots = Vec::with_capacity(unique_ordered.len());
    for id in unique_ordered {
        let mut has_selected_ancestor = false;
        let mut visited = HashSet::new();
        visited.insert(id);
        let mut cursor = snap.row(id).and_then(|r| r.parent_id);
        while let Some(pid) = cursor {
            if !visited.insert(pid) || !snap.rows.contains_key(&pid) {
                break;
            }
            if present.contains(&pid) {
                has_selected_ancestor = true;
                break;
            }
            cursor = snap.row(pid).and_then(|r| r.parent_id);
        }
        if !has_selected_ancestor {
            roots.push(id);
        }
    }
    roots
}

/// Count all descendants of `row_id` in `snap` (cycle-safe).
#[cfg(test)]
pub fn count_descendants(snap: &TableSnapshot, row_id: RowId) -> usize {
    count_batch_descendants(snap, &[row_id])
}

/// Count all unique non-root descendants carried along with `roots` (cycle-safe).
pub fn count_batch_descendants(snap: &TableSnapshot, roots: &[RowId]) -> usize {
    if !snap.schema.tree_enabled || snap.flat_mode || roots.is_empty() {
        return 0;
    }
    let mut children_by_parent: HashMap<RowId, Vec<RowId>> = HashMap::new();
    for row in snap.rows.values() {
        if let Some(pid) = row.parent_id
            && pid != row.id
            && snap.rows.contains_key(&pid)
        {
            children_by_parent.entry(pid).or_default().push(row.id);
        }
    }
    let mut visited: HashSet<RowId> = roots.iter().copied().collect();
    let mut stack: Vec<RowId> = roots.to_vec();
    let mut count = 0usize;
    while let Some(curr) = stack.pop() {
        if let Some(children) = children_by_parent.get(&curr) {
            for &child in children {
                if visited.insert(child) {
                    count += 1;
                    stack.push(child);
                }
            }
        }
    }
    count
}

/// Compute the Group By bucket key for `row_id`, matching `TableSnapshot::rebuild_visible_rows`.
/// Returns `None` when grouping is inactive.
pub fn group_bucket_key(snap: &TableSnapshot, row_id: RowId) -> Option<Option<String>> {
    let group_col = snap.effective_group_by_column()?;
    let key = match snap.cell_value(row_id, group_col) {
        CellValue::Text(s) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    };
    Some(key)
}

fn effective_tree_parent(snap: &TableSnapshot, row_id: RowId, allow_hierarchy: bool) -> Option<RowId> {
    if !allow_hierarchy {
        return None;
    }
    snap.row(row_id)?
        .parent_id
        .filter(|pid| *pid != row_id && snap.rows.contains_key(pid))
}

/// Natural `(sort_order, id)`-ordered sibling IDs under `parent_id`, respecting tree hierarchy
/// whenever `allow_hierarchy` is true (even while Group By flattens the display).
fn hierarchy_siblings_of(
    snap: &TableSnapshot,
    parent_id: Option<RowId>,
    allow_hierarchy: bool,
    exclude: &HashSet<RowId>,
) -> Vec<RowId> {
    let mut siblings: Vec<&RowData> = snap
        .rows
        .values()
        .filter(|r| {
            !exclude.contains(&r.id)
                && effective_tree_parent(snap, r.id, allow_hierarchy) == parent_id
        })
        .collect();
    siblings.sort_by(|a, b| {
        a.sort_order
            .total_cmp(&b.sort_order)
            .then_with(|| a.id.cmp(&b.id))
    });
    siblings.into_iter().map(|r| r.id).collect()
}

/// Natural `(sort_order, id)`-ordered row IDs belonging to `group_key` in a grouped snapshot.
fn group_siblings_of(
    snap: &TableSnapshot,
    group_key: &Option<String>,
    exclude: &HashSet<RowId>,
) -> Vec<RowId> {
    let mut siblings: Vec<&RowData> = snap
        .rows
        .values()
        .filter(|r| {
            !exclude.contains(&r.id)
                && group_bucket_key(snap, r.id).as_ref() == Some(group_key)
        })
        .collect();
    siblings.sort_by(|a, b| {
        a.sort_order
            .total_cmp(&b.sort_order)
            .then_with(|| a.id.cmp(&b.id))
    });
    siblings.into_iter().map(|r| r.id).collect()
}

/// Returns true if inserting `roots` right after `after_sibling` into `remaining` produces the
/// exact same sequence as `current_order`.
fn is_same_sequence(
    current_order: &[RowId],
    remaining: &[RowId],
    roots: &[RowId],
    after_sibling: Option<RowId>,
) -> bool {
    let insert_idx = match after_sibling {
        None => 0,
        Some(after_id) => remaining
            .iter()
            .position(|&id| id == after_id)
            .map(|p| p + 1)
            .unwrap_or(remaining.len()),
    };
    let mut simulated = Vec::with_capacity(remaining.len() + roots.len());
    simulated.extend_from_slice(&remaining[..insert_idx]);
    simulated.extend_from_slice(roots);
    simulated.extend_from_slice(&remaining[insert_idx..]);
    simulated == current_order
}

/// Resolve a candidate row drag-and-drop move onto a target data row.
///
/// Enforces:
/// - AC-D2: 3-state drop zones (`Before`/`Into`/`After`), pull-left-to-root promotion, and
///   explicit `Blocked(SelfOrDescendant)` cycle rejection.
/// - AC-D3 + CTO Constraint 2: Sort active blocks same-parent reorder with
///   `Blocked(SortActiveSameParent)` while allowing reparenting; Group By enables same-group
///   reorder & reparenting while rejecting cross-group drops with `Blocked(CrossGroup)`.
/// - AC-D4: Multi-row ancestor-deduplicated drag validation.
pub fn resolve_row_drop_for_row(
    snap: &TableSnapshot,
    dragged_row_ids: &[RowId],
    target_vis: &VisibleRow,
    y_ratio: f32,
    pull_left_to_root: bool,
) -> RowDropResolution {
    let roots = dedupe_drag_roots(snap, dragged_row_ids);
    if roots.is_empty() || !snap.rows.contains_key(&target_vis.row_id) {
        return RowDropResolution::NoOp;
    }

    let anchor = RowDropAnchor::Row(target_vis.row_id);
    let root_set: HashSet<RowId> = roots.iter().copied().collect();
    let is_grouped = snap.is_grouped();
    let is_tree = snap.is_tree_view();
    let allow_hierarchy = snap.schema.tree_enabled && !snap.flat_mode;

    // 1. Self or descendant target -> explicit forbidden state (AC-D2).
    if root_set.contains(&target_vis.row_id)
        || (allow_hierarchy
            && roots
                .iter()
                .any(|&rid| snap.would_create_cycle(rid, Some(target_vis.row_id))))
    {
        return RowDropResolution::Blocked {
            anchor,
            reason: RowDropBlockReason::SelfOrDescendant,
        };
    }

    // 2. Group By cross-group check (CTO Constraint 2: reject cross-group drops).
    if is_grouped {
        let target_group = group_bucket_key(snap, target_vis.row_id);
        if roots
            .iter()
            .any(|&rid| group_bucket_key(snap, rid) != target_group)
        {
            return RowDropResolution::Blocked {
                anchor,
                reason: RowDropBlockReason::CrossGroup,
            };
        }
    }

    // 3. Classify vertical drop zone.
    let Some(position) = classify_drop_zone(y_ratio, allow_hierarchy, target_vis.is_context_ancestor)
    else {
        return RowDropResolution::NoOp;
    };

    // 4. Grouped view resolution (within-group reorder + within-group reparenting).
    if is_grouped {
        let Some(target_group) = group_bucket_key(snap, target_vis.row_id) else {
            return RowDropResolution::NoOp;
        };
        match position {
            RowDropPosition::Into => {
                if !allow_hierarchy {
                    return RowDropResolution::NoOp;
                }
                let new_parent_id = Some(target_vis.row_id);
                let any_parent_changes = roots
                    .iter()
                    .any(|&rid| effective_tree_parent(snap, rid, true) != new_parent_id);

                if !snap.sorts.is_empty() && !any_parent_changes {
                    return RowDropResolution::Blocked {
                        anchor,
                        reason: RowDropBlockReason::SortActiveSameParent,
                    };
                }

                let existing_children = hierarchy_siblings_of(snap, new_parent_id, true, &HashSet::new());
                let remaining_children = hierarchy_siblings_of(snap, new_parent_id, true, &root_set);
                let after_sibling = remaining_children.last().copied();

                if snap.sorts.is_empty()
                    && !any_parent_changes
                    && is_same_sequence(&existing_children, &remaining_children, &roots, after_sibling)
                {
                    return RowDropResolution::NoOp;
                }

                return RowDropResolution::Allowed(RowDropTarget {
                    anchor,
                    position,
                    new_parent_id,
                    after_sibling,
                    indicator_depth: 1,
                    promotes_to_root: false,
                    preserve_parent: false,
                });
            }
            RowDropPosition::Before | RowDropPosition::After => {
                if !snap.sorts.is_empty() {
                    return RowDropResolution::Blocked {
                        anchor,
                        reason: RowDropBlockReason::SortActiveSameParent,
                    };
                }
                let current_group = group_siblings_of(snap, &target_group, &HashSet::new());
                let remaining_group = group_siblings_of(snap, &target_group, &root_set);
                let after_sibling = match position {
                    RowDropPosition::Before => {
                        let Some(pos) = remaining_group.iter().position(|&id| id == target_vis.row_id)
                        else {
                            return RowDropResolution::NoOp;
                        };
                        pos.checked_sub(1)
                            .and_then(|idx| remaining_group.get(idx).copied())
                    }
                    RowDropPosition::After => Some(target_vis.row_id),
                    RowDropPosition::Into => unreachable!(),
                };
                if is_same_sequence(&current_group, &remaining_group, &roots, after_sibling) {
                    return RowDropResolution::NoOp;
                }
                return RowDropResolution::Allowed(RowDropTarget {
                    anchor,
                    position,
                    new_parent_id: None,
                    after_sibling,
                    indicator_depth: 0,
                    promotes_to_root: false,
                    preserve_parent: true,
                });
            }
        }
    }

    // 5. Non-grouped resolution (Tree View or Flat View).
    let target_parent = effective_tree_parent(snap, target_vis.row_id, is_tree);
    let (mut new_parent_id, mut after_sibling, mut indicator_depth) = match position {
        RowDropPosition::Before => {
            let siblings_wo = hierarchy_siblings_of(snap, target_parent, is_tree, &root_set);
            let Some(pos) = siblings_wo.iter().position(|&id| id == target_vis.row_id) else {
                return RowDropResolution::NoOp;
            };
            let after_sib = pos
                .checked_sub(1)
                .and_then(|idx| siblings_wo.get(idx).copied());
            (target_parent, after_sib, usize::from(target_vis.depth))
        }
        RowDropPosition::Into => {
            if !is_tree {
                return RowDropResolution::NoOp;
            }
            let after_sib = hierarchy_siblings_of(snap, Some(target_vis.row_id), true, &root_set)
                .last()
                .copied();
            (
                Some(target_vis.row_id),
                after_sib,
                usize::from(target_vis.depth) + 1,
            )
        }
        RowDropPosition::After => {
            if is_tree && target_vis.is_expanded && target_vis.has_children {
                (
                    Some(target_vis.row_id),
                    None,
                    usize::from(target_vis.depth) + 1,
                )
            } else {
                (
                    target_parent,
                    Some(target_vis.row_id),
                    usize::from(target_vis.depth),
                )
            }
        }
    };

    // Pull-left past indentation threshold promotes nested Before/After drop to top-level root (AC-D2).
    if is_tree
        && pull_left_to_root
        && matches!(position, RowDropPosition::Before | RowDropPosition::After)
        && new_parent_id.is_some()
    {
        let target_root_ancestor = snap
            .ancestor_chain(target_vis.row_id)
            .last()
            .copied()
            .unwrap_or(target_vis.row_id);
        let root_sibs_wo = hierarchy_siblings_of(snap, None, true, &root_set);
        new_parent_id = None;
        indicator_depth = 0;
        after_sibling = match position {
            RowDropPosition::After => {
                if !root_set.contains(&target_root_ancestor) {
                    Some(target_root_ancestor)
                } else {
                    root_sibs_wo.last().copied()
                }
            }
            RowDropPosition::Before => root_sibs_wo
                .iter()
                .position(|&id| id == target_root_ancestor)
                .and_then(|pos| pos.checked_sub(1))
                .and_then(|idx| root_sibs_wo.get(idx).copied()),
            RowDropPosition::Into => unreachable!(),
        };
    }

    if is_tree
        && roots
            .iter()
            .any(|&rid| snap.would_create_cycle(rid, new_parent_id))
    {
        return RowDropResolution::Blocked {
            anchor,
            reason: RowDropBlockReason::SelfOrDescendant,
        };
    }

    let any_parent_changes = roots
        .iter()
        .any(|&rid| effective_tree_parent(snap, rid, is_tree) != new_parent_id);

    // AC-D3: Under active sort, block same-parent reorder with hint; allow reparenting!
    if !snap.sorts.is_empty() && !any_parent_changes {
        return RowDropResolution::Blocked {
            anchor,
            reason: RowDropBlockReason::SortActiveSameParent,
        };
    }

    // Strict no-op detection (only when manual ordering is active and parents unchanged).
    if snap.sorts.is_empty() && !any_parent_changes {
        let current_siblings = hierarchy_siblings_of(snap, new_parent_id, is_tree, &HashSet::new());
        let remaining_siblings = hierarchy_siblings_of(snap, new_parent_id, is_tree, &root_set);
        if is_same_sequence(&current_siblings, &remaining_siblings, &roots, after_sibling) {
            return RowDropResolution::NoOp;
        }
    }

    let promotes_to_root = is_tree
        && new_parent_id.is_none()
        && roots
            .iter()
            .any(|&rid| effective_tree_parent(snap, rid, true).is_some());

    RowDropResolution::Allowed(RowDropTarget {
        anchor,
        position,
        new_parent_id,
        after_sibling,
        indicator_depth,
        promotes_to_root,
        preserve_parent: false,
    })
}

/// Resolve a candidate drop onto the top or bottom root drop zone (AC-D2).
pub fn resolve_row_drop_for_root_zone(
    snap: &TableSnapshot,
    dragged_row_ids: &[RowId],
    is_top: bool,
) -> RowDropResolution {
    if snap.is_grouped() {
        return RowDropResolution::NoOp;
    }
    let roots = dedupe_drag_roots(snap, dragged_row_ids);
    if roots.is_empty() {
        return RowDropResolution::NoOp;
    }

    let anchor = if is_top {
        RowDropAnchor::TopRoot
    } else {
        RowDropAnchor::BottomRoot
    };
    let is_tree = snap.is_tree_view();
    let root_set: HashSet<RowId> = roots.iter().copied().collect();
    let current_roots = hierarchy_siblings_of(snap, None, is_tree, &HashSet::new());
    let remaining_roots = hierarchy_siblings_of(snap, None, is_tree, &root_set);
    let after_sibling = if is_top {
        None
    } else {
        remaining_roots.last().copied()
    };

    let any_parent_changes = is_tree
        && roots
            .iter()
            .any(|&rid| effective_tree_parent(snap, rid, true).is_some());

    if !snap.sorts.is_empty() && !any_parent_changes {
        return RowDropResolution::Blocked {
            anchor,
            reason: RowDropBlockReason::SortActiveSameParent,
        };
    }

    if snap.sorts.is_empty()
        && !any_parent_changes
        && is_same_sequence(&current_roots, &remaining_roots, &roots, after_sibling)
    {
        return RowDropResolution::NoOp;
    }

    RowDropResolution::Allowed(RowDropTarget {
        anchor,
        position: if is_top {
            RowDropPosition::Before
        } else {
            RowDropPosition::After
        },
        new_parent_id: None,
        after_sibling,
        indicator_depth: 0,
        promotes_to_root: any_parent_changes,
        preserve_parent: false,
    })
}

/// Plan an atomic single-transaction batch of `BatchRowOp::MoveNode` operations (and reversible
/// `BatchRowMove` records for a single `UndoEntry`) from a resolved [`RowDropTarget`].
///
/// Guarantees:
/// - Ancestor deduplication with preserved relative order (AC-D4).
/// - Cycle check on every moved row.
/// - Strictly monotonic `sort_order` assignment, automatically rebalancing siblings inside the
///   SAME transaction when gaps are exhausted.
/// - Enforces `ops.len() <= MAX_BATCH_ROW_OPS` so a batch drag NEVER splits across multiple
///   non-atomic transactions (CTO Constraint 3).
pub fn plan_row_drag_batch(
    snap: &TableSnapshot,
    dragged_row_ids: &[RowId],
    target: RowDropTarget,
) -> Result<PlannedRowDragBatch, CoreError> {
    let roots = dedupe_drag_roots(snap, dragged_row_ids);
    if roots.is_empty() {
        return Err(CoreError::ConstraintViolation(
            "no valid rows to move".to_string(),
        ));
    }

    let allow_hierarchy = snap.schema.tree_enabled && !snap.flat_mode;
    let root_set: HashSet<RowId> = roots.iter().copied().collect();

    // Verify all dragged roots exist and will not introduce a cycle.
    for &rid in &roots {
        if !snap.rows.contains_key(&rid) {
            return Err(CoreError::ConstraintViolation(format!(
                "row #{rid} no longer exists"
            )));
        }
        let dest_parent = if target.preserve_parent {
            snap.row(rid).and_then(|r| r.parent_id)
        } else {
            target.new_parent_id
        };
        if allow_hierarchy
            && let Some(pid) = dest_parent
            && snap.would_create_cycle(rid, Some(pid))
        {
            return Err(CoreError::CycleDetected {
                row_id: rid,
                target_parent_id: pid,
            });
        }
    }

    // Determine the sibling sequence used to allocate clean `sort_order` slots.
    let sibling_ids: Vec<RowId> = if target.preserve_parent && snap.is_grouped() {
        let group_key = group_bucket_key(snap, roots[0]).ok_or_else(|| {
            CoreError::ConstraintViolation("grouped column unavailable".to_string())
        })?;
        group_siblings_of(snap, &group_key, &root_set)
    } else {
        hierarchy_siblings_of(snap, target.new_parent_id, allow_hierarchy, &root_set)
    };

    let insert_idx = match target.after_sibling {
        None => 0,
        Some(after_id) => sibling_ids
            .iter()
            .position(|&id| id == after_id)
            .map(|p| p + 1)
            .unwrap_or(sibling_ids.len()),
    };

    let k = roots.len();
    let mut rebalanced_siblings: Vec<(RowId, f64)> = Vec::new();
    let assigned_orders: Vec<f64> = if sibling_ids.is_empty() {
        (0..k).map(|i| ((i + 1) as f64) * SORT_ORDER_STEP).collect()
    } else if insert_idx == 0 {
        let first = snap.rows[&sibling_ids[0]].sort_order;
        let candidates: Vec<f64> = (0..k)
            .map(|i| first - ((k - i) as f64) * SORT_ORDER_STEP)
            .collect();
        let valid = candidates.iter().all(|v| v.is_finite())
            && candidates.windows(2).all(|w| (w[1] - w[0]) >= MIN_SORT_ORDER_GAP)
            && candidates
                .last()
                .is_some_and(|&last| (first - last) >= MIN_SORT_ORDER_GAP);
        if valid {
            candidates
        } else {
            rebalance_slots(snap, &sibling_ids, insert_idx, k, &mut rebalanced_siblings)
        }
    } else if insert_idx >= sibling_ids.len() {
        let last = snap.rows[&sibling_ids[sibling_ids.len() - 1]].sort_order;
        let candidates: Vec<f64> = (0..k)
            .map(|i| last + ((i + 1) as f64) * SORT_ORDER_STEP)
            .collect();
        if candidates.iter().all(|v| v.is_finite())
            && candidates.windows(2).all(|w| (w[1] - w[0]) >= MIN_SORT_ORDER_GAP)
            && candidates
                .first()
                .is_some_and(|&first_c| (first_c - last) >= MIN_SORT_ORDER_GAP)
        {
            candidates
        } else {
            rebalance_slots(snap, &sibling_ids, insert_idx, k, &mut rebalanced_siblings)
        }
    } else {
        let prev = snap.rows[&sibling_ids[insert_idx - 1]].sort_order;
        let next = snap.rows[&sibling_ids[insert_idx]].sort_order;
        let gap = next - prev;
        let step = gap / ((k + 1) as f64);
        if step.is_finite() && step >= MIN_SORT_ORDER_GAP * 2.0 {
            let candidates: Vec<f64> = (0..k)
                .map(|i| prev + step * ((i + 1) as f64))
                .collect();
            let strictly_monotonic = candidates
                .first()
                .is_some_and(|&c0| c0 > prev)
                && candidates.last().is_some_and(|&cl| cl < next)
                && candidates.windows(2).all(|w| w[1] > w[0]);
            if strictly_monotonic {
                candidates
            } else {
                rebalance_slots(snap, &sibling_ids, insert_idx, k, &mut rebalanced_siblings)
            }
        } else {
            rebalance_slots(snap, &sibling_ids, insert_idx, k, &mut rebalanced_siblings)
        }
    };

    let mut ops = Vec::with_capacity(roots.len() + rebalanced_siblings.len());
    let mut undo_moves = Vec::with_capacity(roots.len() + rebalanced_siblings.len());
    let mut recompute_set = HashSet::new();
    let mut recompute_ids = Vec::new();
    let mut push_recompute = |id: RowId| {
        if recompute_set.insert(id) {
            recompute_ids.push(id);
        }
    };

    for (sib_id, new_order) in rebalanced_siblings {
        let Some(sib) = snap.row(sib_id) else {
            continue;
        };
        if (sib.sort_order - new_order).abs() < MIN_SORT_ORDER_GAP {
            continue;
        }
        ops.push(BatchRowOp::MoveNode {
            id: Some(sib_id),
            client_ref: None,
            new_parent_id: sib.parent_id,
            new_parent_ref: None,
            new_sort_order: Some(new_order),
        });
        undo_moves.push(BatchRowMove {
            row_id: sib_id,
            old_parent_id: sib.parent_id,
            old_sort_order: sib.sort_order,
            new_parent_id: sib.parent_id,
            new_sort_order: new_order,
        });
        push_recompute(sib_id);
    }

    for (&rid, &new_order) in roots.iter().zip(assigned_orders.iter()) {
        let row = &snap.rows[&rid];
        let dest_parent = if target.preserve_parent {
            row.parent_id
        } else {
            target.new_parent_id
        };
        ops.push(BatchRowOp::MoveNode {
            id: Some(rid),
            client_ref: None,
            new_parent_id: dest_parent,
            new_parent_ref: None,
            new_sort_order: Some(new_order),
        });
        undo_moves.push(BatchRowMove {
            row_id: rid,
            old_parent_id: row.parent_id,
            old_sort_order: row.sort_order,
            new_parent_id: dest_parent,
            new_sort_order: new_order,
        });
        push_recompute(rid);
        if let Some(old_p) = row.parent_id {
            push_recompute(old_p);
        }
        if let Some(new_p) = dest_parent {
            push_recompute(new_p);
        }
    }

    if ops.len() > MAX_BATCH_ROW_OPS {
        return Err(CoreError::InvalidValue {
            column: "batch_rows".to_string(),
            expected: format!("at most {MAX_BATCH_ROW_OPS} operations"),
            detail: format!(
                "dragged batch requires {} move operations, exceeding single-transaction limit ({MAX_BATCH_ROW_OPS})",
                ops.len()
            ),
        });
    }

    Ok(PlannedRowDragBatch {
        ops,
        undo_moves,
        recompute_ids,
    })
}

fn rebalance_slots(
    _snap: &TableSnapshot,
    sibling_ids: &[RowId],
    insert_idx: usize,
    dragged_count: usize,
    rebalanced_siblings: &mut Vec<(RowId, f64)>,
) -> Vec<f64> {
    let mut assigned = Vec::with_capacity(dragged_count);
    let mut slot = 1usize;
    for (idx, &sib_id) in sibling_ids.iter().enumerate() {
        if idx == insert_idx {
            for _ in 0..dragged_count {
                assigned.push((slot as f64) * SORT_ORDER_STEP);
                slot += 1;
            }
        }
        rebalanced_siblings.push((sib_id, (slot as f64) * SORT_ORDER_STEP));
        slot += 1;
    }
    if insert_idx >= sibling_ids.len() {
        for _ in 0..dragged_count {
            assigned.push((slot as f64) * SORT_ORDER_STEP);
            slot += 1;
        }
    }
    assigned
}

/// Apply a committed [`PlannedRowDragBatch`] to `snap` locally (preserving row versions returned by
/// the backend transaction).
pub fn apply_planned_row_drag_local(
    snap: &mut TableSnapshot,
    moves: &[BatchRowMove],
    ver_map: &HashMap<RowId, i64>,
    expand_parent: Option<RowId>,
) {
    let now = Utc::now();
    for m in moves {
        if let Some(row) = snap.rows.get_mut(&m.row_id) {
            row.parent_id = m.new_parent_id;
            row.sort_order = m.new_sort_order;
            if let Some(&v) = ver_map.get(&m.row_id) {
                row.row_version = v;
            } else {
                row.row_version += 1;
            }
            row.updated_at = now;
            row.sync_system_timestamps(&snap.schema);
        }
    }
    if let Some(pid) = expand_parent {
        snap.tree.expanded.insert(pid);
    }
    snap.rebuild_index();
}

/// Choose the preferred column index (within `visible_cols`) to enter inline edit mode
/// immediately after quick-adding a child row.
///
/// Prefers the primary (first visible) column when editable; if it is a formula column,
/// falls back to the first non-formula non-boolean column, and finally any non-formula column.
pub fn find_preferred_edit_col(visible_cols: &[&ColumnSchema]) -> Option<usize> {
    let is_formula = |c: &ColumnSchema| c.is_virtual();

    if let Some(first) = visible_cols.first()
        && !is_formula(first)
        && first.col_type != ColType::Boolean
    {
        return Some(0);
    }
    if let Some(idx) = visible_cols
        .iter()
        .position(|c| !is_formula(c) && c.col_type != ColType::Boolean)
    {
        return Some(idx);
    }
    visible_cols.iter().position(|c| !is_formula(c))
}

impl WorkspaceView {
    pub fn update_row_drag_target(
        &mut self,
        dragged_row_ids: &[RowId],
        target_row_id: RowId,
        y_ratio: f32,
        pull_left_to_root: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_read_only() {
            self.clear_row_drag_target(cx);
            return;
        }
        let next_preview = self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            if delegate.is_editing() || delegate.fill_drag.is_some() {
                if delegate.row_drop_preview.take().is_some() {
                    cx.notify();
                }
                return None;
            }
            let next = delegate
                .snapshot
                .display_index_of_row(target_row_id)
                .and_then(|ix| delegate.snapshot.data_row_at(ix))
                .map(|vis| {
                    resolve_row_drop_for_row(
                        &delegate.snapshot,
                        dragged_row_ids,
                        vis,
                        y_ratio,
                        pull_left_to_root,
                    )
                })
                .and_then(RowDropResolution::into_preview);
            if delegate.row_drop_preview != next {
                delegate.row_drop_preview = next;
                cx.notify();
            }
            next
        });
        let cursor = if next_preview.is_some_and(|p| p.is_blocked()) {
            gpui_kit::CursorStyle::OperationNotAllowed
        } else {
            gpui_kit::CursorStyle::ClosedHand
        };
        cx.set_active_drag_cursor_style(cursor, window);
    }

    pub fn update_row_drag_root_zone(
        &mut self,
        dragged_row_ids: &[RowId],
        is_top: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_read_only() {
            self.clear_row_drag_target(cx);
            return;
        }
        let next_preview = self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            if delegate.is_editing() || delegate.fill_drag.is_some() {
                if delegate.row_drop_preview.take().is_some() {
                    cx.notify();
                }
                return None;
            }
            let next = resolve_row_drop_for_root_zone(&delegate.snapshot, dragged_row_ids, is_top)
                .into_preview();
            if delegate.row_drop_preview != next {
                delegate.row_drop_preview = next;
                cx.notify();
            }
            next
        });
        let cursor = if next_preview.is_some_and(|p| p.is_blocked()) {
            gpui_kit::CursorStyle::OperationNotAllowed
        } else {
            gpui_kit::CursorStyle::ClosedHand
        };
        cx.set_active_drag_cursor_style(cursor, window);
    }

    pub fn clear_row_drag_target_if(&mut self, anchor: RowDropAnchor, cx: &mut Context<Self>) {
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            if delegate
                .row_drop_preview
                .is_some_and(|p| p.anchor() == anchor)
            {
                delegate.row_drop_preview = None;
                cx.notify();
            }
        });
    }

    pub fn clear_row_drag_target(&mut self, cx: &mut Context<Self>) -> bool {
        self.table_state.update(cx, |table, cx| {
            let had = table.delegate_mut().row_drop_preview.take().is_some();
            if had {
                cx.notify();
            }
            had
        })
    }

    pub fn cancel_row_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let stopped = cx.stop_active_drag(window);
        let cleared = self.clear_row_drag_target(cx);
        stopped || cleared
    }

    /// Commit a row drag-and-drop operation on drop.
    ///
    /// Uses the cached preview when it matches `anchor`, and falls back to live geometry
    /// resolution from `(fallback_y_ratio, fallback_pull_left)` so fast drags or WASM
    /// `pointermove` coalescing never lose the drop target (CTO Constraint 1).
    pub fn commit_row_drag_drop(
        &mut self,
        dragged_row_ids: Vec<RowId>,
        anchor: RowDropAnchor,
        fallback_y_ratio: Option<f32>,
        fallback_pull_left: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let preview = self.table_state.update(cx, |table, cx| {
            let prev = table.delegate_mut().row_drop_preview.take();
            if prev.is_some() {
                cx.notify();
            }
            prev
        });

        if !self.guard_writable(cx) || dragged_row_ids.is_empty() {
            return;
        }

        // Resolve authoritatively: prefer matching preview, otherwise recompute live from drop geometry.
        let resolution = match preview {
            Some(RowDropPreview::Allowed(t)) if t.anchor == anchor => RowDropResolution::Allowed(t),
            Some(RowDropPreview::Blocked {
                anchor: blocked_anchor,
                reason,
            }) if blocked_anchor == anchor => RowDropResolution::Blocked {
                anchor: blocked_anchor,
                reason,
            },
            _ => {
                let snap = &self.table_state.read(cx).delegate().snapshot;
                match anchor {
                    RowDropAnchor::Row(target_row_id) => {
                        let y_ratio = fallback_y_ratio.unwrap_or(0.5);
                        snap.display_index_of_row(target_row_id)
                            .and_then(|ix| snap.data_row_at(ix))
                            .map(|vis| {
                                resolve_row_drop_for_row(
                                    snap,
                                    &dragged_row_ids,
                                    vis,
                                    y_ratio,
                                    fallback_pull_left,
                                )
                            })
                            .unwrap_or(RowDropResolution::NoOp)
                    }
                    RowDropAnchor::TopRoot => {
                        resolve_row_drop_for_root_zone(snap, &dragged_row_ids, true)
                    }
                    RowDropAnchor::BottomRoot => {
                        resolve_row_drop_for_root_zone(snap, &dragged_row_ids, false)
                    }
                }
            }
        };

        let target = match resolution {
            RowDropResolution::NoOp => return,
            RowDropResolution::Blocked {
                reason: RowDropBlockReason::SortActiveSameParent,
                ..
            } => {
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: current_locale(cx)
                        .banner_sort_active_reorder_blocked()
                        .to_string(),
                });
                cx.notify();
                return;
            }
            RowDropResolution::Blocked {
                reason: RowDropBlockReason::SelfOrDescendant | RowDropBlockReason::CrossGroup,
                ..
            } => return,
            RowDropResolution::Allowed(t) => t,
        };

        // Plan the entire single/multi-row drag as ONE atomic `batch_write_rows` transaction
        // + ONE `UndoEntry` (AC-D4 + CTO Constraint 3).
        let plan_res = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            plan_row_drag_batch(snap, &dragged_row_ids, target)
        };
        let plan = match plan_res {
            Ok(p) => p,
            Err(err) => {
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Error,
                    text: format!("Cannot move rows: {err}"),
                });
                cx.notify();
                return;
            }
        };

        if plan.ops.is_empty() {
            return;
        }

        let expand_parent = if target.preserve_parent {
            None
        } else {
            target.new_parent_id
        };
        self.execute_planned_row_drag_batch(plan, expand_parent, window, cx);
    }

    fn execute_planned_row_drag_batch(
        &mut self,
        plan: PlannedRowDragBatch,
        expand_parent: Option<RowId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_table = self.active_table_name.clone();
        if active_table.is_empty() || plan.ops.is_empty() {
            return;
        }
        let audit_detail = if plan.undo_moves.len() > 1 {
            "row_drag_batch_move"
        } else {
            "row_drag_move"
        };

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                let core = core.clone();
                let table_c = active_table.clone();
                let ops = plan.ops;
                let undo_moves = plan.undo_moves;
                let recompute_ids = plan.recompute_ids;
                let primary_moved_id = undo_moves.last().map(|m| m.row_id);

                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail(audit_detail);
                    // CTO Constraint 3: single atomic `batch_write_rows` transaction; any error
                    // rolls back the entire batch in storage.
                    let res = core.batch_write_rows(&table_c, &ops, Some(&audit)).await?;
                    let versions: Vec<(RowId, i64)> = res
                        .results
                        .into_iter()
                        .filter_map(|item| item.row_id.zip(item.row_version))
                        .collect();
                    Ok::<Vec<(RowId, i64)>, CoreError>(versions)
                });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(versions)) => {
                                let ver_map: HashMap<RowId, i64> = versions.into_iter().collect();
                                if this.active_table_name == active_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        apply_planned_row_drag_local(
                                            snap,
                                            &undo_moves,
                                            &ver_map,
                                            expand_parent,
                                        );
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&recompute_ids, cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                    if undo_moves.len() == 1
                                        && let Some(rid) = primary_moved_id
                                    {
                                        this.select_row_by_id(rid, cx);
                                    }
                                } else if let Some(entry) = this.table_cache.get_mut(&active_table)
                                {
                                    entry.dirty = true;
                                }

                                // CTO Constraint 3: exactly ONE UndoEntry per drag commit.
                                let undo_entry = if undo_moves.len() == 1 {
                                    let m = &undo_moves[0];
                                    UndoEntry::RowMoved {
                                        row_id: m.row_id,
                                        old_parent_id: m.old_parent_id,
                                        old_sort_order: m.old_sort_order,
                                        new_parent_id: m.new_parent_id,
                                        new_sort_order: m.new_sort_order,
                                    }
                                } else {
                                    UndoEntry::BatchRowsMoved { moves: undo_moves }
                                };
                                this.undo.record(&active_table, undo_entry);
                                this.banner = None;
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to move rows: {err}"),
                                });
                            }
                            Err(_) => {}
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    /// Quick-add a child row under `parent_id` from the TreeGrid hover `+` button:
    /// expands `parent_id`, inserts a row with column defaults, recomputes formulas,
    /// records a single Undo entry, and enters inline edit on the primary/first editable column.
    pub fn quick_add_child_row(
        &mut self,
        parent_id: RowId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.quick_add_child_in_flight {
            return;
        }
        let (schema, sort_order) = {
            let table = self.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            if snap.schema.name.is_empty()
                || !snap.is_tree_view()
                || snap.is_grouped()
                || !snap.rows.contains_key(&parent_id)
            {
                return;
            }
            let sort_order = snap.next_sort_order_for_parent(Some(parent_id));
            (snap.schema.clone(), sort_order)
        };

        let mut values: BTreeMap<String, CellValue> =
            build_default_row_values(&schema, Some("New Child Item"));
        if let Some(primary) = schema.primary_column()
            && primary.col_type == ColType::Text
            && !primary.is_formula
            && values
                .get(&primary.name)
                .is_none_or(|v| v.display_string().trim().is_empty())
        {
            values.insert(
                primary.name.clone(),
                CellValue::Text("New Child Item".to_string()),
            );
        }

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                self.quick_add_child_in_flight = true;
                let core = core.clone();
                let target_table = schema.name.clone();
                let load_seq = self.table_load_seq;
                let values_c = values.clone();
                let mut json_map = serde_json::Map::new();
                for (k, v) in &values {
                    json_map.insert(k.clone(), v.to_plain_json());
                }
                let op = BatchRowOp::Create {
                    client_ref: None,
                    parent_id: Some(parent_id),
                    parent_ref: None,
                    sort_order: Some(sort_order),
                    values: json_map,
                };
                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail("quick_add_child");
                    let res = core
                        .batch_write_rows(&target_table, &[op], Some(&audit))
                        .await?;
                    let item = res.results.into_iter().next().ok_or_else(|| {
                        CoreError::ConstraintViolation(
                            "quick_add_child returned no result".to_string(),
                        )
                    })?;
                    let id = item.row_id.ok_or_else(|| {
                        CoreError::ConstraintViolation(
                            "quick_add_child returned no row_id".to_string(),
                        )
                    })?;
                    let now = Utc::now();
                    Ok::<RowData, CoreError>(RowData {
                        id,
                        parent_id: Some(parent_id),
                        sort_order,
                        row_version: item.row_version.unwrap_or(1),
                        values: values_c,
                        created_at: now,
                        updated_at: now,
                    })
                });
                let target_table = schema.name.clone();
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        this.quick_add_child_in_flight = false;
                        match res {
                            Ok(Ok(row)) => {
                                let rid = row.id;
                                this.undo.record(
                                    &target_table,
                                    UndoEntry::RowCreated { row: row.clone() },
                                );
                                if let Some(sum) =
                                    this.tables.iter_mut().find(|t| t.name == target_table)
                                {
                                    sum.row_count += 1;
                                }
                                if this.table_load_seq == load_seq
                                    && this.active_table_name == target_table
                                {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        snap.set_expanded(parent_id, true);
                                        snap.upsert_row(row);
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&[rid, parent_id], cx);
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                    this.focus_and_edit_new_child_row(rid, window, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Add child row failed: {err}"),
                                });
                            }
                            Err(_) => {}
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    fn focus_and_edit_new_child_row(
        &mut self,
        row_id: RowId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (display_ix, edit_col_ix) = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let display_ix = delegate.snapshot.display_index_of_row(row_id);
            let offset = delegate.data_col_offset();
            let visible_cols: Vec<&ColumnSchema> = (0..delegate.visible_column_names().len())
                .filter_map(|i| delegate.visible_column(offset + i))
                .collect();
            let edit_col_ix = find_preferred_edit_col(&visible_cols).map(|i| offset + i);
            (display_ix, edit_col_ix)
        };

        let Some(row_ix) = display_ix else {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: current_locale(cx)
                    .banner_child_created_hidden_by_filter()
                    .to_string(),
            });
            cx.notify();
            return;
        };

        self.table_state.update(cx, |table, cx| {
            table.set_selected_row(row_ix, cx);
            table.scroll_to_row(row_ix, cx);
        });
        self.sync_selection_from_row_ix(Some(row_ix), cx);
        self.banner = None;

        if let Some(col_ix) = edit_col_ix {
            self.begin_edit_at(row_ix, col_ix, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use teabloom_core::{ColumnOptions, GroupByConfig, SortDirection, SortSpec, TableSchema};

    fn make_col(id: i64, name: &str, col_type: ColType, is_formula: bool) -> ColumnSchema {
        ColumnSchema {
            id,
            table_id: 1,
            name: name.to_string(),
            display_name: name.to_string(),
            col_type,
            is_formula,
            formula_expr: is_formula.then(|| "1".to_string()),
            formula_version: 1,
            options: ColumnOptions::default(),
            width_px: 140.0,
            position: id as i32,
        }
    }

    fn make_row(
        id: RowId,
        parent_id: Option<RowId>,
        sort_order: f64,
        title: &str,
        status: Option<&str>,
    ) -> RowData {
        let now = Utc::now();
        let mut values = BTreeMap::new();
        values.insert("title".to_string(), CellValue::Text(title.to_string()));
        if let Some(st) = status {
            values.insert("status".to_string(), CellValue::Text(st.to_string()));
        }
        RowData {
            id,
            parent_id,
            sort_order,
            row_version: 1,
            values,
            created_at: now,
            updated_at: now,
        }
    }

    fn make_tree_snapshot() -> TableSnapshot {
        let schema = TableSchema {
            id: 1,
            name: "tasks".to_string(),
            display_name: "Tasks".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                make_col(1, "title", ColType::Text, false),
                make_col(2, "status", ColType::SingleSelect, false),
            ],
        };
        let rows = vec![
            make_row(1, None, 1000.0, "Root A", Some("Todo")),
            make_row(2, Some(1), 1000.0, "Child A1", Some("Todo")),
            make_row(3, Some(2), 1000.0, "Grandchild A1a", Some("Todo")),
            make_row(4, None, 2000.0, "Root B", Some("Done")),
            make_row(5, None, 3000.0, "Root C", Some("Done")),
        ];
        TableSnapshot::new(schema, rows)
    }

    fn vis_of(snap: &TableSnapshot, row_id: RowId) -> VisibleRow {
        let ix = snap.display_index_of_row(row_id).expect("row visible");
        snap.data_row_at(ix).expect("data row").clone()
    }

    #[test]
    fn classify_drop_zone_tree_vs_flat_vs_context_ancestor() {
        // Tree view: 25% / 50% / 25%
        assert_eq!(classify_drop_zone(0.0, true, false), Some(RowDropPosition::Before));
        assert_eq!(classify_drop_zone(0.24, true, false), Some(RowDropPosition::Before));
        assert_eq!(classify_drop_zone(0.25, true, false), Some(RowDropPosition::Into));
        assert_eq!(classify_drop_zone(0.50, true, false), Some(RowDropPosition::Into));
        assert_eq!(classify_drop_zone(0.75, true, false), Some(RowDropPosition::Into));
        assert_eq!(classify_drop_zone(0.76, true, false), Some(RowDropPosition::After));
        assert_eq!(classify_drop_zone(1.0, true, false), Some(RowDropPosition::After));

        // Flat view: 50% / 50%
        assert_eq!(classify_drop_zone(0.0, false, false), Some(RowDropPosition::Before));
        assert_eq!(classify_drop_zone(0.49, false, false), Some(RowDropPosition::Before));
        assert_eq!(classify_drop_zone(0.50, false, false), Some(RowDropPosition::After));
        assert_eq!(classify_drop_zone(1.0, false, false), Some(RowDropPosition::After));

        // Context ancestor placeholder: only Into in tree view
        assert_eq!(classify_drop_zone(0.05, true, true), Some(RowDropPosition::Into));
        assert_eq!(classify_drop_zone(0.95, true, true), Some(RowDropPosition::Into));
        assert_eq!(classify_drop_zone(0.50, false, true), None);
    }

    #[test]
    fn resolve_drop_before_into_after_and_expanded_parent_after() {
        let mut snap = make_tree_snapshot();
        snap.expand_all();

        // Drag Root C (5) Before Root A (1) -> root level, after_sibling = None
        let vis_1 = vis_of(&snap, 1);
        let RowDropResolution::Allowed(t_before) =
            resolve_row_drop_for_row(&snap, &[5], &vis_1, 0.1, false)
        else {
            panic!("expected Allowed");
        };
        assert_eq!(t_before.position, RowDropPosition::Before);
        assert_eq!(t_before.new_parent_id, None);
        assert_eq!(t_before.after_sibling, None);
        assert_eq!(t_before.indicator_depth, 0);

        // Drag Root C (5) Into Root A (1) -> child of 1, after_sibling = Some(2)
        let RowDropResolution::Allowed(t_into) =
            resolve_row_drop_for_row(&snap, &[5], &vis_1, 0.5, false)
        else {
            panic!("expected Allowed");
        };
        assert_eq!(t_into.position, RowDropPosition::Into);
        assert_eq!(t_into.new_parent_id, Some(1));
        assert_eq!(t_into.after_sibling, Some(2));
        assert_eq!(t_into.indicator_depth, 1);

        // Drag Root C (5) After expanded Root A (1, which has children) -> first child of 1!
        let RowDropResolution::Allowed(t_after_exp) =
            resolve_row_drop_for_row(&snap, &[5], &vis_1, 0.9, false)
        else {
            panic!("expected Allowed");
        };
        assert_eq!(t_after_exp.position, RowDropPosition::After);
        assert_eq!(t_after_exp.new_parent_id, Some(1));
        assert_eq!(t_after_exp.after_sibling, None);
        assert_eq!(t_after_exp.indicator_depth, 1);

        // Collapse Root A (1): now After Root A inserts as sibling right after 1.
        snap.set_expanded(1, false);
        let vis_1_collapsed = vis_of(&snap, 1);
        let RowDropResolution::Allowed(t_after_col) =
            resolve_row_drop_for_row(&snap, &[5], &vis_1_collapsed, 0.9, false)
        else {
            panic!("expected Allowed");
        };
        assert_eq!(t_after_col.position, RowDropPosition::After);
        assert_eq!(t_after_col.new_parent_id, None);
        assert_eq!(t_after_col.after_sibling, Some(1));
        assert_eq!(t_after_col.indicator_depth, 0);
    }

    #[test]
    fn resolve_drop_blocks_self_and_descendant_cycles_explicitly() {
        let mut snap = make_tree_snapshot();
        snap.expand_all();

        let vis_1 = vis_of(&snap, 1);
        let vis_2 = vis_of(&snap, 2);
        let vis_3 = vis_of(&snap, 3);

        // Self drop -> Blocked(SelfOrDescendant)
        assert_eq!(
            resolve_row_drop_for_row(&snap, &[1], &vis_1, 0.5, false),
            RowDropResolution::Blocked {
                anchor: RowDropAnchor::Row(1),
                reason: RowDropBlockReason::SelfOrDescendant,
            }
        );

        // Descendant drops (Before, Into, After) -> Blocked(SelfOrDescendant)
        for vis in [&vis_2, &vis_3] {
            for ratio in [0.1, 0.5, 0.9] {
                assert_eq!(
                    resolve_row_drop_for_row(&snap, &[1], vis, ratio, false),
                    RowDropResolution::Blocked {
                        anchor: RowDropAnchor::Row(vis.row_id),
                        reason: RowDropBlockReason::SelfOrDescendant,
                    }
                );
            }
        }

        // Strict no-ops: Root B (4) Before Root C (5), Root C (5) After Root B (4)
        let vis_4 = vis_of(&snap, 4);
        let vis_5 = vis_of(&snap, 5);
        assert_eq!(
            resolve_row_drop_for_row(&snap, &[4], &vis_5, 0.1, false),
            RowDropResolution::NoOp
        );
        assert_eq!(
            resolve_row_drop_for_row(&snap, &[5], &vis_4, 0.9, false),
            RowDropResolution::NoOp
        );
    }

    #[test]
    fn resolve_drop_pull_left_and_root_zones_promote_to_top_level() {
        let mut snap = make_tree_snapshot();
        snap.expand_all();

        // Pull-left on After Grandchild A1a (3) while dragging Child A1 (2) -> Blocked because 3 is descendant of 2
        let vis_3 = vis_of(&snap, 3);
        assert_eq!(
            resolve_row_drop_for_row(&snap, &[2], &vis_3, 0.9, true),
            RowDropResolution::Blocked {
                anchor: RowDropAnchor::Row(3),
                reason: RowDropBlockReason::SelfOrDescendant,
            }
        );

        // Drag Grandchild A1a (3) After Child A1 (2) with pull_left_to_root=true -> promotes to root after Root A (1)!
        let vis_2 = vis_of(&snap, 2);
        let RowDropResolution::Allowed(promoted) =
            resolve_row_drop_for_row(&snap, &[3], &vis_2, 0.9, true)
        else {
            panic!("expected Allowed root promotion");
        };
        assert_eq!(promoted.new_parent_id, None);
        assert_eq!(promoted.after_sibling, Some(1));
        assert_eq!(promoted.indicator_depth, 0);
        assert!(promoted.promotes_to_root);

        // Drag Child A1 (2) to TopRoot -> promotes to first root!
        let RowDropResolution::Allowed(top) = resolve_row_drop_for_root_zone(&snap, &[2], true)
        else {
            panic!("expected Allowed TopRoot");
        };
        assert_eq!(top.anchor, RowDropAnchor::TopRoot);
        assert_eq!(top.new_parent_id, None);
        assert_eq!(top.after_sibling, None);
        assert_eq!(top.indicator_depth, 0);
        assert!(top.promotes_to_root);

        // Drag Child A1 (2) to BottomRoot -> promotes to last root (after Root C = 5)!
        let RowDropResolution::Allowed(bottom) = resolve_row_drop_for_root_zone(&snap, &[2], false)
        else {
            panic!("expected Allowed BottomRoot");
        };
        assert_eq!(bottom.anchor, RowDropAnchor::BottomRoot);
        assert_eq!(bottom.new_parent_id, None);
        assert_eq!(bottom.after_sibling, Some(5));
        assert_eq!(bottom.indicator_depth, 0);
        assert!(bottom.promotes_to_root);
    }

    #[test]
    fn resolve_drop_sort_active_blocks_reorder_but_allows_reparenting() {
        let mut snap = make_tree_snapshot();
        snap.expand_all();
        snap.set_sort(Some(SortSpec {
            column_name: "title".to_string(),
            direction: SortDirection::Ascending,
        }));

        // Same-parent sibling reorder: Root C (5) Before Root A (1) -> Blocked(SortActiveSameParent)
        let vis_1 = vis_of(&snap, 1);
        assert_eq!(
            resolve_row_drop_for_row(&snap, &[5], &vis_1, 0.1, false),
            RowDropResolution::Blocked {
                anchor: RowDropAnchor::Row(1),
                reason: RowDropBlockReason::SortActiveSameParent,
            }
        );

        // Reparenting via Into: Root C (5) Into Root A (1) -> Allowed!
        let RowDropResolution::Allowed(into_sorted) =
            resolve_row_drop_for_row(&snap, &[5], &vis_1, 0.5, false)
        else {
            panic!("expected reparenting Into to remain allowed when sorted");
        };
        assert_eq!(into_sorted.new_parent_id, Some(1));

        // Reparenting via TopRoot: Child A1 (2) -> TopRoot -> Allowed!
        let RowDropResolution::Allowed(promote_sorted) =
            resolve_row_drop_for_root_zone(&snap, &[2], true)
        else {
            panic!("expected promoting nested row to root to remain allowed when sorted");
        };
        assert_eq!(promote_sorted.new_parent_id, None);
        assert!(promote_sorted.promotes_to_root);

        // Already-root row to TopRoot while sorted -> Blocked(SortActiveSameParent)
        assert_eq!(
            resolve_row_drop_for_root_zone(&snap, &[5], true),
            RowDropResolution::Blocked {
                anchor: RowDropAnchor::TopRoot,
                reason: RowDropBlockReason::SortActiveSameParent,
            }
        );
    }

    #[test]
    fn resolve_drop_grouped_allows_same_group_and_rejects_cross_group() {
        let mut snap = make_tree_snapshot();
        snap.set_group_by(Some(GroupByConfig {
            column: "status".to_string(),
            aggregations: BTreeMap::new(),
        }));

        // Root A (1, Todo), Child A1 (2, Todo), Grandchild A1a (3, Todo)
        // Root B (4, Done), Root C (5, Done)
        let vis_1 = vis_of(&snap, 1);
        let vis_4 = vis_of(&snap, 4);

        // Cross-group: Root C (5, Done) onto Root A (1, Todo) -> Blocked(CrossGroup)
        for ratio in [0.1, 0.5, 0.9] {
            assert_eq!(
                resolve_row_drop_for_row(&snap, &[5], &vis_1, ratio, false),
                RowDropResolution::Blocked {
                    anchor: RowDropAnchor::Row(1),
                    reason: RowDropBlockReason::CrossGroup,
                }
            );
        }

        // Same-group reorder: Root C (5, Done) Before Root B (4, Done) -> Allowed with preserve_parent!
        let RowDropResolution::Allowed(same_grp_reorder) =
            resolve_row_drop_for_row(&snap, &[5], &vis_4, 0.1, false)
        else {
            panic!("expected same-group reorder to be allowed");
        };
        assert_eq!(same_grp_reorder.position, RowDropPosition::Before);
        assert!(same_grp_reorder.preserve_parent);
        assert_eq!(same_grp_reorder.after_sibling, None);

        // Same-group reparenting: Root C (5, Done) Into Root B (4, Done) -> Allowed!
        let RowDropResolution::Allowed(same_grp_into) =
            resolve_row_drop_for_row(&snap, &[5], &vis_4, 0.5, false)
        else {
            panic!("expected same-group Into reparenting to be allowed");
        };
        assert_eq!(same_grp_into.position, RowDropPosition::Into);
        assert_eq!(same_grp_into.new_parent_id, Some(4));
        assert!(!same_grp_into.preserve_parent);

        // Same-group cycle still blocked: Root A (1, Todo) Into Child A1 (2, Todo) -> Blocked(SelfOrDescendant)
        let vis_2 = vis_of(&snap, 2);
        assert_eq!(
            resolve_row_drop_for_row(&snap, &[1], &vis_2, 0.5, false),
            RowDropResolution::Blocked {
                anchor: RowDropAnchor::Row(2),
                reason: RowDropBlockReason::SelfOrDescendant,
            }
        );
    }

    #[test]
    fn dedupe_drag_roots_keeps_top_level_ancestors_and_relative_order() {
        let snap = make_tree_snapshot();
        // Selected: Root C (5), Child A1 (2), Root A (1), Grandchild A1a (3), Root B (4)
        // Root A (1) is ancestor of 2 and 3 -> 2 and 3 dropped; relative order [5, 1, 4] preserved!
        assert_eq!(dedupe_drag_roots(&snap, &[5, 2, 1, 3, 4]), vec![5, 1, 4]);
        // Only Child A1 (2) and Grandchild A1a (3) -> keeps [2]
        assert_eq!(dedupe_drag_roots(&snap, &[2, 3]), vec![2]);
        // Duplicate IDs removed cleanly
        assert_eq!(dedupe_drag_roots(&snap, &[4, 5, 4]), vec![4, 5]);
    }

    #[test]
    fn plan_row_drag_batch_generates_single_transaction_ops_and_preserves_order() {
        let mut snap = make_tree_snapshot();
        snap.expand_all();

        // Multi-select Root B (4) and Root C (5), drop Before Root A (1)
        let vis_1 = vis_of(&snap, 1);
        let RowDropResolution::Allowed(target) =
            resolve_row_drop_for_row(&snap, &[4, 5], &vis_1, 0.1, false)
        else {
            panic!("expected Allowed");
        };
        let plan = plan_row_drag_batch(&snap, &[4, 5], target).expect("plan batch");
        assert_eq!(plan.ops.len(), 2);
        assert_eq!(plan.undo_moves.len(), 2);
        assert_eq!(plan.undo_moves[0].row_id, 4);
        assert_eq!(plan.undo_moves[1].row_id, 5);
        assert!(plan.undo_moves[0].new_sort_order < plan.undo_moves[1].new_sort_order);
        assert!(plan.undo_moves[1].new_sort_order < snap.rows[&1].sort_order);

        // Apply locally and verify visible root order: 4, 5, 1 (with subtree 2, 3 intact!)
        apply_planned_row_drag_local(&mut snap, &plan.undo_moves, &HashMap::new(), None);
        let visible_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|v| v.row_id).collect();
        assert_eq!(visible_ids, vec![4, 5, 1, 2, 3]);
    }

    #[test]
    fn plan_row_drag_batch_rebalances_tight_gaps_atomically_within_same_batch() {
        let schema = TableSchema {
            id: 1,
            name: "tasks".to_string(),
            display_name: "Tasks".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![make_col(1, "title", ColType::Text, false)],
        };
        let rows = vec![
            make_row(1, None, 1000.0, "A", None),
            make_row(2, None, 1000.0 + 1e-10, "B", None),
            make_row(3, None, 2000.0, "C", None),
            make_row(4, None, 3000.0, "D", None),
        ];
        let mut snap = TableSnapshot::new(schema, rows);
        let vis_2 = vis_of(&snap, 2);
        let RowDropResolution::Allowed(target) =
            resolve_row_drop_for_row(&snap, &[3, 4], &vis_2, 0.1, false)
        else {
            panic!("expected Allowed");
        };
        let plan = plan_row_drag_batch(&snap, &[3, 4], target).expect("plan rebalance");
        // Includes rebalanced sibling(s) + 2 dragged rows in ONE batch!
        assert!(plan.ops.len() >= 3);
        assert_eq!(plan.ops.len(), plan.undo_moves.len());

        apply_planned_row_drag_local(&mut snap, &plan.undo_moves, &HashMap::new(), None);
        let visible_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|v| v.row_id).collect();
        assert_eq!(visible_ids, vec![1, 3, 4, 2]);
    }

    #[test]
    fn resolve_drop_context_ancestor_allows_only_into() {
        let mut snap = make_tree_snapshot();
        snap.expand_all();
        snap.set_filter("A1a".to_string());
        let vis_1 = vis_of(&snap, 1);
        assert!(vis_1.is_context_ancestor);

        let RowDropResolution::Allowed(t) =
            resolve_row_drop_for_row(&snap, &[5], &vis_1, 0.1, false)
        else {
            panic!("expected Allowed Into on context ancestor");
        };
        assert_eq!(t.position, RowDropPosition::Into);
        assert_eq!(t.new_parent_id, Some(1));
    }

    #[test]
    fn resolve_drop_flat_view_sibling_reorder() {
        let mut snap = make_tree_snapshot();
        snap.schema.tree_enabled = false;
        snap.rebuild_index();

        let vis_1 = vis_of(&snap, 1);
        let RowDropResolution::Allowed(t_before) =
            resolve_row_drop_for_row(&snap, &[5], &vis_1, 0.3, false)
        else {
            panic!("expected Allowed Before");
        };
        assert_eq!(t_before.position, RowDropPosition::Before);
        assert_eq!(t_before.new_parent_id, None);
        assert_eq!(t_before.after_sibling, None);

        let RowDropResolution::Allowed(t_after) =
            resolve_row_drop_for_row(&snap, &[5], &vis_1, 0.7, false)
        else {
            panic!("expected Allowed After");
        };
        assert_eq!(t_after.position, RowDropPosition::After);
        assert_eq!(t_after.new_parent_id, None);
        assert_eq!(t_after.after_sibling, Some(1));
    }

    #[test]
    fn count_descendants_returns_subtree_size() {
        let snap = make_tree_snapshot();
        assert_eq!(count_descendants(&snap, 1), 2);
        assert_eq!(count_descendants(&snap, 2), 1);
        assert_eq!(count_descendants(&snap, 3), 0);
        assert_eq!(count_descendants(&snap, 4), 0);
        assert_eq!(count_batch_descendants(&snap, &[1, 4]), 2);
    }

    #[test]
    fn find_preferred_edit_col_falls_back_past_formula_and_boolean() {
        let f_col = make_col(1, "total", ColType::Formula, true);
        let b_col = make_col(2, "done", ColType::Boolean, false);
        let t_col = make_col(3, "title", ColType::Text, false);

        assert_eq!(find_preferred_edit_col(&[&t_col, &f_col, &b_col]), Some(0));
        assert_eq!(find_preferred_edit_col(&[&f_col, &b_col, &t_col]), Some(2));
        assert_eq!(find_preferred_edit_col(&[&f_col, &b_col]), Some(1));
        assert_eq!(find_preferred_edit_col(&[&f_col]), None);
    }

    #[test]
    fn batch_write_rows_move_node_commits_atomically_and_rolls_back_on_error() {
        use teabloom_core::{CoreService, FormulaEngine, InMemoryStore};

        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let store = InMemoryStore::with_sample_tables();
            let core = CoreService::from_store(store, FormulaEngine::new());
            let table_name = "todos".to_string();
            let snap = core
                .load_table_snapshot(&table_name)
                .await
                .expect("load snapshot");

            // Pick two top-level roots (1 and 6 in demo seed) and verify batch move persists atomically.
            let roots: Vec<RowId> = snap.siblings_of(None);
            assert!(roots.len() >= 2, "demo table should have >= 2 roots");
            let first_root = roots[0];
            let second_root = roots[1];

            // Plan moving a child of first_root Into second_root via single-tx batch_write_rows.
            let child_of_first = snap.siblings_of(Some(first_root))[0];
            let vis_second = vis_of(&snap, second_root);
            let RowDropResolution::Allowed(target) =
                resolve_row_drop_for_row(&snap, &[child_of_first], &vis_second, 0.5, false)
            else {
                panic!("expected Allowed Into move");
            };
            let plan = plan_row_drag_batch(&snap, &[child_of_first], target).expect("plan");
            assert_eq!(plan.ops.len(), 1);
            core.batch_write_rows(&table_name, &plan.ops, Some(&AuditContext::desktop()))
                .await
                .expect("single-tx batch move succeeds");

            // Reload from CoreService and verify parent_id & sort_order persisted!
            let reloaded = core
                .load_table_snapshot(&table_name)
                .await
                .expect("reload snapshot");
            assert_eq!(
                reloaded.row(child_of_first).and_then(|r| r.parent_id),
                Some(second_root)
            );
            assert_eq!(
                reloaded.row(child_of_first).map(|r| r.sort_order),
                Some(plan.undo_moves[0].new_sort_order)
            );

            // Now test ATOMIC ROLLBACK: op 0 is a valid move (child_of_first -> root),
            // op 1 is an invalid cyclic move (second_root -> self).
            let before_parent = reloaded.row(child_of_first).and_then(|r| r.parent_id);
            let before_order = reloaded.row(child_of_first).map(|r| r.sort_order);
            let failing_ops = vec![
                BatchRowOp::MoveNode {
                    id: Some(child_of_first),
                    client_ref: None,
                    new_parent_id: None,
                    new_parent_ref: None,
                    new_sort_order: Some(9999.0),
                },
                BatchRowOp::MoveNode {
                    id: Some(second_root),
                    client_ref: None,
                    new_parent_id: Some(second_root), // self-cycle -> must fail!
                    new_parent_ref: None,
                    new_sort_order: Some(1000.0),
                },
            ];
            let err = core
                .batch_write_rows(&table_name, &failing_ops, Some(&AuditContext::desktop()))
                .await
                .expect_err("self-cycle op in batch must fail");
            assert!(
                matches!(err, CoreError::CycleDetected { .. })
                    || err.to_string().to_lowercase().contains("cycle"),
                "unexpected error: {err}"
            );

            // Reload from CoreService: op 0 MUST have been completely rolled back!
            let after_fail = core
                .load_table_snapshot(&table_name)
                .await
                .expect("reload after rollback");
            assert_eq!(
                after_fail.row(child_of_first).and_then(|r| r.parent_id),
                before_parent
            );
            assert_eq!(
                after_fail.row(child_of_first).map(|r| r.sort_order),
                before_order
            );
        });
    }

    #[gpui_kit::test]
    fn gpui_row_drag_works_with_hidden_row_numbers_fast_drop_and_single_undo(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{
            MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput, point, px,
        };
        use crate::i18n::I18n;
        use crate::panels::register_builtin_panels;
        use crate::runtime::TokioBridge;

        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_shell::init(cx);
            cx.set_global(I18n::from_config(None));
            register_builtin_panels(cx);
        });

        let tokio = TokioBridge::new();
        let window_handle = cx.add_window(move |window, cx| WorkspaceView::new(tokio, window, cx));
        cx.run_until_parked();

        // Hide row numbers (AC-D1) so the gutter collapses into the compact 22px drag-handle strip!
        cx.update_window(window_handle.into(), |view, window, cx| {
            let ws = view.downcast::<WorkspaceView>().unwrap();
            ws.update(cx, |ws, cx| {
                ws.toggle_row_numbers(window, cx);
            });
            gpui_kit::test::TestWindowExt::render_frame(window, cx);
            let tbl = ws.read(cx).table_state.read(cx);
            assert!(tbl.delegate().has_row_num_col());
            assert_eq!(tbl.delegate().row_handle_col_width_px(), 22.0);
        })
        .unwrap();

        // Locate row 0 (id=1) and row 5 (id=6) Y coordinates and find compact drag handle X coordinate.
        let mut r0_top = None;
        let mut r5_top = None;
        cx.update_window(window_handle.into(), |view, window, cx| {
            let ws = view.downcast::<WorkspaceView>().unwrap();
            let mut y = 100.0_f32;
            while y < 500.0 {
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position: point(px(360.0), px(y)),
                        pressed_button: None,
                        modifiers: Default::default(),
                    }),
                    cx,
                );
                gpui_kit::test::TestWindowExt::render_frame(window, cx);
                if let Some(hid) = ws.read(cx).table_state.read(cx).delegate().hovered_row_id {
                    if hid == 1 && r0_top.is_none() {
                        r0_top = Some(y);
                    }
                    if hid == 6 && r5_top.is_none() {
                        r5_top = Some(y);
                    }
                }
                y += 2.0;
            }
        })
        .unwrap();
        let (r0_y, r5_y) = (r0_top.expect("found row 0"), r5_top.expect("found row 5"));

        // Find the compact 22px handle x coordinate (starts right after 34px select col).
        let mut handle_x = None;
        for probe_x in (240..360).step_by(4) {
            cx.update_window(window_handle.into(), |_view, window, cx| {
                let p = point(px(probe_x as f32), px(r5_y + 12.0));
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position: p,
                        pressed_button: None,
                        modifiers: Default::default(),
                    }),
                    cx,
                );
                gpui_kit::test::TestWindowExt::render_frame(window, cx);
                window.dispatch_event(
                    PlatformInput::MouseDown(MouseDownEvent {
                        position: p,
                        button: MouseButton::Left,
                        modifiers: Default::default(),
                        click_count: 1,
                        first_mouse: false,
                    }),
                    cx,
                );
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position: point(px(probe_x as f32), px(r5_y + 20.0)),
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Default::default(),
                    }),
                    cx,
                );
                if cx.has_active_drag() && handle_x.is_none() {
                    handle_x = Some(probe_x as f32);
                }
                cx.stop_active_drag(window);
                window.dispatch_event(
                    PlatformInput::MouseUp(MouseUpEvent {
                        position: point(px(probe_x as f32), px(r5_y + 20.0)),
                        button: MouseButton::Left,
                        modifiers: Default::default(),
                        click_count: 1,
                    }),
                    cx,
                );
                gpui_kit::test::TestWindowExt::render_frame(window, cx);
            })
            .unwrap();
            if handle_x.is_some() {
                break;
            }
        }
        let hx = handle_x.expect("compact drag handle must start drag even with row numbers hidden");

        // Test 1: FAST 1-MOVE DRAG (CTO 1: WASM/fast drag without intermediate render!)
        // Drag Row 5 (id=6) straight onto top 10% of Row 0 (id=1) in a SINGLE move + MouseUp!
        cx.update_window(window_handle.into(), |_view, window, cx| {
            let start = point(px(hx), px(r5_y + 12.0));
            let drop_pt = point(px(hx + 60.0), px(r0_y + 3.0));
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: start,
                    pressed_button: None,
                    modifiers: Default::default(),
                }),
                cx,
            );
            gpui_kit::test::TestWindowExt::render_frame(window, cx);
            window.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    position: start,
                    button: MouseButton::Left,
                    modifiers: Default::default(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                PlatformInput::MouseMove(MouseMoveEvent {
                    position: drop_pt,
                    pressed_button: Some(MouseButton::Left),
                    modifiers: Default::default(),
                }),
                cx,
            );
            assert!(cx.has_active_drag(), "drag must be active after fast move");
            window.dispatch_event(
                PlatformInput::MouseUp(MouseUpEvent {
                    position: drop_pt,
                    button: MouseButton::Left,
                    modifiers: Default::default(),
                    click_count: 1,
                }),
                cx,
            );
            gpui_kit::test::TestWindowExt::render_frame(window, cx);
        })
        .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(120));
        cx.run_until_parked();

        // Verify Row 6 moved BEFORE Row 1 AND Undo restores it in 1 step!
        cx.update_window(window_handle.into(), |view, window, cx| {
            let ws = view.downcast::<WorkspaceView>().unwrap();
            let vis: Vec<RowId> = ws
                .read(cx)
                .table_state
                .read(cx)
                .delegate()
                .snapshot
                .tree
                .visible_rows
                .iter()
                .map(|v| v.row_id)
                .collect();
            assert_eq!(vis[0], 6, "fast 1-move drag must commit Row 6 before Row 1: {vis:?}");
            assert_eq!(
                ws.read(cx).table_state.read(cx).delegate().row_drop_preview,
                None,
                "drop preview must be cleared after drop"
            );

            // Single Undo restores original order [1, ..., 6, ...]
            ws.update(cx, |ws, cx| {
                ws.perform_undo(window, cx);
            });
        })
        .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(120));
        cx.run_until_parked();

        cx.update_window(window_handle.into(), |view, _window, cx| {
            let ws = view.downcast::<WorkspaceView>().unwrap();
            let vis: Vec<RowId> = ws
                .read(cx)
                .table_state
                .read(cx)
                .delegate()
                .snapshot
                .tree
                .visible_rows
                .iter()
                .map(|v| v.row_id)
                .collect();
            assert_eq!(vis[0], 1, "single Undo must restore Row 1 to first: {vis:?}");
        })
        .unwrap();

        // Test 2: AC-D3 Sort active -> same-parent reorder blocked with explicit banner hint,
        // while reparenting (Into) succeeds and preserves active sort!
        cx.update_window(window_handle.into(), |view, window, cx| {
            let ws = view.downcast::<WorkspaceView>().unwrap();
            ws.update(cx, |ws, cx| {
                ws.set_view_sort(
                    Some(SortSpec {
                        column_name: "title".to_string(),
                        direction: SortDirection::Ascending,
                    }),
                    window,
                    cx,
                );
                // Same-parent reorder (Root 6 Before Root 1) -> blocked with banner hint!
                ws.commit_row_drag_drop(
                    vec![6],
                    RowDropAnchor::Row(1),
                    Some(0.1),
                    false,
                    window,
                    cx,
                );
                let banner_text = ws
                    .banner
                    .as_ref()
                    .map(|b| b.text.clone())
                    .unwrap_or_default();
                assert_eq!(
                    banner_text,
                    current_locale(cx).banner_sort_active_reorder_blocked()
                );
                assert!(
                    !ws.table_state.read(cx).delegate().snapshot.sorts.is_empty(),
                    "active sort must NOT be cleared on blocked reorder"
                );

                // Reparenting (Root 6 Into Root 1) -> ALLOWED while keeping active sort!
                ws.commit_row_drag_drop(
                    vec![6],
                    RowDropAnchor::Row(1),
                    Some(0.5),
                    false,
                    window,
                    cx,
                );
            });
        })
        .unwrap();

        std::thread::sleep(std::time::Duration::from_millis(120));
        cx.run_until_parked();

        cx.update_window(window_handle.into(), |view, _window, cx| {
            let ws = view.downcast::<WorkspaceView>().unwrap();
            let snap = &ws.read(cx).table_state.read(cx).delegate().snapshot;
            assert_eq!(
                snap.row(6).and_then(|r| r.parent_id),
                Some(1),
                "reparenting Into must succeed while Sort is active"
            );
            assert!(
                !snap.sorts.is_empty(),
                "active sort must remain intact after reparenting"
            );
        })
        .unwrap();

        // Test 3: AC-D4 Multi-select batch drag + single UndoEntry!
        // Clear sort, undo previous reparent so we have clean hierarchy, then batch-move [7, 8] -> TopRoot.
        cx.update_window(window_handle.into(), |view, window, cx| {
            let ws = view.downcast::<WorkspaceView>().unwrap();
            ws.update(cx, |ws, cx| {
                ws.set_view_sort(None, window, cx);
                ws.perform_undo(window, cx);
            });
        })
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        cx.run_until_parked();

        cx.update_window(window_handle.into(), |view, window, cx| {
            let ws = view.downcast::<WorkspaceView>().unwrap();
            ws.update(cx, |ws, cx| {
                // Move children [7, 8] (both under Root 6) to TopRoot in ONE batch drag!
                ws.commit_row_drag_drop(
                    vec![7, 8],
                    RowDropAnchor::TopRoot,
                    None,
                    false,
                    window,
                    cx,
                );
            });
        })
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        cx.run_until_parked();

        cx.update_window(window_handle.into(), |view, window, cx| {
            let ws = view.downcast::<WorkspaceView>().unwrap();
            {
                let snap = &ws.read(cx).table_state.read(cx).delegate().snapshot;
                assert_eq!(snap.row(7).and_then(|r| r.parent_id), None);
                assert_eq!(snap.row(8).and_then(|r| r.parent_id), None);
                let vis: Vec<RowId> = snap.tree.visible_rows.iter().map(|v| v.row_id).collect();
                assert_eq!(vis[0], 7, "relative order [7, 8] preserved at top: {vis:?}");
                assert_eq!(vis[1], 8, "relative order [7, 8] preserved at top: {vis:?}");
            }
            // Single Undo restores BOTH 7 and 8 back under parent 6!
            ws.update(cx, |ws, cx| {
                ws.perform_undo(window, cx);
            });
        })
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(120));
        cx.run_until_parked();

        cx.update_window(window_handle.into(), |view, _window, cx| {
            let ws = view.downcast::<WorkspaceView>().unwrap();
            let snap = &ws.read(cx).table_state.read(cx).delegate().snapshot;
            assert_eq!(
                snap.row(7).and_then(|r| r.parent_id),
                Some(6),
                "single Undo must restore row 7 under parent 6"
            );
            assert_eq!(
                snap.row(8).and_then(|r| r.parent_id),
                Some(6),
                "single Undo must restore row 8 under parent 6"
            );
        })
        .unwrap();
    }
}
