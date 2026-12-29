use gpui_kit::component::input::InputEvent;
use gpui_kit::{Context, EntityInputHandler as _, Focusable, Window};
use teabloom_core::{
    CellValue, ColType, ColumnUpdatePatch, CoreError, NewColumnDef, NewTableDef,
    RowId, SelectOption, StyleConditionOp, StyleTarget,
};

use crate::sheets::{
    ActiveSheet, CreateTableForm, DefaultValueMode, EditColumnForm, EditColumnTab,
    QuickAddColumnForm, RenameTableForm, deduplicate_column_name,
};
use super::*;

impl WorkspaceView {
    // -----------------------------------------------------------------------
    // Schema DDL Sheets (Create / Rename Table, Quick Add / Edit Column) & Settings
    // -----------------------------------------------------------------------

    pub fn open_create_table_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        self.close_column_popovers(cx);
        let default_ref = self.tables.first().map(|t| t.name.clone());
        let form = CreateTableForm::new(default_ref, window, cx);
        self.active_sheet = Some(ActiveSheet::CreateTable(form));
        cx.notify();
    }

    pub fn open_rename_table_sheet(
        &mut self,
        table_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        self.close_column_popovers(cx);
        let Some(summary) = self.tables.iter().find(|t| t.name == table_name) else {
            return;
        };
        let form = RenameTableForm::new(
            table_name,
            &summary.display_name,
            summary.tree_enabled,
            window,
            cx,
        );
        self.active_sheet = Some(ActiveSheet::RenameTable(form));
        cx.notify();
    }

    pub fn quick_add_col_popover(&self) -> Option<&QuickAddColumnForm> {
        self.quick_add_col_popover.as_ref()
    }

    pub fn edit_col_popover(&self) -> Option<&EditColumnForm> {
        self.edit_col_popover.as_ref()
    }

    pub fn available_table_names(&self) -> Vec<String> {
        self.tables.iter().map(|t| t.name.clone()).collect()
    }

    pub fn available_trigger_watch_columns(
        &self,
        exclude_col: Option<&str>,
        cx: &gpui_kit::App,
    ) -> Vec<(String, String)> {
        let snap = &self.table_state.read(cx).delegate().snapshot;
        snap.schema
            .columns
            .iter()
            .filter(|c| !c.is_virtual() && exclude_col != Some(c.name.as_str()))
            .map(|c| {
                (
                    c.name.clone(),
                    crate::sheets::format_trigger_column_label(&c.display_name, &c.name),
                )
            })
            .collect()
    }

    pub fn dynamic_trigger_presets_for_quick_add(
        &self,
        cx: &gpui_kit::App,
    ) -> Vec<crate::sheets::DynamicTriggerPreset> {
        let Some(form) = &self.quick_add_col_popover else {
            return Vec::new();
        };
        let snap = &self.table_state.read(cx).delegate().snapshot;
        let target_choices = if matches!(form.col_type, ColType::SingleSelect | ColType::MultiSelect)
        {
            crate::sheets::parse_choices_csv(&form.choices_input.read(cx).value())
        } else {
            Vec::new()
        };
        crate::sheets::build_dynamic_trigger_presets(
            &snap.schema,
            None,
            form.col_type,
            &target_choices,
            current_locale(cx),
        )
    }

    pub fn dynamic_trigger_presets_for_edit_col(
        &self,
        cx: &gpui_kit::App,
    ) -> Vec<crate::sheets::DynamicTriggerPreset> {
        let Some(form) = &self.edit_col_popover else {
            return Vec::new();
        };
        let snap = &self.table_state.read(cx).delegate().snapshot;
        crate::sheets::build_dynamic_trigger_presets(
            &snap.schema,
            Some(&form.col_name),
            form.col_type,
            &form.choices,
            current_locale(cx),
        )
    }

    fn sample_physical_row_for_trigger_preview(
        &self,
        cx: &gpui_kit::App,
    ) -> (
        teabloom_core::TableSchema,
        Option<usize>,
        std::collections::BTreeMap<String, CellValue>,
    ) {
        let snap = &self.table_state.read(cx).delegate().snapshot;
        let mut row_map = std::collections::BTreeMap::new();
        let first_row = snap
            .tree
            .visible_rows
            .first()
            .and_then(|vr| snap.row(vr.row_id))
            .or_else(|| snap.rows.values().next());
        let sample_row_num = first_row.map(|_| 1usize);
        for col in &snap.schema.columns {
            if col.is_virtual() {
                continue;
            }
            let val = first_row
                .map(|r| r.get(&col.name).clone())
                .unwrap_or(CellValue::Null);
            row_map.insert(col.name.clone(), val);
        }
        (snap.schema.clone(), sample_row_num, row_map)
    }

    pub fn close_quick_add_column(&mut self, cx: &mut Context<Self>) {
        if self.quick_add_col_popover.take().is_some() {
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn close_edit_column(&mut self, cx: &mut Context<Self>) {
        if self.edit_col_popover.take().is_some() {
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn close_column_popovers(&mut self, cx: &mut Context<Self>) {
        let had =
            self.quick_add_col_popover.take().is_some() | self.edit_col_popover.take().is_some();
        if had {
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_quick_add_col_type(
        &mut self,
        ty: ColType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.quick_add_col_popover {
            let prev_ty = form.col_type;
            form.col_type = ty;
            form.error = None;
            if !teabloom_core::supports_default_formula(ty) {
                form.default_mode = DefaultValueMode::Fixed;
            }
            let ph = current_locale(cx).ph_default_formula(ty);
            form.default_formula_input.update(cx, |input, cx| {
                input.set_placeholder(ph, window, cx);
            });
            if ty.is_system_timestamp() {
                let locale = current_locale(cx);
                let cur_val = form.display_name_input.read(cx).value().trim().to_string();
                let is_prev_default = prev_ty.is_system_timestamp()
                    && cur_val == locale.col_type_label(prev_ty);
                if cur_val.is_empty() || is_prev_default {
                    let default_label = locale.col_type_label(ty).to_string();
                    form.display_name_input.update(cx, |input, cx| {
                        input.set_value(default_label, window, cx);
                    });
                }
            }
            self.refresh_quick_add_default_formula_preview(window, cx);
            self.refresh_quick_add_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_quick_add_col_ref_table(&mut self, table: String, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.quick_add_col_popover {
            form.ref_table = Some(table);
            form.error = None;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_quick_add_col_stepper(&mut self, stepper: bool, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.quick_add_col_popover {
            form.stepper = stepper;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_quick_add_col_markdown(&mut self, markdown: bool, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.quick_add_col_popover {
            form.markdown = markdown;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_quick_add_col_default_mode(
        &mut self,
        mode: DefaultValueMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.quick_add_col_popover {
            if mode == DefaultValueMode::Formula
                && !teabloom_core::supports_default_formula(form.col_type)
            {
                return;
            }
            form.default_mode = mode;
            form.error = None;
            let focus_target = match mode {
                DefaultValueMode::Fixed => form.default_value_input.clone(),
                DefaultValueMode::Formula => form.default_formula_input.clone(),
            };
            focus_target.update(cx, |s, cx| s.focus(window, cx));
            self.refresh_quick_add_default_formula_preview(window, cx);
            self.refresh_quick_add_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn apply_quick_add_col_default_preset(
        &mut self,
        expr: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.quick_add_col_popover {
            form.default_mode = DefaultValueMode::Formula;
            form.error = None;
            form.default_formula_ac.update(cx, |ac, cx| ac.close(cx));
            form.default_formula_input.update(cx, |input, cx| {
                input.set_value(expr, window, cx);
            });
            self.refresh_quick_add_default_formula_preview(window, cx);
            self.refresh_quick_add_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_type(
        &mut self,
        ty: ColType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover {
            form.col_type = ty;
            form.error = None;
            if !teabloom_core::supports_default_formula(ty) {
                form.default_mode = DefaultValueMode::Fixed;
            }
            let ph = current_locale(cx).ph_default_formula(ty);
            form.default_formula_input.update(cx, |input, cx| {
                input.set_placeholder(ph, window, cx);
            });
            self.refresh_edit_col_default_formula_preview(window, cx);
            self.refresh_edit_col_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_default_mode(
        &mut self,
        mode: DefaultValueMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover {
            if mode == DefaultValueMode::Formula
                && !teabloom_core::supports_default_formula(form.col_type)
            {
                return;
            }
            form.default_mode = mode;
            form.error = None;
            let focus_target = match mode {
                DefaultValueMode::Fixed => form.default_value_input.clone(),
                DefaultValueMode::Formula => form.default_formula_input.clone(),
            };
            focus_target.update(cx, |s, cx| s.focus(window, cx));
            self.refresh_edit_col_default_formula_preview(window, cx);
            self.refresh_edit_col_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn apply_edit_col_default_preset(
        &mut self,
        expr: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover {
            form.default_mode = DefaultValueMode::Formula;
            form.error = None;
            form.default_formula_ac.update(cx, |ac, cx| ac.close(cx));
            form.default_formula_input.update(cx, |input, cx| {
                input.set_value(expr, window, cx);
            });
            self.refresh_edit_col_default_formula_preview(window, cx);
            self.refresh_edit_col_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub(super) fn refresh_quick_add_default_formula_preview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.quick_add_col_popover else {
            return;
        };
        form.default_formula_preview_seq = form.default_formula_preview_seq.wrapping_add(1);
        let seq = form.default_formula_preview_seq;
        let Some(req) = form.build_default_formula_preview_request(cx) else {
            form.default_formula_preview = None;
            return;
        };
        let DbBackend::Ready { core, .. } = &self.db else {
            return;
        };
        if !core.backend_kind().is_remote() {
            form.default_formula_preview = form.preview_default_formula_with(core.formula(), cx);
            return;
        }
        let core = core.clone();
        let table = self.active_table_name.clone();
        let rx = self.tokio.spawn(async move {
            core.preview_default_formula(&table, &req).await
        });
        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                if let Some(form) = &mut this.quick_add_col_popover
                    && form.default_formula_preview_seq == seq
                {
                    form.default_formula_preview = match res {
                        Ok(Ok(val)) => Some(Ok(if val.is_null() {
                            "null".to_string()
                        } else {
                            val.display_string()
                        })),
                        Ok(Err(err)) => Some(Err(err.to_string())),
                        Err(_) => None,
                    };
                    this.table_state.update(cx, |_, cx| cx.notify());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_edit_col_default_formula_preview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.edit_col_popover else {
            return;
        };
        form.default_formula_preview_seq = form.default_formula_preview_seq.wrapping_add(1);
        let seq = form.default_formula_preview_seq;
        let Some(req) = form.build_default_formula_preview_request(cx) else {
            form.default_formula_preview = None;
            return;
        };
        let DbBackend::Ready { core, .. } = &self.db else {
            return;
        };
        if !core.backend_kind().is_remote() {
            form.default_formula_preview = form.preview_default_formula_with(core.formula(), cx);
            return;
        }
        let core = core.clone();
        let table = self.active_table_name.clone();
        let rx = self.tokio.spawn(async move {
            core.preview_default_formula(&table, &req).await
        });
        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                if let Some(form) = &mut this.edit_col_popover
                    && form.default_formula_preview_seq == seq
                {
                    form.default_formula_preview = match res {
                        Ok(Ok(val)) => Some(Ok(if val.is_null() {
                            "null".to_string()
                        } else {
                            val.display_string()
                        })),
                        Ok(Err(err)) => Some(Err(err.to_string())),
                        Err(_) => None,
                    };
                    this.table_state.update(cx, |_, cx| cx.notify());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn toggle_quick_add_col_trigger_watch(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.quick_add_col_popover {
            if let Some(pos) = form
                .trigger_watch_columns
                .iter()
                .position(|c| c == &col_name)
            {
                form.trigger_watch_columns.remove(pos);
            } else {
                form.trigger_watch_columns.push(col_name);
            }
            form.error = None;
            self.refresh_quick_add_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_quick_add_col_trigger_on_create(
        &mut self,
        on_create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.quick_add_col_popover {
            form.trigger_on_create = on_create;
            form.error = None;
            self.refresh_quick_add_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn apply_quick_add_col_trigger_preset(
        &mut self,
        expr: String,
        watch_cols: Vec<String>,
        trigger_on_create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.quick_add_col_popover {
            for w in watch_cols {
                if !form.trigger_watch_columns.contains(&w) {
                    form.trigger_watch_columns.push(w);
                }
            }
            form.trigger_on_create = trigger_on_create;
            form.error = None;
            form.trigger_formula_ac.update(cx, |ac, cx| ac.close(cx));
            form.trigger_formula_input.update(cx, |input, cx| {
                input.set_value(expr, window, cx);
            });
            self.refresh_quick_add_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn toggle_quick_add_trigger_help(&mut self, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.quick_add_col_popover {
            form.show_trigger_help = !form.show_trigger_help;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn insert_quick_add_trigger_snippet(
        &mut self,
        snippet: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.quick_add_col_popover {
            form.trigger_formula_ac.update(cx, |ac, cx| {
                ac.suppress_next_change();
                ac.close(cx);
            });
            form.trigger_formula_input.update(cx, |input, cx| {
                input.replace(snippet.to_string(), window, cx);
                input.focus(window, cx);
            });
            self.refresh_quick_add_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn fix_quick_add_trigger_column_ref(
        &mut self,
        root: &str,
        wrong: &str,
        correct: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.quick_add_col_popover {
            let current = form.trigger_formula_input.read(cx).value().to_string();
            let fixed = crate::sheets::replace_trigger_column_ref(&current, root, wrong, correct);
            form.trigger_formula_ac.update(cx, |ac, cx| ac.close(cx));
            form.trigger_formula_input.update(cx, |input, cx| {
                input.set_value(fixed, window, cx);
            });
            self.refresh_quick_add_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn toggle_edit_col_trigger_watch(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover {
            if let Some(pos) = form
                .trigger_watch_columns
                .iter()
                .position(|c| c == &col_name)
            {
                form.trigger_watch_columns.remove(pos);
            } else {
                form.trigger_watch_columns.push(col_name);
            }
            form.error = None;
            self.refresh_edit_col_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_trigger_on_create(
        &mut self,
        on_create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover {
            form.trigger_on_create = on_create;
            form.error = None;
            self.refresh_edit_col_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn apply_edit_col_trigger_preset(
        &mut self,
        expr: String,
        watch_cols: Vec<String>,
        trigger_on_create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover {
            for w in watch_cols {
                if w != form.col_name && !form.trigger_watch_columns.contains(&w) {
                    form.trigger_watch_columns.push(w);
                }
            }
            form.trigger_on_create = trigger_on_create;
            form.error = None;
            form.trigger_formula_ac.update(cx, |ac, cx| ac.close(cx));
            form.trigger_formula_input.update(cx, |input, cx| {
                input.set_value(expr, window, cx);
            });
            self.refresh_edit_col_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn toggle_edit_col_trigger_help(&mut self, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.show_trigger_help = !form.show_trigger_help;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn insert_edit_col_trigger_snippet(
        &mut self,
        snippet: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover {
            form.trigger_formula_ac.update(cx, |ac, cx| {
                ac.suppress_next_change();
                ac.close(cx);
            });
            form.trigger_formula_input.update(cx, |input, cx| {
                input.replace(snippet.to_string(), window, cx);
                input.focus(window, cx);
            });
            self.refresh_edit_col_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn fix_edit_col_trigger_column_ref(
        &mut self,
        root: &str,
        wrong: &str,
        correct: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover {
            let current = form.trigger_formula_input.read(cx).value().to_string();
            let fixed = crate::sheets::replace_trigger_column_ref(&current, root, wrong, correct);
            form.trigger_formula_ac.update(cx, |ac, cx| ac.close(cx));
            form.trigger_formula_input.update(cx, |input, cx| {
                input.set_value(fixed, window, cx);
            });
            self.refresh_edit_col_trigger_formula_preview(false, window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub(super) fn refresh_quick_add_trigger_formula_preview(
        &mut self,
        debounced: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (schema, sample_row_num, sample_row) = self.sample_physical_row_for_trigger_preview(cx);
        let locale = current_locale(cx);
        let Some(form) = &mut self.quick_add_col_popover else {
            return;
        };
        form.trigger_formula_preview_seq = form.trigger_formula_preview_seq.wrapping_add(1);
        let seq = form.trigger_formula_preview_seq;
        form.trigger_formula_preview_task = None;

        let raw_expr = form.trigger_formula_input.read(cx).value().trim().to_string();
        let mut known_cols = teabloom_core::trigger_addressable_column_names(&schema);
        let Some(req) = form.build_trigger_formula_preview_request(&sample_row, cx) else {
            form.trigger_formula_preview = None;
            form.trigger_preview_context = None;
            form.trigger_ref_issues.clear();
            return;
        };
        form.trigger_preview_context = Some(crate::sheets::format_trigger_preview_sample_context(
            &schema,
            sample_row_num,
            &sample_row,
            &form.trigger_watch_columns,
            &raw_expr,
            locale,
        ));
        if !known_cols.contains(&req.col_name) {
            known_cols.push(req.col_name.clone());
        }
        form.trigger_ref_issues =
            teabloom_core::diagnose_trigger_column_refs(&raw_expr, &known_cols);

        let DbBackend::Ready { core, .. } = &self.db else {
            return;
        };
        let core = core.clone();
        let table = self.active_table_name.clone();
        let sample_value = req.sample_value.clone();
        let delay = if debounced {
            std::time::Duration::from_millis(crate::sheets::TRIGGER_PREVIEW_DEBOUNCE_MS)
        } else {
            std::time::Duration::ZERO
        };

        let task = cx.spawn_in(window, async move |weak, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let rx_opt = weak
                .update(cx, |this, _cx| {
                    let form = this.quick_add_col_popover.as_ref()?;
                    if form.trigger_formula_preview_seq != seq {
                        return None;
                    }
                    let core_c = core.clone();
                    let table_c = table.clone();
                    let req_c = req.clone();
                    Some(
                        this.tokio
                            .spawn(async move { core_c.preview_trigger_formula(&table_c, &req_c).await }),
                    )
                })
                .ok()
                .flatten();
            let Some(rx) = rx_opt else {
                return;
            };
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                if let Some(form) = &mut this.quick_add_col_popover
                    && form.trigger_formula_preview_seq == seq
                {
                    form.trigger_formula_preview = match res {
                        Ok(Ok(outcome)) => Some(Ok(crate::sheets::format_trigger_preview_outcome(
                            &outcome,
                            &sample_value,
                            locale,
                        ))),
                        Ok(Err(err)) => Some(Err(err.to_string())),
                        Err(_) => None,
                    };
                    this.table_state.update(cx, |_, cx| cx.notify());
                    cx.notify();
                }
            });
        });
        if let Some(form) = &mut self.quick_add_col_popover {
            form.trigger_formula_preview_task = Some(task);
        }
    }

    pub(super) fn refresh_edit_col_trigger_formula_preview(
        &mut self,
        debounced: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (schema, sample_row_num, sample_row) = self.sample_physical_row_for_trigger_preview(cx);
        let locale = current_locale(cx);
        let Some(form) = &mut self.edit_col_popover else {
            return;
        };
        form.trigger_formula_preview_seq = form.trigger_formula_preview_seq.wrapping_add(1);
        let seq = form.trigger_formula_preview_seq;
        form.trigger_formula_preview_task = None;

        let raw_expr = form.trigger_formula_input.read(cx).value().trim().to_string();
        let known_cols = teabloom_core::trigger_addressable_column_names(&schema);
        let Some(req) = form.build_trigger_formula_preview_request(&sample_row, cx) else {
            form.trigger_formula_preview = None;
            form.trigger_preview_context = None;
            form.trigger_ref_issues.clear();
            return;
        };
        form.trigger_preview_context = Some(crate::sheets::format_trigger_preview_sample_context(
            &schema,
            sample_row_num,
            &sample_row,
            &form.trigger_watch_columns,
            &raw_expr,
            locale,
        ));
        form.trigger_ref_issues =
            teabloom_core::diagnose_trigger_column_refs(&raw_expr, &known_cols);

        let DbBackend::Ready { core, .. } = &self.db else {
            return;
        };
        let core = core.clone();
        let table = self.active_table_name.clone();
        let sample_value = req.sample_value.clone();
        let delay = if debounced {
            std::time::Duration::from_millis(crate::sheets::TRIGGER_PREVIEW_DEBOUNCE_MS)
        } else {
            std::time::Duration::ZERO
        };

        let task = cx.spawn_in(window, async move |weak, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let rx_opt = weak
                .update(cx, |this, _cx| {
                    let form = this.edit_col_popover.as_ref()?;
                    if form.trigger_formula_preview_seq != seq {
                        return None;
                    }
                    let core_c = core.clone();
                    let table_c = table.clone();
                    let req_c = req.clone();
                    Some(
                        this.tokio
                            .spawn(async move { core_c.preview_trigger_formula(&table_c, &req_c).await }),
                    )
                })
                .ok()
                .flatten();
            let Some(rx) = rx_opt else {
                return;
            };
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                if let Some(form) = &mut this.edit_col_popover
                    && form.trigger_formula_preview_seq == seq
                {
                    form.trigger_formula_preview = match res {
                        Ok(Ok(outcome)) => Some(Ok(crate::sheets::format_trigger_preview_outcome(
                            &outcome,
                            &sample_value,
                            locale,
                        ))),
                        Ok(Err(err)) => Some(Err(err.to_string())),
                        Err(_) => None,
                    };
                    this.table_state.update(cx, |_, cx| cx.notify());
                    cx.notify();
                }
            });
        });
        if let Some(form) = &mut self.edit_col_popover {
            form.trigger_formula_preview_task = Some(task);
        }
    }

    pub fn set_edit_col_ref_table(&mut self, table: String, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.ref_table = Some(table);
            form.error = None;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_stepper(&mut self, stepper: bool, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.stepper = stepper;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_markdown(&mut self, markdown: bool, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.markdown = markdown;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_confirm_delete(&mut self, confirm: bool, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.confirm_delete = confirm;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_tab(&mut self, tab: EditColumnTab, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.active_tab = tab;
            form.error = None;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn select_edit_col_choice(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.selected_choice_idx = Some(idx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn add_edit_col_choice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.add_choice_from_input(window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn remove_edit_col_choice(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover
            && !form.submitting
            && idx < form.choices.len()
        {
            form.choices.remove(idx);
            form.selected_choice_idx = if form.choices.is_empty() {
                None
            } else {
                Some(idx.min(form.choices.len() - 1))
            };
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn move_edit_col_choice_up(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover
            && !form.submitting
            && form.move_choice_up(idx)
        {
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn move_edit_col_choice_down(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover
            && !form.submitting
            && form.move_choice_down(idx)
        {
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_choice_bg(
        &mut self,
        idx: usize,
        bg: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover
            && let Some(opt) = form.choices.get_mut(idx)
        {
            opt.bg_color = bg.clone();
            if bg.is_some() {
                opt.color = bg;
            }
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_choice_text(
        &mut self,
        idx: usize,
        fg: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover
            && let Some(opt) = form.choices.get_mut(idx)
        {
            opt.text_color = fg;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_rule_op(&mut self, op: StyleConditionOp, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.draft_rule_op = op;
            form.error = None;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_rule_value(
        &mut self,
        val: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = &mut self.edit_col_popover {
            form.draft_rule_value_input
                .update(cx, |s, cx| s.set_value(&val, window, cx));
            form.error = None;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_rule_target(&mut self, target: StyleTarget, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.draft_rule_target = target;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_rule_bg(&mut self, bg: Option<String>, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.draft_rule_bg = bg;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_edit_col_rule_text(&mut self, fg: Option<String>, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.draft_rule_text = fg;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn toggle_edit_col_rule_bold(&mut self, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.draft_rule_bold = !form.draft_rule_bold;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn toggle_edit_col_rule_strike(&mut self, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.draft_rule_strike = !form.draft_rule_strike;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn add_edit_col_style_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.add_style_rule_from_draft(window, cx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn remove_edit_col_style_rule(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover
            && idx < form.style_rules.len()
        {
            form.style_rules.remove(idx);
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    /// Ensure `label` exists in `col_name`'s select choices (persisting to PG/Demo if new),
    /// and return the canonical option value string.
    pub fn ensure_select_option_exists(
        &mut self,
        col_name: &str,
        label: &str,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        const PALETTE: &[&str] = &["blue", "green", "amber", "purple", "red", "slate", "teal", "pink"];
        let trimmed = label.trim();
        if trimmed.is_empty() || !self.guard_writable(cx) {
            return None;
        }
        let existing_or_patch = {
            let table = self.table_state.read(cx);
            let col = table.delegate().snapshot.schema.column_by_name(col_name)?;
            if let Some(existing) = col
                .options
                .choices
                .iter()
                .find(|c| c.value.eq_ignore_ascii_case(trimmed))
            {
                return Some(existing.value.clone());
            }
            let mut next_opts = col.options.clone();
            let color = PALETTE[next_opts.choices.len() % PALETTE.len()];
            next_opts
                .choices
                .push(SelectOption::new(trimmed.to_string(), Some(color)));
            ColumnUpdatePatch {
                display_name: None,
                col_type: None,
                options: Some(next_opts),
                width_px: None,
            }
        };

        let target_table = self.active_table_name.clone();
        let col_name_owned = col_name.to_string();
        // Optimistic local schema update so UI reflects the new choice immediately.
        self.table_state.update(cx, |table, cx| {
            let _ = table
                .delegate_mut()
                .snapshot
                .update_column_local(&col_name_owned, &existing_or_patch);
            cx.notify();
        });
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let col_c = col_name_owned;
                let patch_c = existing_or_patch;
                drop(self.tokio.spawn(async move {
                    let _ = core.update_column(&table_c, &col_c, &patch_c).await;
                }));
                self.mirror_active_snapshot_to_cache(false, cx);
            }
        }
        Some(trimmed.to_string())
    }

    /// Create (if needed) a new select option on `col_name` and immediately select/toggle it on `row_id`.
    pub fn create_and_select_option(
        &mut self,
        row_id: RowId,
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
            if !current.iter().any(|s| s == &canonical) {
                current.push(canonical);
            }
            self.commit_cell_value_keeping_editor(
                row_id,
                col_name,
                CellValue::MultiSelect(current),
                true,
                window,
                cx,
            );
        } else {
            self.commit_cell_value(row_id, col_name, CellValue::Text(canonical), window, cx);
        }
    }

    pub fn open_quick_add_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        self.cancel_active_edit(window, cx);
        self.edit_col_popover = None;
        let default_ref = self
            .tables
            .iter()
            .find(|t| t.name != self.active_table_name)
            .or_else(|| self.tables.first())
            .map(|t| t.name.clone());
        let mut form = QuickAddColumnForm::new(default_ref, window, cx);
        let weak_table = self.table_state.downgrade();
        form.default_formula_ac.update(cx, |ac, _| {
            let wt = weak_table.clone();
            ac.set_columns_provider(move |cx| {
                wt.upgrade()
                    .map(|t| t.read(cx).delegate().snapshot.schema.columns.clone())
                    .unwrap_or_default()
            });
        });
        form.trigger_formula_ac.update(cx, |ac, _| {
            let wt = weak_table.clone();
            ac.set_columns_provider(move |cx| {
                wt.upgrade()
                    .map(|t| t.read(cx).delegate().snapshot.schema.columns.clone())
                    .unwrap_or_default()
            });
        });
        for input in [
            &form.display_name_input,
            &form.choices_input,
            &form.unit_input,
            &form.default_value_input,
            &form.default_formula_input,
            &form.trigger_formula_input,
        ] {
            let sub = cx.subscribe_in(input, window, |this, state, event, window, cx| {
                match event {
                    InputEvent::PressEnter { .. } => {
                        let is_composing =
                            state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        if !is_composing {
                            this.submit_quick_add_column(window, cx);
                        }
                    }
                    InputEvent::Change => {
                        let is_composing =
                            state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        if is_composing {
                            return;
                        }
                        if let Some(f) = &mut this.quick_add_col_popover {
                            f.error = None;
                        }
                        this.refresh_quick_add_default_formula_preview(window, cx);
                        this.refresh_quick_add_trigger_formula_preview(true, window, cx);
                        this.table_state.update(cx, |_, cx| cx.notify());
                        cx.notify();
                    }
                    _ => {}
                }
            });
            form._subscriptions.push(sub);
        }
        let input_to_focus = form.display_name_input.clone();
        self.quick_add_col_popover = Some(form);
        self.table_state.update(cx, |_, cx| cx.notify());
        window.defer(cx, move |window, cx| {
            input_to_focus.update(cx, |s, cx| s.focus(window, cx));
        });
        cx.notify();
    }

    pub fn open_edit_column(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_edit_column_tab(col_name, EditColumnTab::General, window, cx);
    }

    pub fn open_edit_column_tab(
        &mut self,
        col_name: String,
        initial_tab: EditColumnTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        self.cancel_active_edit(window, cx);
        self.quick_add_col_popover = None;
        let col_opt = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .column_by_name(&col_name)
            .cloned();
        let Some(col) = col_opt else {
            return;
        };
        let default_ref = self
            .tables
            .iter()
            .find(|t| t.name != self.active_table_name)
            .or_else(|| self.tables.first())
            .map(|t| t.name.clone());
        let mut form = EditColumnForm::from_schema(&col, default_ref, initial_tab, window, cx);
        let weak_table = self.table_state.downgrade();
        form.default_formula_ac.update(cx, |ac, _| {
            let wt = weak_table.clone();
            ac.set_columns_provider(move |cx| {
                wt.upgrade()
                    .map(|t| t.read(cx).delegate().snapshot.schema.columns.clone())
                    .unwrap_or_default()
            });
        });
        form.trigger_formula_ac.update(cx, |ac, _| {
            let wt = weak_table.clone();
            ac.set_columns_provider(move |cx| {
                wt.upgrade()
                    .map(|t| t.read(cx).delegate().snapshot.schema.columns.clone())
                    .unwrap_or_default()
            });
        });
        for input in [
            &form.display_name_input,
            &form.unit_input,
            &form.default_value_input,
            &form.default_formula_input,
            &form.trigger_formula_input,
        ] {
            let sub = cx.subscribe_in(input, window, |this, state, event, window, cx| {
                match event {
                    InputEvent::PressEnter { .. } => {
                        let is_composing =
                            state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        if !is_composing {
                            this.submit_edit_column(window, cx);
                        }
                    }
                    InputEvent::Change => {
                        let is_composing =
                            state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                        if is_composing {
                            return;
                        }
                        if let Some(f) = &mut this.edit_col_popover {
                            f.error = None;
                        }
                        this.refresh_edit_col_default_formula_preview(window, cx);
                        this.refresh_edit_col_trigger_formula_preview(true, window, cx);
                        this.table_state.update(cx, |_, cx| cx.notify());
                        cx.notify();
                    }
                    _ => {}
                }
            });
            form._subscriptions.push(sub);
        }
        let sub_choice = cx.subscribe_in(
            &form.new_choice_input,
            window,
            |this, state, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let is_composing =
                        state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                    if !is_composing {
                        this.add_edit_col_choice(window, cx);
                    }
                }
            },
        );
        form._subscriptions.push(sub_choice);
        let sub_rule = cx.subscribe_in(
            &form.draft_rule_value_input,
            window,
            |this, state, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let is_composing =
                        state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                    if !is_composing {
                        this.add_edit_col_style_rule(window, cx);
                    }
                }
            },
        );
        form._subscriptions.push(sub_rule);
        // Ensure PopoverState records the grid as previous_focus_handle before
        // syncing open(true) and moving focus into display_name_input via track_focus.
        let table_handle = self.table_state.read(cx).focus_handle(cx);
        window.focus(&table_handle, cx);
        self.edit_col_popover = Some(form);
        self.refresh_edit_col_default_formula_preview(window, cx);
        self.refresh_edit_col_trigger_formula_preview(false, window, cx);
        self.table_state.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    pub fn drop_column_from_grid(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        self.open_edit_column(col_name, window, cx);
        if let Some(form) = &mut self.edit_col_popover {
            form.confirm_delete = true;
        }
        self.table_state.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    pub fn close_sheet(&mut self, cx: &mut Context<Self>) {
        self.active_sheet = None;
        cx.notify();
    }

    pub(super) fn submit_create_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let built = match &self.active_sheet {
            Some(ActiveSheet::CreateTable(form)) => form.build_table_def(cx),
            _ => return,
        };
        let def: NewTableDef = match built {
            Ok(d) => d,
            Err(msg) => {
                if let Some(ActiveSheet::CreateTable(form)) = &mut self.active_sheet {
                    form.error = Some(msg);
                }
                cx.notify();
                return;
            }
        };

        if self.tables.iter().any(|t| t.name == def.name) {
            if let Some(ActiveSheet::CreateTable(form)) = &mut self.active_sheet {
                form.error = Some(format!("Table `{}` already exists.", def.name));
            }
            cx.notify();
            return;
        }

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                if let Some(ActiveSheet::CreateTable(form)) = &mut self.active_sheet {
                    form.error = None;
                    form.submitting = true;
                }
                cx.notify();

                let core = core.clone();
                let new_name = def.name.clone();
                let rx = self.tokio.spawn(async move {
                    let schema = core.create_table(&def).await?;
                    let tables = core.list_tables().await?;
                    Ok::<_, CoreError>((schema, tables))
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        match res {
                            Ok(Ok((_schema, tables))) => {
                                this.tables = tables;
                                this.active_sheet = None;
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: current_locale(cx).banner_table_created(&new_name),
                                });
                                this.select_table(new_name, window, cx);
                            }
                            Ok(Err(err)) => {
                                if let Some(ActiveSheet::CreateTable(form)) = &mut this.active_sheet
                                {
                                    form.submitting = false;
                                    form.error = Some(err.to_string());
                                }
                            }
                            Err(_) => {
                                if let Some(ActiveSheet::CreateTable(form)) = &mut this.active_sheet
                                {
                                    form.submitting = false;
                                    form.error = Some("Background worker stopped.".to_string());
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

    pub(super) fn submit_rename_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let (table_name, display_name, tree_enabled) = match &self.active_sheet {
            Some(ActiveSheet::RenameTable(form)) => (
                form.table_name.clone(),
                form.display_name_input.read(cx).value().trim().to_string(),
                form.tree_enabled,
            ),
            _ => return,
        };
        if display_name.is_empty() {
            if let Some(ActiveSheet::RenameTable(form)) = &mut self.active_sheet {
                form.error = Some("Table name cannot be empty.".to_string());
            }
            cx.notify();
            return;
        }

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                if let Some(ActiveSheet::RenameTable(form)) = &mut self.active_sheet {
                    form.submitting = true;
                    form.error = None;
                }
                cx.notify();

                let core = core.clone();
                let target = table_name.clone();
                let dn_c = display_name.clone();
                let is_active = self.active_table_name == table_name;
                let preserved = self.capture_view_state(cx);
                let clean_refs = self.clean_cached_ref_snapshots(&table_name);
                let load_seq = self.table_load_seq;

                let rx = self.tokio.spawn(async move {
                    core.update_table_meta(&target, &dn_c, tree_enabled).await?;
                    let tables = core.list_tables().await?;
                    let loaded = if is_active {
                        Some(
                            core.load_evaluated_snapshot_with_cache(&target, &clean_refs)
                                .await?,
                        )
                    } else {
                        None
                    };
                    Ok::<_, CoreError>((tables, loaded))
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok((tables, loaded))) => {
                                this.tables = tables;
                                if let Some(loaded) = loaded {
                                    this.record_loaded_into_cache(&loaded, true, cx);
                                    if this.table_load_seq == load_seq
                                        && this.active_table_name == table_name
                                    {
                                        this.apply_loaded_snapshot(
                                            loaded.snapshot,
                                            loaded.ref_index,
                                            loaded.ref_schemas,
                                            Some(preserved),
                                            cx,
                                        );
                                    }
                                } else if let Some(entry) = this.table_cache.get_mut(&table_name) {
                                    entry.dirty = true;
                                }
                                this.active_sheet = None;
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("Updated table `{display_name}`."),
                                });
                            }
                            Ok(Err(err)) => {
                                if let Some(ActiveSheet::RenameTable(form)) = &mut this.active_sheet
                                {
                                    form.submitting = false;
                                    form.error = Some(err.to_string());
                                }
                            }
                            Err(_) => {
                                if let Some(ActiveSheet::RenameTable(form)) = &mut this.active_sheet
                                {
                                    form.submitting = false;
                                    form.error = Some("Background worker stopped.".to_string());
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

    pub fn submit_quick_add_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let built = match &self.quick_add_col_popover {
            Some(form) => {
                if form.submitting {
                    return;
                }
                form.build_column_def(cx)
            }
            None => return,
        };
        let mut def: NewColumnDef = match built {
            Ok(d) => d,
            Err(msg) => {
                if let Some(form) = &mut self.quick_add_col_popover {
                    form.error = Some(msg);
                }
                self.table_state.update(cx, |_, cx| cx.notify());
                cx.notify();
                return;
            }
        };

        // Auto-deduplicate internal SQL identifier so users can freely add columns
        // whose display name slugs to an existing (possibly renamed) column's SQL name.
        {
            let schema = &self.table_state.read(cx).delegate().snapshot.schema;
            def.name = deduplicate_column_name(&def.name, |candidate| {
                schema.column_by_name(candidate).is_some()
            });
        }

        let active_table = self.active_table_name.clone();
        let preserved = self.capture_view_state(cx);
        let clean_refs = self.clean_cached_ref_snapshots(&active_table);

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                if let Some(form) = &mut self.quick_add_col_popover {
                    form.error = None;
                    form.submitting = true;
                }
                self.table_state.update(cx, |_, cx| cx.notify());
                cx.notify();

                let core = core.clone();
                let target = active_table.clone();
                let load_seq = self.table_load_seq;
                let rx = self.tokio.spawn(async move {
                    core.add_column(&active_table, &def).await?;
                    core.load_evaluated_snapshot_with_cache(&active_table, &clean_refs)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        match res {
                            Ok(Ok(loaded)) => {
                                this.record_loaded_into_cache(&loaded, false, cx);
                                let was_open = this.quick_add_col_popover.take().is_some();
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
                                } else {
                                    this.table_state.update(cx, |_, cx| cx.notify());
                                }
                                if was_open {
                                    let handle = this.table_state.read(cx).focus_handle(cx);
                                    window.focus(&handle, cx);
                                }
                            }
                            Ok(Err(err)) => {
                                if let Some(form) = &mut this.quick_add_col_popover {
                                    form.submitting = false;
                                    form.error = Some(err.to_string());
                                }
                                this.table_state.update(cx, |_, cx| cx.notify());
                            }
                            Err(_) => {
                                if let Some(form) = &mut this.quick_add_col_popover {
                                    form.submitting = false;
                                    form.error = Some("Background worker stopped.".to_string());
                                }
                                this.table_state.update(cx, |_, cx| cx.notify());
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    pub fn submit_edit_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let (col_name, type_changed, built) = match &self.edit_col_popover {
            Some(form) => {
                if form.submitting {
                    return;
                }
                (
                    form.col_name.clone(),
                    form.col_type != form.original_type,
                    form.build_patch(cx),
                )
            }
            None => return,
        };
        let patch = match built {
            Ok(p) => p,
            Err(msg) => {
                if let Some(form) = &mut self.edit_col_popover {
                    form.error = Some(msg);
                }
                self.table_state.update(cx, |_, cx| cx.notify());
                cx.notify();
                return;
            }
        };

        let active_table = self.active_table_name.clone();
        let preserved = self.capture_view_state(cx);
        let clean_refs = self.clean_cached_ref_snapshots(&active_table);

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                if let Some(form) = &mut self.edit_col_popover {
                    form.submitting = true;
                    form.error = None;
                }
                self.table_state.update(cx, |_, cx| cx.notify());
                cx.notify();

                let core = core.clone();
                let col_c = col_name.clone();
                let target = active_table.clone();
                let load_seq = self.table_load_seq;
                let rx = self.tokio.spawn(async move {
                    let updated = core.update_column(&active_table, &col_c, &patch).await?;
                    let loaded = core
                        .load_evaluated_snapshot_with_cache(&active_table, &clean_refs)
                        .await?;
                    Ok::<_, CoreError>((updated, loaded))
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        match res {
                            Ok(Ok((_updated, loaded))) => {
                                this.record_loaded_into_cache(&loaded, false, cx);
                                if type_changed {
                                    this.undo.clear_table(&target);
                                }
                                let was_open = this.edit_col_popover.take().is_some();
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
                                } else {
                                    this.table_state.update(cx, |_, cx| cx.notify());
                                }
                                if was_open {
                                    let handle = this.table_state.read(cx).focus_handle(cx);
                                    window.focus(&handle, cx);
                                }
                            }
                            Ok(Err(err)) => {
                                if let Some(form) = &mut this.edit_col_popover {
                                    form.submitting = false;
                                    form.error = Some(err.to_string());
                                }
                                this.table_state.update(cx, |_, cx| cx.notify());
                            }
                            Err(_) => {
                                if let Some(form) = &mut this.edit_col_popover {
                                    form.submitting = false;
                                    form.error = Some("Background worker stopped.".to_string());
                                }
                                this.table_state.update(cx, |_, cx| cx.notify());
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    fn format_drop_column_error(col_name: &str, err: &CoreError, cx: &App) -> String {
        let locale = current_locale(cx);
        match err {
            CoreError::ConstraintViolation(msg)
                if msg.contains("last remaining column") =>
            {
                locale.err_drop_last_column(col_name)
            }
            _ => locale.err_drop_column_failed(col_name, &err.to_string()),
        }
    }

    fn surface_drop_column_error(&mut self, message: String, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.submitting = false;
            form.confirm_delete = false;
            form.error = Some(message.clone());
        }
        self.banner = Some(BannerMessage {
            kind: BannerKind::Error,
            text: message,
        });
        self.table_state.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    pub fn drop_column(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), CoreError> {
        let locale = current_locale(cx);
        if !self.guard_writable(cx) {
            let msg = locale.err_drop_column_read_only().to_string();
            self.surface_drop_column_error(msg, cx);
            return Err(CoreError::ConstraintViolation(
                "Read-only mode while connecting to PostgreSQL".to_string(),
            ));
        }

        let active_table = self.active_table_name.clone();
        let mut preserved = self.capture_view_state(cx);
        preserved.prune_dropped_column(&col_name);
        let clean_refs = self.clean_cached_ref_snapshots(&active_table);

        match &mut self.db {
            DbBackend::Connecting { .. } => {
                let msg = locale.err_drop_column_read_only().to_string();
                self.surface_drop_column_error(msg, cx);
                Err(CoreError::ConstraintViolation(
                    "Read-only mode while connecting to PostgreSQL".to_string(),
                ))
            }
            DbBackend::Ready { core, .. } => {
                if let Some(form) = &mut self.edit_col_popover {
                    form.submitting = true;
                    form.error = None;
                }
                self.table_state.update(cx, |_, cx| cx.notify());
                cx.notify();
                let core = core.clone();
                let col_c = col_name.clone();
                let target = active_table.clone();
                let load_seq = self.table_load_seq;
                let rx = self.tokio.spawn(async move {
                    core.drop_column(&active_table, &col_c).await?;
                    core.load_evaluated_snapshot_with_cache(&active_table, &clean_refs)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        match res {
                            Ok(Ok(loaded)) => {
                                this.record_loaded_into_cache(&loaded, false, cx);
                                this.undo.clear_table(&target);
                                if let Some(views) = this.views_by_table.get_mut(&target) {
                                    for v in views.iter_mut() {
                                        v.config.prune_dropped_column(&col_name);
                                    }
                                }
                                if this
                                    .filter_panel
                                    .as_ref()
                                    .is_some_and(|p| p.table_name == target)
                                {
                                    this.filter_panel = None;
                                }
                                let was_open = this.edit_col_popover.take().is_some();
                                if this.table_load_seq == load_seq
                                    && this.active_table_name == target
                                {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().prune_dropped_column(&col_name);
                                    });
                                    this.apply_loaded_snapshot(
                                        loaded.snapshot,
                                        loaded.ref_index,
                                        loaded.ref_schemas,
                                        Some(preserved),
                                        cx,
                                    );
                                } else {
                                    this.table_state.update(cx, |_, cx| cx.notify());
                                }
                                if was_open {
                                    let handle = this.table_state.read(cx).focus_handle(cx);
                                    window.focus(&handle, cx);
                                }
                            }
                            Ok(Err(err)) => {
                                let msg = Self::format_drop_column_error(&col_name, &err, cx);
                                this.surface_drop_column_error(msg, cx);
                            }
                            Err(_) => {
                                let msg = current_locale(cx).err_worker_stopped().to_string();
                                this.surface_drop_column_error(msg, cx);
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
                Ok(())
            }
        }
    }

    pub(super) fn request_drop_table(&mut self, table_name: String, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        self.active_sheet = None;
        self.banner = Some(BannerMessage {
            kind: BannerKind::ConfirmDeleteTable {
                table_name: table_name.clone(),
            },
            text: format!(
                "Permanently delete table `{table_name}` and all its rows? This cannot be undone."
            ),
        });
        cx.notify();
    }

    pub(super) fn confirm_drop_table(
        &mut self,
        table_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::Ready { core, .. } => {
                let core = core.clone();
                let name_c = table_name.clone();
                let rx = self.tokio.spawn(async move {
                    core.drop_table(&name_c).await?;
                    let tables = core.list_tables().await?;
                    Ok::<_, CoreError>(tables)
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        match res {
                            Ok(Ok(tables)) => {
                                this.tables = tables;
                                this.undo.clear_table(&table_name);
                                this.views_by_table.remove(&table_name);
                                this.active_view_id_by_table.remove(&table_name);
                                this.prune_removed_tables_from_cache();
                                this.schedule_disk_flush(None, true, cx);
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: current_locale(cx).banner_table_deleted(&table_name),
                                });
                                match resolve_post_drop_table_action(
                                    &this.tables,
                                    &this.active_table_name,
                                    &table_name,
                                ) {
                                    PostDropTableAction::EnterEmptyState => {
                                        this.apply_empty_tables_state(cx);
                                    }
                                    PostDropTableAction::SelectTable(next) => {
                                        this.select_table(next, window, cx);
                                    }
                                    PostDropTableAction::KeepActive => {}
                                }
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to delete table `{table_name}`: {err}"),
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
