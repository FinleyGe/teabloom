use gpui_kit::{Context, Window};
use teabloom_core::{
    CoreError, ImportErrorKind, ImportRowError, MAX_PASTE_CELLS, MAX_PASTE_ROWS, PasteTargetMode,
    TableSnapshot, parse_tsv_clipboard, validate_and_plan_tsv_paste,
};

use crate::i18n::{Locale, current_locale};
use crate::undo::UndoEntry;

use super::{BannerKind, BannerMessage, DbBackend, WorkspaceView};

impl WorkspaceView {
    /// Multi-layer guard ensuring grid TSV paste never intercepts standard text paste inside
    /// inline editors, filter/group panels, DetailCard inputs, modal sheets, column/batch popovers,
    /// or the settings page.
    fn can_handle_grid_paste(&self, cx: &Context<Self>) -> bool {
        !self.is_grid_editing(cx)
            && self.active_sheet.is_none()
            && self.settings_page.is_none()
            && self.quick_add_col_popover.is_none()
            && self.edit_col_popover.is_none()
            && self.batch_edit_popover.is_none()
            && self.filter_panel.is_none()
            && !self.sort_panel_open
            && !self.group_by_panel_open
    }

    /// Entry point for `Cmd/Ctrl+V` and `Edit -> Paste`.
    pub fn paste_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_handle_grid_paste(cx) {
            return;
        }
        let mode = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let offset = delegate.data_col_offset();
            if let Some((row_ix, col_ix)) = table.selected_cell() {
                resolve_paste_target_mode(
                    &delegate.snapshot,
                    row_ix,
                    col_ix,
                    offset,
                    delegate.is_quick_add_row(row_ix),
                )
            } else {
                Some(PasteTargetMode::AppendRows { start_col_idx: 0 })
            }
        };
        if let Some(mode) = mode {
            self.execute_tsv_paste(mode, window, cx);
        }
    }

    /// Entry point for cell context menu "Paste".
    pub fn paste_at_cell(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_handle_grid_paste(cx) {
            return;
        }
        let mode = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let offset = delegate.data_col_offset();
            resolve_paste_target_mode(
                &delegate.snapshot,
                row_ix,
                col_ix,
                offset,
                delegate.is_quick_add_row(row_ix),
            )
        };
        if let Some(mode) = mode {
            self.execute_tsv_paste(mode, window, cx);
        }
    }

    /// Entry point for cell/row context menu "Paste as New Rows".
    pub fn paste_as_new_rows(
        &mut self,
        col_ix: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_handle_grid_paste(cx) {
            return;
        }
        let start_col_idx = col_ix
            .and_then(|c| {
                let offset = self.table_state.read(cx).delegate().data_col_offset();
                c.checked_sub(offset)
            })
            .unwrap_or(0);
        self.execute_tsv_paste(PasteTargetMode::AppendRows { start_col_idx }, window, cx);
    }

    fn execute_tsv_paste(
        &mut self,
        mode: PasteTargetMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        // Must be initiated synchronously inside the user gesture for browser Clipboard API
        // user-activation requirements, and handles non-HTTPS / denied gracefully without panic.
        let clipboard_task = cx.read_from_clipboard_async();
        cx.spawn_in(window, async move |weak, cx| {
            let read_result = clipboard_task.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let locale = current_locale(cx);
                let raw_text = match read_result {
                    Ok(item) => item.and_then(|i| i.text()).unwrap_or_default(),
                    Err(gpui_kit::ClipboardReadError::Unavailable) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Warning,
                            text: locale.banner_clipboard_unavailable().to_string(),
                        });
                        cx.notify();
                        return;
                    }
                    Err(gpui_kit::ClipboardReadError::Denied(_)) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Warning,
                            text: locale.banner_clipboard_denied().to_string(),
                        });
                        cx.notify();
                        return;
                    }
                    Err(gpui_kit::ClipboardReadError::UnsupportedContent) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Warning,
                            text: locale.banner_clipboard_unsupported().to_string(),
                        });
                        cx.notify();
                        return;
                    }
                };
                this.apply_tsv_paste_text(&raw_text, mode, window, cx);
            });
        })
        .detach();
    }

    fn apply_tsv_paste_text(
        &mut self,
        raw_text: &str,
        mode: PasteTargetMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        let locale = current_locale(cx);

        let parsed = match parse_tsv_clipboard(raw_text) {
            Ok(grid) => grid,
            Err(err) => {
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Warning,
                    text: format_paste_parse_error(locale, &err),
                });
                cx.notify();
                return;
            }
        };

        let target_table = self.active_table_name.clone();
        let report = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let visible_cols = delegate.visible_column_names();
            validate_and_plan_tsv_paste(&delegate.snapshot, &visible_cols, &parsed, mode)
        };

        let Some(plan) = report.plan else {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Warning,
                text: format_paste_validation_errors(
                    locale,
                    report.total_error_count,
                    &report.errors,
                ),
            });
            cx.notify();
            return;
        };

        // Guard against racing with in-flight optimistic cell writes for any target row.
        if plan
            .updates
            .iter()
            .any(|u| self.row_writes.has_pending(&target_table, u.row_id))
        {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Warning,
                text: locale.banner_paste_pending_writes().to_string(),
            });
            cx.notify();
            return;
        }

        let (schema_for_undo, prev_rows_for_undo): (
            teabloom_core::TableSchema,
            std::collections::HashMap<teabloom_core::RowId, teabloom_core::RowData>,
        ) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            let prev = plan
                .updates
                .iter()
                .filter_map(|u| snap.row(u.row_id).cloned().map(|r| (u.row_id, r)))
                .collect();
            (snap.schema.clone(), prev)
        };
        let fallback_updated_cells_for_undo: Vec<_> = plan
            .updates
            .iter()
            .map(|u| (u.row_id, u.old_values.clone(), u.patch.clone()))
            .collect();
        let skipped_header = plan.skipped_header;
        let skipped_formula_cells = plan.skipped_formula_cells;
        let ignored_overflow_columns = plan.ignored_overflow_columns;

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let rx = self
                    .tokio
                    .spawn(async move { core.paste_rows(&table_c, &plan).await });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        let locale = current_locale(cx);
                        match res {
                            Ok(Ok(committed)) => {
                                let updated_count = committed.updated_rows.len();
                                let inserted_count = committed.inserted_rows.len();
                                let focus_row_id = committed
                                    .updated_rows
                                    .first()
                                    .or_else(|| committed.inserted_rows.first())
                                    .map(|r| r.id);

                                if inserted_count > 0
                                    && let Some(sum) =
                                        this.tables.iter_mut().find(|t| t.name == target_table)
                                {
                                    sum.row_count += inserted_count as i64;
                                }

                                let updated_cells_for_undo: Vec<crate::undo::PasteRowDiff> =
                                    if !committed.updated_rows.is_empty()
                                        && !prev_rows_for_undo.is_empty()
                                    {
                                        committed
                                            .updated_rows
                                            .iter()
                                            .filter_map(|row| {
                                                let prev = prev_rows_for_undo.get(&row.id)?;
                                                let (old_v, new_v) =
                                                    crate::undo::diff_row_physical_values(
                                                        &schema_for_undo,
                                                        prev,
                                                        row,
                                                    );
                                                if old_v.is_empty() {
                                                    None
                                                } else {
                                                    Some((row.id, old_v, new_v))
                                                }
                                            })
                                            .collect()
                                    } else {
                                        fallback_updated_cells_for_undo
                                    };

                                this.undo.record(
                                    &target_table,
                                    UndoEntry::BatchPaste {
                                        updated_cells: updated_cells_for_undo,
                                        inserted_rows: committed.inserted_rows.clone(),
                                    },
                                );

                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let delegate = table.delegate_mut();
                                        let snap = &mut delegate.snapshot;
                                        for row in &committed.updated_rows {
                                            snap.rows.insert(row.id, row.clone());
                                        }
                                        for row in &committed.inserted_rows {
                                            snap.rows.insert(row.id, row.clone());
                                        }
                                        snap.rebuild_index();
                                        if snap.schema.has_formula_columns()
                                            && let Err(err) = this
                                                .formula
                                                .evaluate_snapshot(snap, &delegate.ref_index)
                                        {
                                            tracing::warn!(
                                                "Formula eval after TSV paste failed: {err}"
                                            );
                                        }
                                        table.refresh(cx);
                                    });
                                    this.selection.update(cx, |ch, cx| {
                                        if let Some(rid) = focus_row_id {
                                            ch.set_selection(target_table.clone(), Some(rid), cx);
                                        }
                                        ch.notify_data_updated(cx);
                                    });
                                    this.mirror_active_snapshot_to_cache(inserted_count > 0, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }

                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: locale.banner_pasted_summary(
                                        updated_count,
                                        inserted_count,
                                        skipped_header,
                                        skipped_formula_cells,
                                        ignored_overflow_columns,
                                    ),
                                });
                            }
                            Ok(Err(CoreError::VersionConflict { .. })) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: locale.banner_paste_version_conflict().to_string(),
                                });
                                this.refresh_current_table(window, cx);
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: locale.banner_paste_failed(&err.to_string()),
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

fn format_paste_parse_error(locale: Locale, err: &ImportRowError) -> String {
    match err.kind {
        ImportErrorKind::EmptyFile => locale.banner_paste_empty().to_string(),
        ImportErrorKind::FileTooLarge => locale.banner_paste_too_large().to_string(),
        ImportErrorKind::RowLimitExceeded => {
            locale.banner_paste_too_many_rows(MAX_PASTE_ROWS)
        }
        ImportErrorKind::ParseSyntax => {
            locale.banner_paste_syntax_error(err.source_line.unwrap_or(1), &err.message)
        }
        _ => locale.banner_paste_failed(&err.to_string()),
    }
}

fn format_paste_validation_errors(
    locale: Locale,
    total_errors: usize,
    errors: &[ImportRowError],
) -> String {
    if let Some(first) = errors.first() {
        match first.kind {
            ImportErrorKind::RowLimitExceeded => {
                return locale.banner_paste_too_many_rows(MAX_PASTE_ROWS);
            }
            ImportErrorKind::CellLimitExceeded => {
                return locale.banner_paste_too_many_cells(MAX_PASTE_CELLS);
            }
            ImportErrorKind::AllTargetColumnsReadOnly => {
                return locale.banner_paste_all_readonly().to_string();
            }
            ImportErrorKind::EmptyFile => {
                return locale.banner_paste_empty().to_string();
            }
            _ => {}
        }
    }

    let preview: Vec<String> = errors
        .iter()
        .take(3)
        .map(|e| {
            let line = e
                .source_line
                .map(|l| match locale {
                    Locale::En => format!("L{l}"),
                    Locale::ZhCn => format!("第{l}行"),
                })
                .unwrap_or_default();
            let col = e
                .column
                .as_deref()
                .map(|c| format!("[{c}]"))
                .unwrap_or_default();
            let raw = e
                .raw_value
                .as_deref()
                .map(|v| {
                    let truncated: String = v.chars().take(24).collect();
                    format!(" `{truncated}`")
                })
                .unwrap_or_default();
            let exp = e
                .expected
                .as_deref()
                .map(|x| format!(" ({x})"))
                .unwrap_or_default();
            format!("{line}{col}{raw}: {}{exp}", e.message)
        })
        .collect();

    locale.banner_paste_validation_failed(total_errors, &preview.join("; "))
}

/// Resolve a `DisplayRow` coordinate `(row_ix, col_ix)` into a `PasteTargetMode` whose
/// `anchor_row_ix` is always in `snapshot.tree.visible_rows` coordinates.
///
/// Returns `None` when `row_ix` points at a virtual `DisplayRow::GroupHeader` so pasting
/// onto a group header never silently overwrites or appends data rows.
fn resolve_paste_target_mode(
    snapshot: &TableSnapshot,
    row_ix: usize,
    col_ix: usize,
    data_col_offset: usize,
    is_quick_add_row: bool,
) -> Option<PasteTargetMode> {
    let start_col_idx = col_ix.saturating_sub(data_col_offset);
    let display_count = snapshot.display_count();
    if is_quick_add_row || display_count == 0 || row_ix >= display_count {
        return Some(PasteTargetMode::AppendRows { start_col_idx });
    }
    let vis = snapshot.data_row_at(row_ix)?;
    let anchor_row_ix = snapshot.visible_index_of_row(vis.row_id)?;
    Some(PasteTargetMode::OverwriteFromAnchor {
        anchor_row_ix,
        start_col_idx,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use teabloom_core::{DisplayRow, GroupByConfig, build_sample_todos_snapshot};

    #[test]
    fn resolve_paste_target_mode_handles_group_by_display_projection() {
        let mut snap = build_sample_todos_snapshot();
        snap.set_group_by(Some(GroupByConfig {
            column: "status".to_string(),
            aggregations: BTreeMap::new(),
        }));

        let display_count = snap.display_count();
        let visible_count = snap.visible_count();
        assert!(
            display_count > visible_count,
            "grouped snapshot must have virtual group headers so display_count > visible_count"
        );

        let mut group_header_indices = Vec::new();
        let mut data_indices = Vec::new();
        for ix in 0..display_count {
            match snap.display_row(ix) {
                Some(DisplayRow::GroupHeader(_)) => group_header_indices.push(ix),
                Some(DisplayRow::Data(vr)) => data_indices.push((ix, vr.row_id)),
                None => unreachable!(),
            }
        }
        assert!(group_header_indices.len() >= 2);
        assert_eq!(data_indices.len(), visible_count);

        // 1. Virtual group header rows must be ignored (returns None).
        for &hdr_ix in &group_header_indices {
            assert_eq!(
                resolve_paste_target_mode(&snap, hdr_ix, 2, 2, false),
                None,
                "pasting on group header display_ix={hdr_ix} must be a no-op"
            );
        }

        // 2. Every real data row (including the tail K rows where display_ix >= visible_count)
        // must map to its exact `tree.visible_rows` index and overwrite the exact target row_id.
        let visible_cols: Vec<String> = snap
            .schema
            .columns
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let parsed = parse_tsv_clipboard("Updated Title").unwrap();

        for (expected_vis_ix, &(disp_ix, expected_row_id)) in data_indices.iter().enumerate() {
            let mode = resolve_paste_target_mode(&snap, disp_ix, 2, 2, false)
                .expect("data row must resolve to OverwriteFromAnchor");
            assert_eq!(
                mode,
                PasteTargetMode::OverwriteFromAnchor {
                    anchor_row_ix: expected_vis_ix,
                    start_col_idx: 0,
                }
            );

            let report = validate_and_plan_tsv_paste(&snap, &visible_cols, &parsed, mode);
            let plan = report.plan.expect("paste plan should succeed");
            assert!(
                plan.inserts.is_empty(),
                "display_ix={disp_ix} (tail row) must overwrite, not append"
            );
            assert_eq!(plan.updates.len(), 1);
            assert_eq!(plan.updates[0].row_id, expected_row_id);
        }

        // 3. Quick-add row at display_count still appends.
        assert_eq!(
            resolve_paste_target_mode(&snap, display_count, 3, 2, true),
            Some(PasteTargetMode::AppendRows { start_col_idx: 1 })
        );

        // 4. Collapsing the first group preserves exact visible_rows mapping for remaining rows.
        let first_key = match snap.display_row(group_header_indices[0]) {
            Some(DisplayRow::GroupHeader(h)) => h.key.clone(),
            _ => unreachable!(),
        };
        snap.toggle_group_collapsed(&first_key);
        for disp_ix in 0..snap.display_count() {
            match snap.display_row(disp_ix) {
                Some(DisplayRow::GroupHeader(_)) => {
                    assert_eq!(resolve_paste_target_mode(&snap, disp_ix, 2, 2, false), None);
                }
                Some(DisplayRow::Data(vr)) => {
                    let mode = resolve_paste_target_mode(&snap, disp_ix, 2, 2, false)
                        .expect("expanded data row must map");
                    let PasteTargetMode::OverwriteFromAnchor { anchor_row_ix, .. } = mode else {
                        panic!("expected OverwriteFromAnchor");
                    };
                    assert_eq!(
                        snap.visible_row(anchor_row_ix).map(|r| r.row_id),
                        Some(vr.row_id)
                    );
                }
                None => unreachable!(),
            }
        }
    }
}
