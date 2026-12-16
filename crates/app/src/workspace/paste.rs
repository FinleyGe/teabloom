use gpui_kit::{Context, Window};
use teabloom_core::{
    CoreError, ImportErrorKind, ImportRowError, MAX_PASTE_CELLS, MAX_PASTE_ROWS, PasteTargetMode,
    apply_paste_plan_local, parse_tsv_clipboard, validate_and_plan_tsv_paste,
};

use crate::i18n::{Locale, current_locale};
use crate::undo::UndoEntry;

use super::cache::summarize_demo_tables;
use super::{BannerKind, BannerMessage, DbBackend, WorkspaceView};

impl WorkspaceView {
    /// Multi-layer guard ensuring grid TSV paste never intercepts standard text paste inside
    /// inline editors, filter inputs, DetailCard inputs, modal sheets, column/batch popovers,
    /// or the settings page.
    fn can_handle_grid_paste(&self, cx: &Context<Self>) -> bool {
        !self.is_grid_editing(cx)
            && self.active_sheet.is_none()
            && self.settings_page.is_none()
            && self.quick_add_col_popover.is_none()
            && self.edit_col_popover.is_none()
            && self.batch_edit_popover.is_none()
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
            let visible_count = delegate.snapshot.visible_count();
            if let Some((row_ix, col_ix)) = table.selected_cell() {
                let start_col_idx = col_ix.saturating_sub(offset);
                if delegate.is_quick_add_row(row_ix)
                    || visible_count == 0
                    || row_ix >= visible_count
                {
                    PasteTargetMode::AppendRows { start_col_idx }
                } else {
                    PasteTargetMode::OverwriteFromAnchor {
                        anchor_row_ix: row_ix,
                        start_col_idx,
                    }
                }
            } else {
                PasteTargetMode::AppendRows { start_col_idx: 0 }
            }
        };
        self.execute_tsv_paste(mode, window, cx);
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
            let start_col_idx = col_ix.saturating_sub(offset);
            if delegate.is_quick_add_row(row_ix) || row_ix >= delegate.snapshot.visible_count() {
                PasteTargetMode::AppendRows { start_col_idx }
            } else {
                PasteTargetMode::OverwriteFromAnchor {
                    anchor_row_ix: row_ix,
                    start_col_idx,
                }
            }
        };
        self.execute_tsv_paste(mode, window, cx);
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
        let locale = current_locale(cx);

        let raw_text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();

        let parsed = match parse_tsv_clipboard(&raw_text) {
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

        let updated_cells_for_undo: Vec<_> = plan
            .updates
            .iter()
            .map(|u| (u.row_id, u.old_values.clone(), u.patch.clone()))
            .collect();
        let skipped_header = plan.skipped_header;
        let skipped_formula_cells = plan.skipped_formula_cells;
        let ignored_overflow_columns = plan.ignored_overflow_columns;

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory {
                tables,
                next_demo_id,
                ..
            } => {
                let committed = self.table_state.update(cx, |table, cx| {
                    let delegate = table.delegate_mut();
                    let res = apply_paste_plan_local(&mut delegate.snapshot, next_demo_id, &plan);
                    if delegate.snapshot.schema.has_formula_columns()
                        && let Err(err) = self
                            .formula
                            .evaluate_snapshot(&mut delegate.snapshot, &delegate.ref_index)
                    {
                        tracing::warn!("Formula eval after demo TSV paste failed: {err}");
                    }
                    table.refresh(cx);
                    res
                });

                let updated_count = committed.updated_rows.len();
                let inserted_count = committed.inserted_rows.len();
                let focus_row_id = committed
                    .updated_rows
                    .first()
                    .or_else(|| committed.inserted_rows.first())
                    .map(|r| r.id);

                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(target_table.clone(), snap);
                self.tables = summarize_demo_tables(tables);
                self.undo.record(
                    &target_table,
                    UndoEntry::BatchPaste {
                        updated_cells: updated_cells_for_undo,
                        inserted_rows: committed.inserted_rows,
                    },
                );
                self.selection.update(cx, |ch, cx| {
                    if let Some(rid) = focus_row_id {
                        ch.set_selection(target_table.clone(), Some(rid), cx);
                    }
                    ch.notify_data_updated(cx);
                });
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: locale.banner_pasted_summary(
                        updated_count,
                        inserted_count,
                        skipped_header,
                        skipped_formula_cells,
                        ignored_overflow_columns,
                    ),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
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
