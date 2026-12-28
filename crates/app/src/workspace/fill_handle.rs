use std::collections::HashMap;

use chrono::{Duration, Utc};
use gpui_kit::{Context, Window};
use teabloom_core::{
    AuditContext, BatchRowOp, CellValue, ColType, MAX_BATCH_ROW_OPS, RowId,
};

use crate::i18n::current_locale;
use crate::undo::UndoEntry;

use super::*;

/// Active drag state for the Excel-style bottom-right cell fill handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillDragState {
    pub anchor_row_ix: usize,
    pub col_ix: usize,
    pub col_name: String,
    pub source_row_id: RowId,
    pub current_row_ix: usize,
}

impl FillDragState {
    pub fn range(&self) -> (usize, usize) {
        if self.anchor_row_ix <= self.current_row_ix {
            (self.anchor_row_ix, self.current_row_ix)
        } else {
            (self.current_row_ix, self.anchor_row_ix)
        }
    }

    pub fn is_in_range(&self, row_ix: usize, col_ix: usize) -> bool {
        if col_ix != self.col_ix {
            return false;
        }
        let (start, end) = self.range();
        row_ix >= start && row_ix <= end
    }

    pub fn is_target_cell(&self, row_ix: usize, col_ix: usize) -> bool {
        self.is_in_range(row_ix, col_ix) && row_ix != self.anchor_row_ix
    }

    pub fn has_targets(&self) -> bool {
        self.current_row_ix != self.anchor_row_ix
    }
}

impl WorkspaceView {
    pub fn start_fill_drag(
        &mut self,
        anchor_row_ix: usize,
        col_ix: usize,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let info = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            if delegate.is_quick_add_row(anchor_row_ix) {
                return;
            }
            let Some(col) = delegate.visible_column(col_ix) else {
                return;
            };
            if col.is_virtual() {
                return;
            }
            let Some(vis) = delegate.snapshot.data_row_at(anchor_row_ix) else {
                return;
            };
            (col.name.clone(), vis.row_id)
        };
        let (col_name, source_row_id) = info;
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.active_edit = None;
            delegate.fill_drag = Some(FillDragState {
                anchor_row_ix,
                col_ix,
                col_name,
                source_row_id,
                current_row_ix: anchor_row_ix,
            });
            cx.notify();
        });
        cx.notify();
    }

    pub fn update_fill_drag(&mut self, target_row_ix: usize, cx: &mut Context<Self>) {
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            let max_row = delegate.snapshot.display_count().saturating_sub(1);
            let clamped = target_row_ix.min(max_row);
            if let Some(drag) = &mut delegate.fill_drag
                && drag.current_row_ix != clamped
            {
                drag.current_row_ix = clamped;
                cx.notify();
            }
        });
    }

    pub fn cancel_fill_drag(&mut self, cx: &mut Context<Self>) -> bool {
        let had = self.table_state.update(cx, |table, cx| {
            let had = table.delegate_mut().fill_drag.take().is_some();
            if had {
                cx.notify();
            }
            had
        });
        if had {
            cx.notify();
        }
        had
    }

    pub fn has_active_fill_drag(&self, cx: &App) -> bool {
        self.table_state.read(cx).delegate().fill_drag.is_some()
    }

    pub fn finish_fill_drag(
        &mut self,
        series_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let drag = self.table_state.update(cx, |table, cx| {
            let d = table.delegate_mut().fill_drag.take();
            if d.is_some() {
                cx.notify();
            }
            d
        });
        let Some(drag) = drag else {
            return;
        };
        if !drag.has_targets() {
            return;
        }
        self.execute_range_fill(
            drag.anchor_row_ix,
            drag.current_row_ix,
            drag.col_name,
            series_mode,
            window,
            cx,
        );
    }

    /// Excel-style double-click on the fill handle: fill downward from `anchor_row_ix`
    /// to the last visible data row in the grid.
    pub fn fill_down_to_bottom(
        &mut self,
        anchor_row_ix: usize,
        col_ix: usize,
        series_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        self.cancel_fill_drag(cx);
        let plan = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let total = delegate.snapshot.display_count();
            if total == 0 || anchor_row_ix + 1 >= total {
                return;
            }
            let Some(col) = delegate.visible_column(col_ix) else {
                return;
            };
            if col.is_virtual() {
                return;
            }
            (col.name.clone(), total - 1)
        };
        self.execute_range_fill(anchor_row_ix, plan.1, plan.0, series_mode, window, cx);
    }

    /// Fill the currently multi-selected rows in `col_name` using `source_row_id`'s value
    /// (accessible from the cell right-click context menu when multiple rows are selected).
    pub fn fill_selected_rows_from_cell(
        &mut self,
        source_row_id: RowId,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let target_ids = self.multi_selected_row_ids_in_order(cx);
        if target_ids.is_empty() {
            return;
        }
        let changes: Vec<(RowId, CellValue, CellValue)> = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            let Some(col) = snap.schema.column_by_name(&col_name) else {
                return;
            };
            if col.is_virtual() {
                return;
            }
            let Some(src_row) = snap.row(source_row_id) else {
                return;
            };
            let src_val = src_row.get(&col_name).clone();
            target_ids
                .into_iter()
                .filter(|&id| id != source_row_id)
                .filter_map(|id| {
                    let old_val = snap.row(id)?.get(&col_name).clone();
                    if old_val == src_val {
                        None
                    } else {
                        Some((id, old_val, src_val.clone()))
                    }
                })
                .collect()
        };
        if !changes.is_empty() {
            self.apply_heterogeneous_batch_cell_edits(col_name, changes, "fill_handle", window, cx);
        }
    }

    fn execute_range_fill(
        &mut self,
        anchor_row_ix: usize,
        end_row_ix: usize,
        col_name: String,
        series_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || anchor_row_ix == end_row_ix {
            return;
        }

        let (changes, used_series) = {
            let table = self.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            let Some(col) = snap.schema.column_by_name(&col_name) else {
                return;
            };
            if col.is_virtual() {
                return;
            }
            let Some(anchor_vis) = snap.data_row_at(anchor_row_ix) else {
                return;
            };
            let Some(anchor_row) = snap.row(anchor_vis.row_id) else {
                return;
            };
            let source_val = anchor_row.get(&col_name).clone();

            let (direction, target_indices): (i64, Vec<usize>) = if end_row_ix > anchor_row_ix {
                (1, ((anchor_row_ix + 1)..=end_row_ix).collect())
            } else {
                (-1, (end_row_ix..anchor_row_ix).rev().collect())
            };

            let target_ids: Vec<RowId> = target_indices
                .into_iter()
                .filter_map(|ix| snap.data_row_at(ix).map(|v| v.row_id))
                .collect();
            if target_ids.is_empty() {
                return;
            }

            let filled_values = compute_fill_values(
                col.col_type,
                &[source_val],
                target_ids.len(),
                direction,
                series_mode,
            );

            let changes: Vec<(RowId, CellValue, CellValue)> = target_ids
                .into_iter()
                .zip(filled_values)
                .filter_map(|(rid, new_val)| {
                    let old_val = snap.row(rid)?.get(&col_name).clone();
                    if old_val == new_val {
                        None
                    } else {
                        Some((rid, old_val, new_val))
                    }
                })
                .collect();
            (changes, series_mode)
        };

        if changes.is_empty() {
            return;
        }
        let detail = if used_series {
            "fill_handle_series"
        } else {
            "fill_handle"
        };
        self.apply_heterogeneous_batch_cell_edits(col_name, changes, detail, window, cx);
    }

    /// Apply per-row heterogeneous cell edits for one column in a single atomic transaction
    /// (`CoreService::batch_write_rows`) with incremental QuickJS formula recomputation
    /// and a single reversible [`UndoEntry::BatchCellEdit`].
    pub(super) fn apply_heterogeneous_batch_cell_edits(
        &mut self,
        col_name: String,
        changes: Vec<(RowId, CellValue, CellValue)>,
        audit_detail: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || changes.is_empty() {
            return;
        }
        let target_table = self.active_table_name.clone();
        let changed_ids: Vec<RowId> = changes.iter().map(|(id, _, _)| *id).collect();
        let filled_count = changed_ids.len();
        let (schema_snap, has_triggers, prev_rows): (
            teabloom_core::TableSchema,
            bool,
            HashMap<RowId, teabloom_core::RowData>,
        ) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            let has_tr = snap
                .schema
                .columns
                .iter()
                .any(|c| !c.is_virtual() && c.options.has_trigger_formula());
            let prev = if has_tr {
                changed_ids
                    .iter()
                    .filter_map(|id| snap.row(*id).cloned().map(|r| (*id, r)))
                    .collect()
            } else {
                HashMap::new()
            };
            (snap.schema.clone(), has_tr, prev)
        };

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let schema_c = schema_snap.clone();
                let ids_c = changed_ids.clone();
                let ops: Vec<BatchRowOp> = changes
                    .iter()
                    .map(|(id, _, val)| {
                        let mut patch = serde_json::Map::new();
                        patch.insert(col_name.clone(), val.to_plain_json());
                        BatchRowOp::Update {
                            id: Some(*id),
                            client_ref: None,
                            expected_row_version: None,
                            patch,
                        }
                    })
                    .collect();

                let rx = self.tokio.spawn(async move {
                    let audit = AuditContext::desktop().with_detail(audit_detail);
                    let mut version_updates: Vec<(RowId, i64)> = Vec::with_capacity(ops.len());
                    for chunk in ops.chunks(MAX_BATCH_ROW_OPS) {
                        let res = core.batch_write_rows(&table_c, chunk, Some(&audit)).await?;
                        for item in res.results {
                            if let (Some(rid), Some(ver)) = (item.row_id, item.row_version) {
                                version_updates.push((rid, ver));
                            }
                        }
                    }
                    let refreshed_rows = if has_triggers {
                        core.fetch_rows_by_ids(&schema_c, &ids_c).await?
                    } else {
                        Vec::new()
                    };
                    Ok::<(Vec<(RowId, i64)>, Vec<teabloom_core::RowData>), teabloom_core::CoreError>(
                        (version_updates, refreshed_rows),
                    )
                });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok((version_updates, refreshed_rows))) => {
                                let ver_map: HashMap<RowId, i64> =
                                    version_updates.into_iter().collect();
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        if !refreshed_rows.is_empty() {
                                            for row in &refreshed_rows {
                                                snap.upsert_row(row.clone());
                                            }
                                        } else {
                                            let now = Utc::now();
                                            for (id, _, val) in &changes {
                                                if let Some(mut row) = snap.row(*id).cloned() {
                                                    row.values.insert(col_name.clone(), val.clone());
                                                    if let Some(&v) = ver_map.get(id) {
                                                        row.row_version = v;
                                                    } else {
                                                        row.row_version += 1;
                                                    }
                                                    row.updated_at = now;
                                                    snap.upsert_row(row);
                                                }
                                            }
                                        }
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&changed_ids, cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                if !refreshed_rows.is_empty() {
                                    let diffs: Vec<crate::undo::PasteRowDiff> = refreshed_rows
                                        .iter()
                                        .filter_map(|committed| {
                                            let prev = prev_rows.get(&committed.id)?;
                                            let (old_v, new_v) =
                                                crate::undo::diff_row_physical_values(
                                                    &schema_snap,
                                                    prev,
                                                    committed,
                                                );
                                            if old_v.is_empty() {
                                                None
                                            } else {
                                                Some((committed.id, old_v, new_v))
                                            }
                                        })
                                        .collect();
                                    if !diffs.is_empty() {
                                        this.undo.record(
                                            &target_table,
                                            UndoEntry::BatchRowFieldsEdit { changes: diffs },
                                        );
                                    }
                                } else {
                                    this.undo.record(
                                        &target_table,
                                        UndoEntry::BatchCellEdit { col_name, changes },
                                    );
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: current_locale(cx).banner_filled_rows(filled_count),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Fill failed: {err}"),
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
}

/// Pure Excel-style fill generator supporting both verbatim copy and smart series progression
/// (`Integer`, `Number`, `Date`, and `Text` with trailing digits preserving zero-padding).
pub fn compute_fill_values(
    col_type: ColType,
    source_values: &[CellValue],
    target_count: usize,
    direction: i64,
    series_mode: bool,
) -> Vec<CellValue> {
    if source_values.is_empty() || target_count == 0 {
        return Vec::new();
    }
    let dir = if direction < 0 { -1i64 } else { 1i64 };

    // Multi-cell pattern extrapolation when 2+ source values are supplied.
    if source_values.len() >= 2 {
        if col_type == ColType::Integer
            && let Some(ints) = source_values
                .iter()
                .map(|v| match v {
                    CellValue::Integer(i) => Some(*i),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
        {
            let step = ints[1] - ints[0];
            if ints.windows(2).all(|w| w[1] - w[0] == step) {
                let base = if dir > 0 { *ints.last().unwrap() } else { ints[0] };
                return (1..=target_count as i64)
                    .map(|k| CellValue::Integer(base.saturating_add(step.saturating_mul(k * dir))))
                    .collect();
            }
        }
        if col_type == ColType::Date
            && let Some(dates) = source_values
                .iter()
                .map(|v| match v {
                    CellValue::Date(d) => Some(*d),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
        {
            let step_days = (dates[1] - dates[0]).num_days();
            if dates
                .windows(2)
                .all(|w| (w[1] - w[0]).num_days() == step_days)
            {
                let base = if dir > 0 { *dates.last().unwrap() } else { dates[0] };
                return (1..=target_count as i64)
                    .map(|k| {
                        base.checked_add_signed(Duration::days(step_days * k * dir))
                            .map_or(CellValue::Date(base), CellValue::Date)
                    })
                    .collect();
            }
        }
        return (0..target_count)
            .map(|i| source_values[i % source_values.len()].clone())
            .collect();
    }

    let src = &source_values[0];
    if !series_mode {
        return vec![src.clone(); target_count];
    }

    match (col_type, src) {
        (ColType::Integer, CellValue::Integer(n)) => (1..=target_count as i64)
            .map(|k| CellValue::Integer(n.saturating_add(k * dir)))
            .collect(),
        (ColType::Number, CellValue::Number(x)) => (1..=target_count as i64)
            .map(|k| CellValue::Number(*x + (k * dir) as f64))
            .collect(),
        (ColType::Date, CellValue::Date(d)) => (1..=target_count as i64)
            .map(|k| {
                d.checked_add_signed(Duration::days(k * dir))
                    .map_or(CellValue::Date(*d), CellValue::Date)
            })
            .collect(),
        (ColType::Text, CellValue::Text(s)) => {
            if let Some((prefix, num, width)) = split_trailing_number(s) {
                (1..=target_count as i64)
                    .map(|k| {
                        let next_num = (num + k * dir).max(0);
                        CellValue::Text(format!("{prefix}{next_num:0width$}"))
                    })
                    .collect()
            } else {
                vec![src.clone(); target_count]
            }
        }
        _ => vec![src.clone(); target_count],
    }
}

/// Split `"SKU-007"` into `("SKU-", 7, 3)` so series fill produces `"SKU-008"`, `"SKU-009"`.
fn split_trailing_number(s: &str) -> Option<(&str, i64, usize)> {
    let digit_start = s
        .char_indices()
        .rev()
        .take_while(|&(_, c)| c.is_ascii_digit())
        .last()
        .map(|(idx, _)| idx)?;
    let prefix = &s[..digit_start];
    let digits = &s[digit_start..];
    let num = digits.parse::<i64>().ok()?;
    Some((prefix, num, digits.len()))
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;

    #[test]
    fn copy_fill_repeats_single_value() {
        let out = compute_fill_values(
            ColType::SingleSelect,
            &[CellValue::Text("Done".into())],
            3,
            1,
            false,
        );
        assert_eq!(
            out,
            vec![
                CellValue::Text("Done".into()),
                CellValue::Text("Done".into()),
                CellValue::Text("Done".into()),
            ]
        );
    }

    #[test]
    fn series_fill_increments_integers_dates_and_zero_padded_text() {
        let ints = compute_fill_values(ColType::Integer, &[CellValue::Integer(10)], 3, 1, true);
        assert_eq!(
            ints,
            vec![
                CellValue::Integer(11),
                CellValue::Integer(12),
                CellValue::Integer(13),
            ]
        );

        let d0 = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        let dates = compute_fill_values(ColType::Date, &[CellValue::Date(d0)], 3, 1, true);
        assert_eq!(
            dates,
            vec![
                CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()),
                CellValue::Date(NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()),
                CellValue::Date(NaiveDate::from_ymd_opt(2027, 1, 2).unwrap()),
            ]
        );

        let skus = compute_fill_values(
            ColType::Text,
            &[CellValue::Text("SKU-008".into())],
            3,
            1,
            true,
        );
        assert_eq!(
            skus,
            vec![
                CellValue::Text("SKU-009".into()),
                CellValue::Text("SKU-010".into()),
                CellValue::Text("SKU-011".into()),
            ]
        );
    }

    #[test]
    fn multi_source_extrapolates_constant_integer_step() {
        let out = compute_fill_values(
            ColType::Integer,
            &[CellValue::Integer(10), CellValue::Integer(20)],
            3,
            1,
            false,
        );
        assert_eq!(
            out,
            vec![
                CellValue::Integer(30),
                CellValue::Integer(40),
                CellValue::Integer(50),
            ]
        );
    }
}
