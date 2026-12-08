use std::collections::BTreeMap;

use chrono::Utc;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{App, Context, EntityInputHandler as _, Focusable, Window};
use teabloom_core::{
    CellValue, ColType, ColumnOptions, ColumnSchema, ColumnUpdatePatch, CoreError, RowId,
    validate_column_name,
};

use crate::delegate::{ActiveEdit, ActiveHeaderEdit};
use crate::i18n::current_locale;
use crate::undo::UndoEntry;

use super::*;

use super::cache::recompute_table_formulas;

impl WorkspaceView {
    // -----------------------------------------------------------------------
    // QuickJS Formula Studio (Dry-Run & Save)
    // -----------------------------------------------------------------------

    pub fn dry_run_formula(
        &self,
        name: &str,
        display_name: &str,
        formula_expr: &str,
        unit: Option<String>,
        cx: &App,
    ) -> Result<Vec<(RowId, CellValue)>, CoreError> {
        validate_column_name(name)?;
        let table = self.table_state.read(cx);
        let delegate = table.delegate();
        let snap = &delegate.snapshot;

        if let Some(existing) = snap.schema.column_by_name(name)
            && !existing.is_formula
        {
            return Err(CoreError::ConstraintViolation(format!(
                "column `{name}` is a physical column, not a formula column"
            )));
        }

        let candidate = ColumnSchema {
            id: snap.schema.column_by_name(name).map(|c| c.id).unwrap_or(-1),
            table_id: snap.schema.id,
            name: name.to_string(),
            display_name: display_name.to_string(),
            col_type: ColType::Formula,
            is_formula: true,
            formula_expr: Some(formula_expr.to_string()),
            formula_version: 1,
            options: ColumnOptions {
                unit,
                ..Default::default()
            },
            width_px: 120.0,
            position: snap.schema.columns.len() as i32,
        };

        self.formula
            .validate_and_dry_run(&snap.schema, &candidate, snap, &delegate.ref_index, 5)
    }

    pub fn save_formula_column(
        &mut self,
        name: String,
        display_name: String,
        formula_expr: String,
        unit: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), CoreError> {
        if !self.guard_writable(cx) {
            return Err(CoreError::ConstraintViolation(
                "Read-only mode while connecting to PostgreSQL".to_string(),
            ));
        }

        // Immediate local validation + DAG + dry-run before touching DB or Demo schema.
        let _ = self.dry_run_formula(&name, &display_name, &formula_expr, unit.clone(), cx)?;

        let active_table = self.active_table_name.clone();
        let preserved = self.capture_view_state(cx);
        let clean_refs = self.clean_cached_ref_snapshots(&active_table);

        match &mut self.db {
            DbBackend::Connecting { .. } => Err(CoreError::ConstraintViolation(
                "Read-only mode while connecting to PostgreSQL".to_string(),
            )),
            DbBackend::DemoInMemory { tables, .. } => {
                let formula = self.formula.clone();
                self.table_state.update(cx, |table, cx| {
                    let delegate = table.delegate_mut();
                    let snap = &mut delegate.snapshot;
                    if let Some(existing) = snap.schema.columns.iter_mut().find(|c| c.name == name)
                    {
                        existing.display_name = display_name.clone();
                        existing.formula_expr = Some(formula_expr.clone());
                        existing.formula_version += 1;
                        existing.options.unit = unit.clone();
                    } else {
                        let next_id =
                            snap.schema.columns.iter().map(|c| c.id).max().unwrap_or(0) + 1;
                        let next_pos = snap.schema.columns.len() as i32;
                        snap.schema.columns.push(ColumnSchema {
                            id: next_id,
                            table_id: snap.schema.id,
                            name: name.clone(),
                            display_name: display_name.clone(),
                            col_type: ColType::Formula,
                            is_formula: true,
                            formula_expr: Some(formula_expr.clone()),
                            formula_version: 1,
                            options: ColumnOptions {
                                unit: unit.clone(),
                                ..Default::default()
                            },
                            width_px: 120.0,
                            position: next_pos,
                        });
                    }
                    let _ = formula.evaluate_snapshot(snap, &delegate.ref_index);
                    table.refresh(cx);
                });
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(active_table, snap);
                self.selection
                    .update(cx, |ch, cx| ch.notify_data_updated(cx));
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("Saved formula column `{name}` (Demo mode)."),
                });
                cx.notify();
                Ok(())
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let name_c = name.clone();
                let target = active_table.clone();
                let load_seq = self.table_load_seq;
                let rx = self.tokio.spawn(async move {
                    core.upsert_formula_column(
                        &active_table,
                        &name_c,
                        &display_name,
                        &formula_expr,
                        unit,
                    )
                    .await?;
                    core.load_evaluated_snapshot_with_cache(&active_table, &clean_refs)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(loaded)) => {
                                this.record_loaded_into_cache(&loaded, false, cx);
                                if this.table_load_seq == load_seq
                                    && this.active_table_name == target
                                {
                                    this.apply_loaded_snapshot(
                                        loaded.snapshot,
                                        loaded.ref_index,
                                        loaded.ref_schemas,
                                        Some(preserved),
                                        cx,
                                    );
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("Saved formula column `{name}` to PostgreSQL."),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to save formula `{name}`: {err}"),
                                });
                            }
                            Err(_) => {}
                        }
                        cx.notify();
                    });
                })
                .detach();
                Ok(())
            }
        }
    }

    // -----------------------------------------------------------------------
    // Cell Editing & CRUD Mutations
    // -----------------------------------------------------------------------

    pub fn begin_edit_at(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        self.close_column_popovers(cx);
        let info = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            if delegate.is_add_column_slot(col_ix) {
                return;
            }
            let snap = &delegate.snapshot;
            let Some(visible) = snap.visible_row(row_ix) else {
                return;
            };
            let Some(col) = delegate.visible_column(col_ix) else {
                return;
            };
            let Some(row) = snap.row(visible.row_id) else {
                return;
            };
            if col.is_formula || col.col_type == ColType::Formula {
                return;
            }
            let ref_choice_count = if col.col_type == ColType::Reference {
                delegate.reference_choices(col).len()
            } else {
                0
            };
            (
                visible.row_id,
                col.name.clone(),
                col.col_type,
                col.options.choices.len(),
                ref_choice_count,
                row.get(&col.name).clone(),
            )
        };

        let (row_id, col_name, col_type, choice_count, ref_choice_count, original_value) = info;

        // Boolean toggles immediately on Enter / double-click.
        if col_type == ColType::Boolean {
            let next = !matches!(original_value, CellValue::Boolean(true));
            self.commit_cell_value(row_id, col_name, CellValue::Boolean(next), window, cx);
            return;
        }

        // SingleSelect or compact Reference columns render inline clickable pills.
        if (col_type == ColType::SingleSelect && choice_count > 0)
            || (col_type == ColType::Reference && ref_choice_count > 0 && ref_choice_count <= 6)
        {
            self.table_state.update(cx, |table, cx| {
                table.delegate_mut().active_header_edit = None;
                table.delegate_mut().active_edit = Some(ActiveEdit {
                    row_id,
                    col_name,
                    original_value,
                    input: None,
                    _subscriptions: Vec::new(),
                });
                cx.notify();
            });
            return;
        }

        // Text, Number, Integer, Date, MultiSelect, or large Reference use InputState with IME guard.
        let initial_text = original_value.display_string();
        let placeholder = match col_type {
            ColType::Date => "YYYY-MM-DD",
            ColType::MultiSelect => "tag1, tag2",
            ColType::Integer => "integer",
            ColType::Reference => "row id (e.g. 1)",
            ColType::Number => "number",
            _ => "",
        };

        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_text)
                .placeholder(placeholder)
        });

        input.update(cx, |state, cx| {
            state.focus(window, cx);
            state.select_all(window, cx);
        });

        let sub = cx.subscribe_in(&input, window, |this, state, event, window, cx| {
            match event {
                InputEvent::PressEnter { .. } => {
                    // CJK IME guard: never commit cell while preedit/composition text is active.
                    let is_composing =
                        state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                    if is_composing {
                        return;
                    }
                    this.commit_active_text_edit(window, cx);
                }
                InputEvent::Blur => {
                    this.commit_active_text_edit(window, cx);
                }
                _ => {}
            }
        });

        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().active_header_edit = None;
            table.delegate_mut().active_edit = Some(ActiveEdit {
                row_id,
                col_name,
                original_value,
                input: Some(input),
                _subscriptions: vec![sub],
            });
            cx.notify();
        });
    }

    pub fn begin_edit_column_header(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        self.close_column_popovers(cx);
        let original_display_name = {
            let table = self.table_state.read(cx);
            let Some(col) = table.delegate().snapshot.schema.column_by_name(&col_name) else {
                return;
            };
            col.display_name.clone()
        };

        let locale = current_locale(cx);
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(original_display_name.clone())
                .placeholder(locale.ph_col_title())
        });

        input.update(cx, |state, cx| {
            state.focus(window, cx);
            state.select_all(window, cx);
        });

        let sub = cx.subscribe_in(
            &input,
            window,
            |this, state, event, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let is_composing =
                        state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                    if is_composing {
                        return;
                    }
                    this.commit_active_header_edit(true, window, cx);
                }
                InputEvent::Blur => {
                    this.commit_active_header_edit(false, window, cx);
                }
                _ => {}
            },
        );

        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.active_edit = None;
            delegate.active_header_edit = Some(ActiveHeaderEdit {
                col_name,
                original_display_name,
                input,
                _subscriptions: vec![sub],
            });
            table.refresh(cx);
        });
    }

    pub(super) fn commit_active_header_edit(
        &mut self,
        refocus_table: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            self.cancel_active_edit(window, cx);
            return;
        }
        let edit_info = self.table_state.update(cx, |table, cx| {
            let edit = table.delegate_mut().active_header_edit.take()?;
            let raw = edit.input.read(cx).value().trim().to_string();
            table.refresh(cx);
            Some((edit.col_name, edit.original_display_name, raw))
        });

        let Some((col_name, original_display_name, next_display_name)) = edit_info else {
            return;
        };

        if refocus_table {
            let handle = self.table_state.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }

        if next_display_name.is_empty() || next_display_name == original_display_name {
            return;
        }

        self.rename_column_inline(
            col_name,
            original_display_name,
            next_display_name,
            window,
            cx,
        );
    }

    pub(super) fn rename_column_inline(
        &mut self,
        col_name: String,
        original_display_name: String,
        new_display_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        let patch = ColumnUpdatePatch {
            display_name: Some(new_display_name),
            col_type: None,
            options: None,
            width_px: None,
        };
        let active_table = self.active_table_name.clone();

        // Optimistically update the column title immediately.
        let local_res = self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            let res = delegate.snapshot.update_column_local(&col_name, &patch);
            if res.is_ok() {
                table.refresh(cx);
            }
            res
        });

        if let Err(err) = local_res {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Error,
                text: err.to_string(),
            });
            cx.notify();
            return;
        }

        let updated_snap = self.table_state.read(cx).delegate().snapshot.clone();
        self.selection
            .update(cx, |ch, cx| ch.notify_data_updated(cx));

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                tables.insert(active_table, updated_snap);
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                self.table_cache.insert(
                    active_table.clone(),
                    CachedTable {
                        snapshot: updated_snap,
                        dirty: false,
                    },
                );
                let core = core.clone();
                let col_c = col_name.clone();
                let target = active_table.clone();
                let load_seq = self.table_load_seq;
                let rx = self
                    .tokio
                    .spawn(async move { core.update_column(&active_table, &col_c, &patch).await });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(_)) => {
                                this.schedule_disk_flush(Some(target), false, cx);
                            }
                            Ok(Err(err)) => {
                                let revert = ColumnUpdatePatch {
                                    display_name: Some(original_display_name),
                                    col_type: None,
                                    options: None,
                                    width_px: None,
                                };
                                if this.table_load_seq == load_seq
                                    && this.active_table_name == target
                                {
                                    this.table_state.update(cx, |table, cx| {
                                        let _ = table
                                            .delegate_mut()
                                            .snapshot
                                            .update_column_local(&col_name, &revert);
                                        table.refresh(cx);
                                    });
                                    let snap =
                                        this.table_state.read(cx).delegate().snapshot.clone();
                                    this.table_cache.insert(
                                        target,
                                        CachedTable {
                                            snapshot: snap,
                                            dirty: false,
                                        },
                                    );
                                    this.selection
                                        .update(cx, |ch, cx| ch.notify_data_updated(cx));
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to rename column `{col_name}`: {err}"),
                                });
                            }
                            Err(_) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: "Background worker stopped.".to_string(),
                                });
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
                cx.notify();
            }
        }
    }

    pub fn cancel_active_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_edit = self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            let had_cell = delegate.active_edit.take().is_some();
            let had_hdr = delegate.active_header_edit.take().is_some();
            if had_hdr {
                table.refresh(cx);
            } else if had_cell {
                cx.notify();
            }
            had_cell || had_hdr
        });
        if had_edit {
            let handle = self.table_state.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    pub(super) fn commit_active_text_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            self.cancel_active_edit(window, cx);
            return;
        }
        let edit_info = self.table_state.update(cx, |table, cx| {
            let edit = table.delegate_mut().active_edit.take()?;
            let col = table
                .delegate()
                .snapshot
                .schema
                .column_by_name(&edit.col_name)?
                .clone();
            let raw = edit
                .input
                .as_ref()
                .map(|inp| inp.read(cx).value().to_string())
                .unwrap_or_default();
            cx.notify();
            Some((edit.row_id, col, edit.original_value, raw))
        });

        let Some((row_id, col, original_value, raw)) = edit_info else {
            return;
        };

        let parsed = match CellValue::parse_from_input(&col.name, col.col_type, &raw, &col.options)
        {
            Ok(v) => v,
            Err(err) => {
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Warning,
                    text: err.to_string(),
                });
                cx.notify();
                return;
            }
        };

        if parsed != original_value {
            self.commit_cell_value(row_id, col.name, parsed, window, cx);
        }

        let handle = self.table_state.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn commit_cell_value(
        &mut self,
        row_id: RowId,
        col_name: String,
        new_value: CellValue,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        // Capture previous state for rollback + optimistic update + immediate incremental formula recalc.
        let optimistic = self.table_state.update(cx, |table, cx| {
            table.delegate_mut().active_edit = None;
            let snap = &mut table.delegate_mut().snapshot;
            let schema = snap.schema.clone();
            let prev_row = snap.row(row_id).cloned()?;
            let mut next_row = prev_row.clone();
            next_row.values.insert(col_name.clone(), new_value.clone());
            next_row.updated_at = Utc::now();
            snap.upsert_row(next_row.clone());
            table.refresh(cx);
            Some((schema, prev_row, next_row))
        });

        let Some((schema, prev_row, mut next_row)) = optimistic else {
            return;
        };
        let old_value = prev_row.get(&col_name).clone();
        let value_changed = old_value != new_value;

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                next_row.row_version += 1;
                self.table_state.update(cx, |table, _| {
                    table.delegate_mut().snapshot.upsert_row(next_row);
                });
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &[row_id],
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(self.active_table_name.clone(), snap);
                if value_changed {
                    self.undo.record(
                        &schema.name,
                        UndoEntry::CellEdit {
                            row_id,
                            col_name,
                            old_value,
                            new_value,
                        },
                    );
                }
                self.banner = None;
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let store = core.store().clone();
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &[row_id],
                    cx,
                );
                let mut patch = BTreeMap::new();
                patch.insert(col_name.clone(), new_value.clone());
                let expected_version = prev_row.row_version;
                let target_table = schema.name.clone();

                let rx = self.tokio.spawn(async move {
                    store
                        .update_row(&schema, row_id, &patch, expected_version)
                        .await
                });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        let same_table = this.active_table_name == target_table;
                        match res {
                            Ok(Ok(committed_row)) => {
                                let rid = committed_row.id;
                                if value_changed {
                                    this.undo.record(
                                        &target_table,
                                        UndoEntry::CellEdit {
                                            row_id: rid,
                                            col_name: col_name.clone(),
                                            old_value: old_value.clone(),
                                            new_value: new_value.clone(),
                                        },
                                    );
                                }
                                if same_table {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().snapshot.upsert_row(committed_row);
                                    });
                                    this.recompute_active_formulas_for(&[rid], cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = None;
                            }
                            Ok(Err(CoreError::VersionConflict {
                                row_id,
                                expected_version,
                                current_row,
                            })) => {
                                let restored = current_row
                                    .map(|b| *b)
                                    .unwrap_or_else(|| prev_row.clone());
                                if same_table {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().snapshot.upsert_row(restored);
                                    });
                                    this.recompute_active_formulas_for(&[row_id], cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::VersionConflict,
                                    text: format!(
                                        "Conflict on row #{row_id} (expected v{expected_version}): updated by another session. Reverted to latest DB version."
                                    ),
                                });
                            }
                            Ok(Err(err)) => {
                                if same_table {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().snapshot.upsert_row(prev_row);
                                    });
                                    this.recompute_active_formulas_for(&[row_id], cx);
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Save failed (reverted): {err}"),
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

    pub fn adjust_numeric_cell(
        &mut self,
        row_id: RowId,
        col_name: String,
        delta: f64,
        min_value: Option<f64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let info = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            let Some(row) = snap.row(row_id).cloned() else {
                return;
            };
            (snap.schema.clone(), row)
        };
        let (schema, prev_row) = info;
        let old_value = prev_row.get(&col_name).clone();

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                let mut next = prev_row.clone();
                let updated = match next.get(&col_name) {
                    CellValue::Integer(i) => {
                        let candidate = *i + (delta as i64);
                        if min_value.is_some_and(|m| (candidate as f64) < m) {
                            self.banner = Some(BannerMessage {
                                kind: BannerKind::Warning,
                                text: format!(
                                    "`{col_name}` cannot drop below {}",
                                    min_value.unwrap()
                                ),
                            });
                            cx.notify();
                            return;
                        }
                        CellValue::Integer(candidate)
                    }
                    CellValue::Number(n) => {
                        let candidate = *n + delta;
                        if min_value.is_some_and(|m| candidate < m) {
                            self.banner = Some(BannerMessage {
                                kind: BannerKind::Warning,
                                text: format!(
                                    "`{col_name}` cannot drop below {}",
                                    min_value.unwrap()
                                ),
                            });
                            cx.notify();
                            return;
                        }
                        CellValue::Number(candidate)
                    }
                    _ => CellValue::Integer(delta.max(0.0) as i64),
                };
                next.values.insert(col_name.clone(), updated.clone());
                next.row_version += 1;
                self.table_state.update(cx, |table, _| {
                    table.delegate_mut().snapshot.upsert_row(next);
                });
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &[row_id],
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(self.active_table_name.clone(), snap);
                if old_value != updated {
                    self.undo.record(
                        &schema.name,
                        UndoEntry::CellEdit {
                            row_id,
                            col_name,
                            old_value,
                            new_value: updated,
                        },
                    );
                }
                self.banner = None;
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let store = core.store().clone();
                let target_table = schema.name.clone();
                let col_c = col_name.clone();
                let rx = self.tokio.spawn(async move {
                    store
                        .adjust_numeric(&schema, row_id, &col_c, delta, min_value, None)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        match res {
                            Ok(Ok(row)) => {
                                let rid = row.id;
                                let new_value = row.get(&col_name).clone();
                                if old_value != new_value {
                                    this.undo.record(
                                        &target_table,
                                        UndoEntry::CellEdit {
                                            row_id: rid,
                                            col_name: col_name.clone(),
                                            old_value: old_value.clone(),
                                            new_value,
                                        },
                                    );
                                }
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().snapshot.upsert_row(row);
                                    });
                                    this.recompute_active_formulas_for(&[rid], cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = None;
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: format!("Atomic adjust failed: {err}"),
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
