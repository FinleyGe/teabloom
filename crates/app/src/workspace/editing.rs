use chrono::Utc;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{App, Context, EntityInputHandler as _, Focusable, Window};
use teabloom_core::{
    CellValue, ColType, ColumnOptions, ColumnSchema, ColumnUpdatePatch, CoreError, RowId,
    build_default_row_values, validate_column_name,
};

use crate::date_picker::{DatePickerState, parse_iso_date};
use crate::delegate::{ActiveEdit, ActiveHeaderEdit, QuickAddRowDraft};
use crate::i18n::current_locale;
use crate::undo::{UndoEntry, build_row_undo_entry, diff_row_physical_values};

use super::*;

use super::cache::recompute_table_formulas;
use super::write_queue::{QueuedRowWrite, WriteDispatch};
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
            DbBackend::Ready { core, .. } => {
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
        // Clicking or pressing Enter on the bottom Quick-Add Row edits the inline draft row.
        let quick_add_col: Option<Option<String>> = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            if delegate.is_quick_add_row(row_ix) {
                Some(delegate.visible_column(col_ix).map(|c| c.name.clone()))
            } else {
                None
            }
        };
        if let Some(col_opt) = quick_add_col {
            self.begin_quick_add_row_edit(col_opt, window, cx);
            return;
        }

        let info = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            if delegate.is_add_column_slot(col_ix) {
                return;
            }
            let snap = &delegate.snapshot;
            let Some(visible) = snap.data_row_at(row_ix) else {
                return;
            };
            let Some(col) = delegate.visible_column(col_ix) else {
                return;
            };
            let Some(row) = snap.row(visible.row_id) else {
                return;
            };
            if col.is_virtual() {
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
                col.options.markdown,
                ref_choice_count,
                row.get(&col.name).clone(),
            )
        };

        let (row_id, col_name, col_type, col_is_markdown, ref_choice_count, original_value) = info;

        // Markdown-enabled Text columns open the centered WYSIWYG Focus Modal instead of
        // squeezing multi-line Markdown into a 32px grid cell.
        if col_type == ColType::Text && col_is_markdown {
            self.open_markdown_focus_modal(row_id, col_name, window, cx);
            return;
        }

        // Attachment cells are managed via upload / DetailCardPanel rather than inline text input.
        if col_type == ColType::Attachment {
            if self.can_upload_attachments() {
                self.pick_and_upload_attachments(row_id, col_name, window, cx);
            } else {
                let locale = current_locale(cx);
                let msg = if self.is_storage_configured() {
                    locale.attachment_demo_or_readonly_hint()
                } else {
                    locale.attachment_unconfigured_hint()
                };
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: msg.to_string(),
                });
                cx.notify();
            }
            return;
        }

        // Boolean toggles immediately on Enter / double-click.
        if col_type == ColType::Boolean {
            let next = !matches!(original_value, CellValue::Boolean(true));
            self.commit_cell_value(row_id, col_name, CellValue::Boolean(next), window, cx);
            return;
        }

        // SingleSelect & MultiSelect open a searchable dropdown popover with live filter + create option.
        if matches!(col_type, ColType::SingleSelect | ColType::MultiSelect) {
            let is_multi = col_type == ColType::MultiSelect;
            let placeholder = current_locale(cx).ph_search_or_create_option();
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            let col_for_sub = col_name.clone();
            let sub = cx.subscribe_in(&input, window, move |this, state, event, window, cx| {
                match event {
                    InputEvent::Change => {
                        this.table_state.update(cx, |_, cx| cx.notify());
                    }
                    InputEvent::PressEnter { .. } => {
                        let is_composing =
                            state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        if is_composing {
                            return;
                        }
                        let query = state.read(cx).value().trim().to_string();
                        this.handle_select_editor_enter(
                            row_id,
                            col_for_sub.clone(),
                            query,
                            is_multi,
                            window,
                            cx,
                        );
                    }
                    _ => {}
                }
            });
            let focus_inp = input.clone();
            self.table_state.update(cx, |table, cx| {
                let delegate = table.delegate_mut();
                delegate.active_header_edit = None;
                delegate.quick_add_draft = None;
                delegate.active_edit = Some(ActiveEdit {
                    row_id,
                    col_name,
                    original_value,
                    input: Some(input),
                    date_picker: None,
                    _subscriptions: vec![sub],
                });
                cx.notify();
            });
            window.defer(cx, move |window, cx| {
                focus_inp.update(cx, |s, cx| s.focus(window, cx));
            });
            return;
        }

        // Compact Reference columns render inline clickable pills.
        if col_type == ColType::Reference && ref_choice_count > 0 && ref_choice_count <= 6 {
            self.table_state.update(cx, |table, cx| {
                let delegate = table.delegate_mut();
                delegate.active_header_edit = None;
                delegate.quick_add_draft = None;
                delegate.active_edit = Some(ActiveEdit {
                    row_id,
                    col_name,
                    original_value,
                    input: None,
                    date_picker: None,
                    _subscriptions: Vec::new(),
                });
                cx.notify();
            });
            return;
        }

        // Date columns open inline YYYY-MM-DD input (with IME guard) + anchored DatePicker popover.
        if col_type == ColType::Date {
            let initial_text = original_value.display_string();
            let initial_date = match &original_value {
                CellValue::Date(d) => Some(*d),
                _ => parse_iso_date(&initial_text),
            };
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(initial_text)
                    .placeholder("YYYY-MM-DD")
            });
            let picker = cx.new(|cx| DatePickerState::new(initial_date, cx));
            let picker_for_sub = picker.clone();

            let sub = cx.subscribe_in(&input, window, move |this, state, event, window, cx| {
                match event {
                    InputEvent::Change => {
                        let is_composing = state
                            .update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        if is_composing {
                            return;
                        }
                        let raw = state.read(cx).value().to_string();
                        picker_for_sub.update(cx, |p, cx| p.sync_from_text(&raw, cx));
                        this.table_state.update(cx, |_, cx| cx.notify());
                    }
                    InputEvent::PressEnter { .. } => {
                        let is_composing = state
                            .update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        if is_composing {
                            return;
                        }
                        this.commit_active_text_edit(window, cx);
                    }
                    _ => {}
                }
            });

            let focus_inp = input.clone();
            self.table_state.update(cx, |table, cx| {
                let delegate = table.delegate_mut();
                delegate.active_header_edit = None;
                delegate.quick_add_draft = None;
                delegate.active_edit = Some(ActiveEdit {
                    row_id,
                    col_name,
                    original_value,
                    input: Some(input),
                    date_picker: Some(picker),
                    _subscriptions: vec![sub],
                });
                cx.notify();
            });
            window.defer(cx, move |window, cx| {
                focus_inp.update(cx, |s, cx| {
                    s.focus(window, cx);
                    s.select_all(window, cx);
                });
            });
            return;
        }

        // Text, Number, Integer, or large Reference use InputState with IME guard.
        let initial_text = original_value.display_string();
        let placeholder = match col_type {
            ColType::Date => "YYYY-MM-DD",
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
                date_picker: None,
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
            DbBackend::Ready { core, .. } => {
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
            let had_draft = delegate.quick_add_draft.take().is_some();
            if had_hdr {
                table.refresh(cx);
            } else if had_cell || had_draft {
                cx.notify();
            }
            had_cell || had_hdr || had_draft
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

    /// Commit an active inline Date cell edit if its text is valid and changed;
    /// otherwise cancel and restore the original value without dirty-writing.
    pub fn commit_or_cancel_active_date_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

        if let Ok(parsed) =
            CellValue::parse_from_input(&col.name, col.col_type, &raw, &col.options)
            && parsed != original_value
        {
            self.commit_cell_value(row_id, col.name, parsed, window, cx);
        }

        let handle = self.table_state.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn handle_select_editor_enter(
        &mut self,
        row_id: RowId,
        col_name: String,
        query: String,
        is_multi: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if query.is_empty() {
            if is_multi {
                self.cancel_active_edit(window, cx);
            }
            return;
        }
        let exact_or_first: Option<String> = {
            let table = self.table_state.read(cx);
            let choices = table
                .delegate()
                .snapshot
                .schema
                .column_by_name(&col_name)
                .map(|c| c.options.choices.as_slice())
                .unwrap_or(&[]);
            choices
                .iter()
                .find(|c| c.value.eq_ignore_ascii_case(&query))
                .map(|c| c.value.clone())
        };
        if let Some(existing) = exact_or_first {
            if is_multi {
                self.toggle_multi_select_option(row_id, col_name, existing, window, cx);
            } else {
                self.commit_cell_value(row_id, col_name, CellValue::Text(existing), window, cx);
            }
        } else {
            self.create_and_select_option(row_id, col_name, query, is_multi, window, cx);
        }
    }

    pub fn toggle_multi_select_option(
        &mut self,
        row_id: RowId,
        col_name: String,
        option_val: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut current = match self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .row(row_id)
            .map(|r| r.get(&col_name))
        {
            Some(CellValue::MultiSelect(items)) => items.clone(),
            _ => Vec::new(),
        };
        if let Some(pos) = current.iter().position(|s| s == &option_val) {
            current.remove(pos);
        } else {
            current.push(option_val);
        }
        let next = if current.is_empty() {
            CellValue::Null
        } else {
            CellValue::MultiSelect(current)
        };
        self.commit_cell_value_keeping_editor(row_id, col_name, next, true, window, cx);
    }

    pub fn commit_cell_value(
        &mut self,
        row_id: RowId,
        col_name: String,
        new_value: CellValue,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_cell_value_keeping_editor(row_id, col_name, new_value, false, window, cx);
    }

    /// Commit a cell value only if `table_name` matches the currently active table, guarding
    /// against cross-table contamination from late debounced editor callbacks.
    pub fn commit_cell_value_for_table(
        &mut self,
        table_name: String,
        row_id: RowId,
        col_name: String,
        new_value: CellValue,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if table_name != self.active_table_name {
            return;
        }
        self.commit_cell_value_keeping_editor(row_id, col_name, new_value, false, window, cx);
    }

    /// Open the centered WYSIWYG Markdown Focus Modal for `(row_id, col_name)` on the active table.
    /// Flushes any pending `DetailCardPanel` edits first so the modal always opens with the latest
    /// single-source-of-truth text.
    pub fn open_markdown_focus_modal(
        &mut self,
        row_id: RowId,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.flush_detail_card_markdown_editors(window, cx);
        if matches!(self.active_sheet, Some(ActiveSheet::MarkdownFocus(_))) {
            self.close_markdown_focus_modal(window, cx);
        }
        self.cancel_active_edit(window, cx);
        self.close_column_popovers(cx);

        let info = {
            let table = self.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            snap.schema.column_by_name(&col_name).and_then(|col| {
                if col.is_virtual() || col.col_type != ColType::Text {
                    return None;
                }
                let row = snap.row(row_id)?;
                let primary_name = snap
                    .schema
                    .primary_column()
                    .map(|c| c.name.as_str())
                    .unwrap_or("title");
                let row_title = row.get(primary_name).display_string().trim().to_string();
                let row_title = if row_title.is_empty() {
                    format!("#{row_id}")
                } else {
                    row_title
                };
                Some((
                    snap.schema.name.clone(),
                    row_title,
                    col.display_name.clone(),
                    row.get(&col_name).display_string(),
                ))
            })
        };

        let Some((table_name, row_title, col_display_name, initial_text)) = info else {
            return;
        };

        let read_only = self.is_read_only();
        let placeholder: gpui_kit::SharedString =
            current_locale(cx).markdown_editor_placeholder().into();

        let editor = cx.new(|cx| {
            crate::markdown_editor::TeabloomMarkdownEditor::new(
                crate::markdown_editor::MarkdownEditorOptions {
                    initial_text,
                    placeholder,
                    mode: crate::markdown_editor::MarkdownEditorMode::Wysiwyg,
                    read_only,
                    debounce_ms: crate::markdown_editor::DEFAULT_DEBOUNCE_MS,
                    font_size: gpui_kit::px(14.5),
                    min_height: gpui_kit::px(420.0),
                },
                window,
                cx,
            )
        });

        let bound_table = table_name.clone();
        let bound_col = col_name.clone();
        let sub = cx.subscribe_in(
            &editor,
            window,
            move |this, _ed, event: &crate::markdown_editor::MarkdownEditorEvent, window, cx| {
                if let crate::markdown_editor::MarkdownEditorEvent::Changed(new_text) = event {
                    if !this.is_read_only() {
                        this.commit_cell_value_for_table(
                            bound_table.clone(),
                            row_id,
                            bound_col.clone(),
                            CellValue::Text(new_text.clone()),
                            window,
                            cx,
                        );
                        this.sync_detail_card_markdown_editor(
                            &bound_table,
                            row_id,
                            &bound_col,
                            new_text,
                            cx,
                        );
                    }
                    cx.notify();
                }
            },
        );

        let obs = cx.observe(&editor, |_, _, cx| {
            cx.notify();
        });
        let editor_to_focus = editor.clone();
        self.active_sheet = Some(ActiveSheet::MarkdownFocus(
            crate::sheets::MarkdownFocusForm {
                table_name,
                row_id,
                col_name,
                row_title,
                col_display_name,
                editor,
                read_only,
                _subscriptions: vec![sub, obs],
            },
        ));
        window.defer(cx, move |window, cx| {
            editor_to_focus.update(cx, |ed, cx| ed.focus(window, cx));
        });
        cx.notify();
    }

    /// Flush any unsaved edits in the Markdown Focus Modal, sync `DetailCardPanel`, close the
    /// modal, and return keyboard focus to the grid.
    pub fn close_markdown_focus_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ActiveSheet::MarkdownFocus(form)) = self.active_sheet.take() else {
            return;
        };
        if !self.is_read_only()
            && let Some(text) = form
                .editor
                .update(cx, |ed, cx| ed.flush_returning_text(window, cx))
        {
            self.commit_cell_value_for_table(
                form.table_name.clone(),
                form.row_id,
                form.col_name.clone(),
                CellValue::Text(text.clone()),
                window,
                cx,
            );
            self.sync_detail_card_markdown_editor(
                &form.table_name,
                form.row_id,
                &form.col_name,
                &text,
                cx,
            );
        } else {
            let final_text = form.editor.read(cx).last_committed_text().to_string();
            self.sync_detail_card_markdown_editor(
                &form.table_name,
                form.row_id,
                &form.col_name,
                &final_text,
                cx,
            );
        }
        self.focus_grid(window, cx);
        cx.notify();
    }

    pub fn toggle_markdown_focus_mode(&mut self, cx: &mut Context<Self>) {
        if let Some(ActiveSheet::MarkdownFocus(form)) = &self.active_sheet {
            form.editor.update(cx, |ed, cx| {
                ed.toggle_mode(cx);
            });
            cx.notify();
        }
    }

    /// Atomically update one or more columns on a single row (e.g. Gantt bar drag updating
    /// start/end dates) using `CoreService::update_row` with optimistic locking, formula
    /// recomputation, and a single `UndoEntry::RowFieldsEdit` Undo/Redo step.
    pub fn commit_row_fields(
        &mut self,
        row_id: RowId,
        patch: BTreeMap<String, CellValue>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || patch.is_empty() {
            return;
        }
        let optimistic = self.table_state.update(cx, |table, cx| {
            let snap = &mut table.delegate_mut().snapshot;
            let schema = snap.schema.clone();
            let prev_row = snap.row(row_id).cloned()?;
            let mut old_values = BTreeMap::new();
            let mut changed_patch = BTreeMap::new();
            for (col, val) in patch {
                let prev = prev_row.get(&col).clone();
                if prev != val {
                    old_values.insert(col.clone(), prev);
                    changed_patch.insert(col, val);
                }
            }
            if changed_patch.is_empty() {
                return None;
            }
            let mut next_row = prev_row.clone();
            for (col, val) in &changed_patch {
                next_row.values.insert(col.clone(), val.clone());
            }
            next_row.updated_at = Utc::now();
            snap.upsert_row(next_row.clone());
            table.refresh(cx);
            Some((schema, prev_row, next_row, old_values, changed_patch))
        });

        let Some((schema, prev_row, _next_row, old_values, changed_patch)) = optimistic else {
            return;
        };

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &[row_id],
                    cx,
                );
                let core = core.clone();
                let target_table = schema.name.clone();
                let schema_c = schema.clone();
                let patch_c = changed_patch.clone();
                let expected_version = prev_row.row_version;
                let rx = self.tokio.spawn(async move {
                    core.update_row(&schema_c, row_id, &patch_c, expected_version)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        let same_table = this.active_table_name == target_table;
                        match res {
                            Ok(Ok(committed_row)) => {
                                let (diff_old, diff_new) =
                                    diff_row_physical_values(&schema, &prev_row, &committed_row);
                                if !diff_old.is_empty() {
                                    this.undo.record(
                                        &target_table,
                                        UndoEntry::RowFieldsEdit {
                                            row_id: committed_row.id,
                                            old_values: diff_old,
                                            new_values: diff_new,
                                        },
                                    );
                                } else {
                                    this.undo.record(
                                        &target_table,
                                        UndoEntry::RowFieldsEdit {
                                            row_id: committed_row.id,
                                            old_values,
                                            new_values: changed_patch,
                                        },
                                    );
                                }
                                if same_table {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().snapshot.upsert_row(committed_row);
                                    });
                                    this.recompute_active_formulas_for(&[row_id], cx);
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
                                let restored = current_row.map(|b| *b).unwrap_or(prev_row);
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
                            Err(_) => {
                                if same_table {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().snapshot.upsert_row(prev_row);
                                    });
                                    this.recompute_active_formulas_for(&[row_id], cx);
                                }
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    pub fn commit_cell_value_keeping_editor(
        &mut self,
        row_id: RowId,
        col_name: String,
        new_value: CellValue,
        keep_editor: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let mut input_to_clear: Option<gpui_kit::Entity<InputState>> = None;
        // Capture previous state for rollback + optimistic update + immediate incremental formula recalc.
        let optimistic = self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            if keep_editor {
                if let Some(edit) = &mut delegate.active_edit {
                    edit.original_value = new_value.clone();
                    input_to_clear = edit.input.clone();
                }
            } else {
                delegate.active_edit = None;
            }
            let snap = &mut delegate.snapshot;
            let schema = snap.schema.clone();
            let prev_row = snap.row(row_id).cloned()?;
            let mut next_row = prev_row.clone();
            next_row.values.insert(col_name.clone(), new_value.clone());
            next_row.updated_at = Utc::now();
            snap.upsert_row(next_row.clone());
            table.refresh(cx);
            Some((schema, prev_row, next_row))
        });
        if let Some(inp) = input_to_clear {
            inp.update(cx, |s, cx| s.set_value("", window, cx));
        }

        let Some((schema, prev_row, _next_row)) = optimistic else {
            return;
        };
        let old_value = prev_row.get(&col_name).clone();

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { .. } => {
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &[row_id],
                    cx,
                );
                let dispatch = self.row_writes.enqueue(
                    schema,
                    row_id,
                    col_name,
                    old_value,
                    new_value,
                    prev_row,
                );
                if let WriteDispatch::SendNow(write) = dispatch {
                    self.dispatch_queued_row_write(*write, window, cx);
                }
            }
        }
    }

    fn dispatch_queued_row_write(
        &mut self,
        write: QueuedRowWrite,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(core) = self.active_core() else {
            self.row_writes.on_commit_err(&write.table_name, write.row_id);
            return;
        };
        let target_table = write.table_name.clone();
        let row_id = write.row_id;
        let schema = write.schema.clone();
        let patch = write.patch.clone();
        let expected_version = write.expected_version;
        let fallback_row = write.fallback_row;
        let undo_changes = write.undo_changes;

        let rx = self.tokio.spawn(async move {
            core.update_row(&schema, row_id, &patch, expected_version)
                .await
        });

        let schema_for_undo = write.schema;
        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let same_table = this.active_table_name == target_table;
                match res {
                    Ok(Ok(committed_row)) => {
                        let rid = committed_row.id;
                        if let Some(entry) =
                            build_row_undo_entry(&schema_for_undo, &fallback_row, &committed_row)
                        {
                            this.undo.record(&target_table, entry);
                        } else {
                            for (col_name, old_value, new_value) in undo_changes {
                                if old_value != new_value {
                                    this.undo.record(
                                        &target_table,
                                        UndoEntry::CellEdit {
                                            row_id: rid,
                                            col_name,
                                            old_value,
                                            new_value,
                                        },
                                    );
                                }
                            }
                        }
                        let (merged_for_ui, next_write) =
                            this.row_writes.on_commit_ok(&target_table, &committed_row);
                        if same_table {
                            this.table_state.update(cx, |table, _| {
                                table.delegate_mut().snapshot.upsert_row(merged_for_ui);
                            });
                            this.recompute_active_formulas_for(&[rid], cx);
                            this.mirror_active_snapshot_to_cache(false, cx);
                        } else if let Some(entry) = this.table_cache.get_mut(&target_table) {
                            entry.dirty = true;
                        }
                        this.banner = None;
                        if let Some(follow_up) = next_write {
                            this.dispatch_queued_row_write(follow_up, window, cx);
                        }
                    }
                    Ok(Err(CoreError::VersionConflict {
                        row_id,
                        expected_version,
                        current_row,
                    })) => {
                        this.row_writes.on_commit_err(&target_table, row_id);
                        let restored = current_row.map(|b| *b).unwrap_or(fallback_row);
                        if same_table {
                            this.table_state.update(cx, |table, _| {
                                table.delegate_mut().snapshot.upsert_row(restored);
                            });
                            this.recompute_active_formulas_for(&[row_id], cx);
                            this.mirror_active_snapshot_to_cache(false, cx);
                        } else if let Some(entry) = this.table_cache.get_mut(&target_table) {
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
                        this.row_writes.on_commit_err(&target_table, row_id);
                        if same_table {
                            this.table_state.update(cx, |table, _| {
                                table.delegate_mut().snapshot.upsert_row(fallback_row);
                            });
                            this.recompute_active_formulas_for(&[row_id], cx);
                        }
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: format!("Save failed (reverted): {err}"),
                        });
                    }
                    Err(_) => {
                        this.row_writes.on_commit_err(&target_table, row_id);
                    }
                }
                cx.notify();
            });
        })
        .detach();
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
            DbBackend::Ready { core, .. } => {
                let core = core.clone();
                let target_table = schema.name.clone();
                let col_c = col_name.clone();
                let schema_for_undo = schema.clone();
                let rx = self.tokio.spawn(async move {
                    core.adjust_numeric_with_schema(&schema, row_id, &col_c, delta, min_value, None)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        match res {
                            Ok(Ok(row)) => {
                                let rid = row.id;
                                if let Some(entry) =
                                    build_row_undo_entry(&schema_for_undo, &prev_row, &row)
                                {
                                    this.undo.record(&target_table, entry);
                                } else {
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

    // -----------------------------------------------------------------------
    // Bottom Inline Quick-Add Row (with Column Defaults)
    // -----------------------------------------------------------------------

    pub fn begin_quick_add_row_edit(
        &mut self,
        col_name_opt: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        self.close_column_popovers(cx);
        self.flush_quick_add_active_input(cx);

        let col_info = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let snap = &delegate.snapshot;
            let target_col = col_name_opt
                .as_deref()
                .and_then(|n| snap.schema.column_by_name(n))
                .filter(|c| !c.is_virtual())
                .or_else(|| {
                    snap.schema
                        .primary_column()
                        .filter(|c| !c.is_virtual())
                })
                .or_else(|| {
                    snap.schema
                        .columns
                        .iter()
                        .find(|c| !c.is_virtual())
                })
                .cloned();
            target_col.map(|col| (snap.schema.clone(), col))
        };
        let Some((schema, col)) = col_info else {
            return;
        };

        let current_val = self.table_state.update(cx, |table, _| {
            let delegate = table.delegate_mut();
            delegate.active_edit = None;
            delegate.active_header_edit = None;
            let draft = delegate.quick_add_draft.get_or_insert_with(|| {
                QuickAddRowDraft::new(build_default_row_values(&schema, None))
            });
            draft
                .values
                .get(&col.name)
                .cloned()
                .unwrap_or(CellValue::Null)
        });

        if col.col_type == ColType::Boolean {
            let next = !matches!(current_val, CellValue::Boolean(true));
            self.set_quick_add_draft_value(col.name, CellValue::Boolean(next), false, window, cx);
            return;
        }

        let is_select = matches!(col.col_type, ColType::SingleSelect | ColType::MultiSelect);
        let is_multi = col.col_type == ColType::MultiSelect;
        let col_name = col.name.clone();

        let input = if is_select {
            let ph = current_locale(cx).ph_search_or_create_option();
            cx.new(|cx| InputState::new(window, cx).placeholder(ph))
        } else {
            let init = current_val.display_string();
            let ph = match col.col_type {
                ColType::Date => "YYYY-MM-DD",
                ColType::Integer => "0",
                ColType::Number => "0.0",
                ColType::Reference => "row id",
                _ => current_locale(cx).ph_quick_add_row(),
            };
            cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder(ph);
                if !init.is_empty() {
                    s.set_value(&init, window, cx);
                }
                s
            })
        };

        let date_picker_opt = if col.col_type == ColType::Date {
            let init_date = match &current_val {
                CellValue::Date(d) => Some(*d),
                _ => parse_iso_date(&current_val.display_string()),
            };
            Some(cx.new(|cx| DatePickerState::new(init_date, cx)))
        } else {
            None
        };

        let col_for_sub = col_name.clone();
        let dp_for_sub = date_picker_opt.clone();
        let sub = cx.subscribe_in(&input, window, move |this, state, event, window, cx| {
            match event {
                InputEvent::Change if is_select => {
                    this.table_state.update(cx, |_, cx| cx.notify());
                }
                InputEvent::Change if dp_for_sub.is_some() => {
                    let is_composing =
                        state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                    if !is_composing
                        && let Some(dp) = &dp_for_sub
                    {
                        let raw = state.read(cx).value().to_string();
                        dp.update(cx, |p, cx| p.sync_from_text(&raw, cx));
                        this.table_state.update(cx, |_, cx| cx.notify());
                    }
                }
                InputEvent::PressEnter { .. } => {
                    let is_composing =
                        state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                    if is_composing {
                        return;
                    }
                    if is_select {
                        let q = state.read(cx).value().trim().to_string();
                        if q.is_empty() {
                            this.commit_quick_add_row(window, cx);
                        } else {
                            this.create_and_select_option_for_draft(
                                col_for_sub.clone(),
                                q,
                                is_multi,
                                window,
                                cx,
                            );
                        }
                    } else {
                        this.commit_quick_add_row(window, cx);
                    }
                }
                _ => {}
            }
        });

        let focus_inp = input.clone();
        self.table_state.update(cx, |table, cx| {
            if let Some(draft) = &mut table.delegate_mut().quick_add_draft {
                draft.active_col = Some(col_name);
                draft.input = Some(input);
                draft.date_picker = date_picker_opt;
                draft._subscriptions = vec![sub];
            }
            cx.notify();
        });
        window.defer(cx, move |window, cx| {
            focus_inp.update(cx, |s, cx| {
                s.focus(window, cx);
                if !is_select {
                    s.select_all(window, cx);
                }
            });
        });
    }

    fn flush_quick_add_active_input(&mut self, cx: &mut Context<Self>) {
        let pending: Option<(String, ColumnSchema, String)> = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let draft = delegate.quick_add_draft.as_ref();
            draft.and_then(|d| {
                let col_name = d.active_col.as_ref()?;
                let col = delegate.snapshot.schema.column_by_name(col_name)?;
                if matches!(col.col_type, ColType::SingleSelect | ColType::MultiSelect) {
                    return None;
                }
                let raw = d.input.as_ref()?.read(cx).value().to_string();
                Some((col_name.clone(), col.clone(), raw))
            })
        };
        if let Some((col_name, col, raw)) = pending
            && let Ok(parsed) =
                CellValue::parse_from_input(&col.name, col.col_type, &raw, &col.options)
        {
            self.table_state.update(cx, |table, _| {
                if let Some(draft) = &mut table.delegate_mut().quick_add_draft {
                    draft.values.insert(col_name, parsed);
                }
            });
        }
    }

    pub fn set_quick_add_draft_value(
        &mut self,
        col_name: String,
        value: CellValue,
        close_active_col: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut input_to_clear = None;
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            let schema = delegate.snapshot.schema.clone();
            let draft = delegate.quick_add_draft.get_or_insert_with(|| {
                QuickAddRowDraft::new(build_default_row_values(&schema, None))
            });
            draft.values.insert(col_name, value);
            if close_active_col {
                draft.active_col = None;
                draft.input = None;
                draft.date_picker = None;
                draft._subscriptions.clear();
            } else {
                input_to_clear = draft.input.clone();
            }
            cx.notify();
        });
        if let Some(inp) = input_to_clear {
            inp.update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    pub fn close_quick_add_active_date_picker(&mut self, cx: &mut Context<Self>) {
        self.flush_quick_add_active_input(cx);
        self.table_state.update(cx, |table, cx| {
            if let Some(draft) = &mut table.delegate_mut().quick_add_draft {
                draft.active_col = None;
                draft.input = None;
                draft.date_picker = None;
                draft._subscriptions.clear();
                cx.notify();
            }
        });
    }

    pub fn toggle_quick_add_draft_multi_option(
        &mut self,
        col_name: String,
        option_val: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut current = match self
            .table_state
            .read(cx)
            .delegate()
            .quick_add_draft
            .as_ref()
            .and_then(|d| d.values.get(&col_name))
        {
            Some(CellValue::MultiSelect(v)) => v.clone(),
            _ => Vec::new(),
        };
        if let Some(pos) = current.iter().position(|s| s == &option_val) {
            current.remove(pos);
        } else {
            current.push(option_val);
        }
        let next = if current.is_empty() {
            CellValue::Null
        } else {
            CellValue::MultiSelect(current)
        };
        self.set_quick_add_draft_value(col_name, next, false, window, cx);
    }

    pub fn create_and_select_option_for_draft(
        &mut self,
        col_name: String,
        label: String,
        is_multi: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(canonical) = self.ensure_select_option_exists(&col_name, &label, cx) else {
            return;
        };
        if is_multi {
            self.toggle_quick_add_draft_multi_option(col_name, canonical, window, cx);
        } else {
            self.set_quick_add_draft_value(col_name, CellValue::Text(canonical), true, window, cx);
        }
    }

    pub fn commit_quick_add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        self.flush_quick_add_active_input(cx);
        let values = self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            let vals = delegate
                .quick_add_draft
                .take()
                .map(|d| d.values)
                .unwrap_or_else(|| {
                    build_default_row_values(&delegate.snapshot.schema, Some("New Item"))
                });
            cx.notify();
            vals
        });
        self.create_row_with_values(values, None, window, cx);
    }
}
