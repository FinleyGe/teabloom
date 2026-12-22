#[cfg(not(target_family = "wasm"))]
use std::path::PathBuf;

#[cfg(not(target_family = "wasm"))]
use gpui_kit::PathPromptOptions;
use gpui_kit::{Context, Window};
use teabloom_core::{
    DataFileFormat, ExportOptions, ImportColumnTarget, ImportErrorKind, ImportRowError,
    MAX_IMPORT_BYTES, auto_map_columns, export_snapshot_to_bytes,
    parse_import_bytes, validate_and_plan_import,
};

use crate::i18n::current_locale;
use crate::sheets::{ActiveSheet, ExportTableForm, ImportTableForm};
use crate::undo::UndoEntry;

use super::{BannerKind, BannerMessage, DbBackend, WorkspaceView};

#[cfg(not(target_family = "wasm"))]
fn default_dialog_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        let home_path = PathBuf::from(home);
        let downloads = home_path.join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
        if home_path.is_dir() {
            return home_path;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

impl WorkspaceView {
    // -----------------------------------------------------------------------
    // Export CSV / JSON
    // -----------------------------------------------------------------------

    /// Open the export configuration sheet. Allowed even in offline read-only cache mode.
    pub fn open_export_sheet(&mut self, cx: &mut Context<Self>) {
        if self.active_table_name.is_empty() || self.loading_phase.is_blocking_grid() {
            return;
        }
        let (table_name, tree_enabled) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            (snap.schema.name.clone(), snap.schema.tree_enabled)
        };
        if table_name.is_empty() {
            return;
        }
        self.active_sheet = Some(ActiveSheet::ExportTable(ExportTableForm::new(
            table_name,
            tree_enabled,
        )));
        cx.notify();
    }

    pub fn submit_export_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(
            &self.active_sheet,
            Some(ActiveSheet::ExportTable(f)) if f.table_name != self.active_table_name
        ) {
            self.active_sheet = None;
            cx.notify();
            return;
        }
        let Some(ActiveSheet::ExportTable(form)) = &mut self.active_sheet else {
            return;
        };
        if form.submitting {
            return;
        }

        let format = form.format;
        let scope = form.scope;
        let include_formulas = form.include_formulas;
        let include_hierarchy = form.include_hierarchy;
        let exclude_hidden_columns = form.exclude_hidden_columns;
        let table_name = form.table_name.clone();
        form.error = None;

        let (snapshot, visible_columns) = {
            let delegate = self.table_state.read(cx).delegate();
            if delegate.snapshot.schema.name != table_name {
                self.active_sheet = None;
                cx.notify();
                return;
            }
            (delegate.snapshot.clone(), delegate.visible_column_names())
        };

        let suggested_name = format!("{table_name}.{}", format.extension());
        let options = ExportOptions {
            format,
            scope,
            include_formulas,
            include_hierarchy,
            exclude_hidden_columns,
            visible_columns,
            utf8_bom: matches!(format, DataFileFormat::Csv),
        };

        #[cfg(target_family = "wasm")]
        {
            let _ = window;
            let locale = current_locale(cx);
            let mime = match format {
                DataFileFormat::Csv => "text/csv;charset=utf-8",
                DataFileFormat::Json => "application/json;charset=utf-8",
            };
            match export_snapshot_to_bytes(&snapshot, &options)
                .map_err(|e| e.to_string())
                .and_then(|output| {
                    crate::web_platform::trigger_browser_download(
                        &suggested_name,
                        mime,
                        &output.bytes,
                    )?;
                    Ok(output.row_count)
                }) {
                Ok(row_count) => {
                    if matches!(
                        &self.active_sheet,
                        Some(ActiveSheet::ExportTable(f)) if f.table_name == table_name
                    ) {
                        self.active_sheet = None;
                    }
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::Info,
                        text: locale.banner_exported_rows(row_count, &suggested_name),
                    });
                }
                Err(err) => {
                    if let Some(ActiveSheet::ExportTable(f)) = &mut self.active_sheet
                        && f.table_name == table_name
                    {
                        f.error = Some(locale.banner_export_failed(&err));
                    } else {
                        self.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: locale.banner_export_failed(&err),
                        });
                    }
                }
            }
            cx.notify();
            return;
        }

        #[cfg(not(target_family = "wasm"))]
        {
            let initial_dir = default_dialog_dir();
            let path_rx = cx.prompt_for_new_path(&initial_dir, Some(&suggested_name));

            cx.spawn_in(window, async move |weak, cx| {
                let chosen = match path_rx.await {
                    Ok(Ok(Some(path))) => path,
                    Ok(Ok(None)) => return, // user cancelled save dialog
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        let _ = weak.update(cx, |this, cx| {
                            let locale = current_locale(cx);
                            if let Some(ActiveSheet::ExportTable(f)) = &mut this.active_sheet
                                && f.table_name == table_name
                            {
                                f.error = Some(locale.banner_export_failed(&msg));
                            }
                            cx.notify();
                        });
                        return;
                    }
                    Err(_) => return,
                };

                let tokio = match weak.update(cx, |this, cx| {
                    if let Some(ActiveSheet::ExportTable(f)) = &mut this.active_sheet
                        && f.table_name == table_name
                    {
                        f.submitting = true;
                        f.error = None;
                    }
                    cx.notify();
                    this.tokio.clone()
                }) {
                    Ok(t) => t,
                    Err(_) => return,
                };

                let file_label = chosen
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| chosen.display().to_string());

                let write_rx = tokio.spawn(async move {
                    tokio::task::spawn_blocking(move || -> Result<usize, String> {
                        let output = export_snapshot_to_bytes(&snapshot, &options)
                            .map_err(|e| e.to_string())?;
                        std::fs::write(&chosen, &output.bytes).map_err(|e| e.to_string())?;
                        Ok(output.row_count)
                    })
                    .await
                    .map_err(|e| e.to_string())?
                });

                let result = write_rx.await;
                let _ = weak.update(cx, |this, cx| {
                    let locale = current_locale(cx);
                    match result {
                        Ok(Ok(row_count)) => {
                            if matches!(
                                &this.active_sheet,
                                Some(ActiveSheet::ExportTable(f)) if f.table_name == table_name
                            ) {
                                this.active_sheet = None;
                            }
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Info,
                                text: locale.banner_exported_rows(row_count, &file_label),
                            });
                        }
                        Ok(Err(err)) => {
                            if let Some(ActiveSheet::ExportTable(f)) = &mut this.active_sheet
                                && f.table_name == table_name
                            {
                                f.submitting = false;
                                f.error = Some(locale.banner_export_failed(&err));
                            } else {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: locale.banner_export_failed(&err),
                                });
                            }
                        }
                        Err(_) => {
                            if let Some(ActiveSheet::ExportTable(f)) = &mut this.active_sheet
                                && f.table_name == table_name
                            {
                                f.submitting = false;
                            }
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    // -----------------------------------------------------------------------
    // Import CSV / JSON
    // -----------------------------------------------------------------------

    /// Launch the native file picker and parse the selected CSV/JSON file off the GPUI thread.
    pub fn trigger_import_file_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx)
            || self.active_table_name.is_empty()
            || self.loading_phase.is_blocking_grid()
        {
            return;
        }
        let target_table = self.active_table_name.clone();

        #[cfg(target_family = "wasm")]
        {
            let pick_rx = crate::web_platform::pick_browser_file(".csv,.json", false);
            cx.spawn_in(window, async move |weak, cx| {
                let picked = match pick_rx.await {
                    Ok(Ok(mut files)) if !files.is_empty() => files.remove(0),
                    Ok(Ok(_)) => return, // user cancelled
                    Ok(Err(msg)) => {
                        let _ = weak.update(cx, |this, cx| {
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Error,
                                text: current_locale(cx).banner_import_failed(&msg),
                            });
                            cx.notify();
                        });
                        return;
                    }
                    Err(_) => return,
                };
                let Some(format) = DataFileFormat::from_path(std::path::Path::new(&picked.name))
                else {
                    let _ = weak.update(cx, |this, cx| {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Warning,
                            text: current_locale(cx)
                                .import_unsupported_extension()
                                .to_string(),
                        });
                        cx.notify();
                    });
                    return;
                };
                let parsed_res = if picked.bytes.len() > MAX_IMPORT_BYTES {
                    Err(ImportRowError {
                        kind: ImportErrorKind::FileTooLarge,
                        source_line: None,
                        column: None,
                        raw_value: Some(format!("{} bytes", picked.bytes.len())),
                        expected: Some(format!("<= {MAX_IMPORT_BYTES} bytes")),
                        message: format!(
                            "file size ({} bytes) exceeds 10 MiB limit",
                            picked.bytes.len()
                        ),
                    })
                } else {
                    parse_import_bytes(&picked.bytes, format)
                };
                let file_name = picked.name;
                let _ = weak.update(cx, |this, cx| {
                    let locale = current_locale(cx);
                    match parsed_res {
                        Ok(parsed) => {
                            if this.active_table_name != target_table {
                                return;
                            }
                            let schema =
                                this.table_state.read(cx).delegate().snapshot.schema.clone();
                            let default_restore = schema.tree_enabled
                                && parsed
                                    .headers
                                    .iter()
                                    .any(|h| h.trim().eq_ignore_ascii_case("id"))
                                && parsed
                                    .headers
                                    .iter()
                                    .any(|h| h.trim().eq_ignore_ascii_case("parent_id"));
                            let mapping =
                                auto_map_columns(&schema, &parsed.headers, default_restore);
                            let report = validate_and_plan_import(&schema, &parsed, &mapping);
                            this.active_sheet = Some(ActiveSheet::ImportTable(ImportTableForm {
                                table_name: target_table,
                                file_name,
                                parsed,
                                mapping,
                                report,
                                submitting: false,
                                error: None,
                            }));
                        }
                        Err(import_err) => {
                            let formatted = locale.format_import_error(&import_err);
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Error,
                                text: locale.banner_import_failed(&formatted),
                            });
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }

        #[cfg(not(target_family = "wasm"))]
        {
            let locale = current_locale(cx);
            let path_rx = cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some(locale.import_picker_prompt().into()),
            });

            cx.spawn_in(window, async move |weak, cx| {
                let chosen = match path_rx.await {
                    Ok(Ok(Some(mut paths))) if !paths.is_empty() => paths.remove(0),
                    Ok(Ok(_)) => return, // user cancelled
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        let _ = weak.update(cx, |this, cx| {
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Error,
                                text: current_locale(cx).banner_import_failed(&msg),
                            });
                            cx.notify();
                        });
                        return;
                    }
                    Err(_) => return,
                };

                let Some(format) = DataFileFormat::from_path(&chosen) else {
                    let _ = weak.update(cx, |this, cx| {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Warning,
                            text: current_locale(cx)
                                .import_unsupported_extension()
                                .to_string(),
                        });
                        cx.notify();
                    });
                    return;
                };

                let file_name = chosen
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| chosen.display().to_string());

                let tokio = match weak.update(cx, |this, _| this.tokio.clone()) {
                    Ok(t) => t,
                    Err(_) => return,
                };

                let parse_rx = tokio.spawn(async move {
                    tokio::task::spawn_blocking(
                        move || -> Result<teabloom_core::ParsedImportTable, ImportRowError> {
                            let meta = std::fs::metadata(&chosen).map_err(|e| ImportRowError {
                                kind: ImportErrorKind::ParseSyntax,
                                source_line: None,
                                column: None,
                                raw_value: None,
                                expected: None,
                                message: e.to_string(),
                            })?;
                            if meta.len() > MAX_IMPORT_BYTES as u64 {
                                return Err(ImportRowError {
                                    kind: ImportErrorKind::FileTooLarge,
                                    source_line: None,
                                    column: None,
                                    raw_value: Some(format!("{} bytes", meta.len())),
                                    expected: Some(format!("<= {MAX_IMPORT_BYTES} bytes")),
                                    message: format!(
                                        "file size ({} bytes) exceeds 10 MiB limit",
                                        meta.len()
                                    ),
                                });
                            }
                            let bytes = std::fs::read(&chosen).map_err(|e| ImportRowError {
                                kind: ImportErrorKind::ParseSyntax,
                                source_line: None,
                                column: None,
                                raw_value: None,
                                expected: None,
                                message: e.to_string(),
                            })?;
                            parse_import_bytes(&bytes, format)
                        },
                    )
                    .await
                    .map_err(|e| ImportRowError {
                        kind: ImportErrorKind::ParseSyntax,
                        source_line: None,
                        column: None,
                        raw_value: None,
                        expected: None,
                        message: e.to_string(),
                    })?
                });

                let parsed_res = parse_rx.await;
                let _ = weak.update(cx, |this, cx| {
                    let locale = current_locale(cx);
                    match parsed_res {
                        Ok(Ok(parsed)) => {
                            if this.active_table_name != target_table {
                                return;
                            }
                            let schema =
                                this.table_state.read(cx).delegate().snapshot.schema.clone();
                            let default_restore = schema.tree_enabled
                                && parsed
                                    .headers
                                    .iter()
                                    .any(|h| h.trim().eq_ignore_ascii_case("id"))
                                && parsed
                                    .headers
                                    .iter()
                                    .any(|h| h.trim().eq_ignore_ascii_case("parent_id"));
                            let mapping =
                                auto_map_columns(&schema, &parsed.headers, default_restore);
                            let report = validate_and_plan_import(&schema, &parsed, &mapping);
                            this.active_sheet = Some(ActiveSheet::ImportTable(ImportTableForm {
                                table_name: target_table,
                                file_name,
                                parsed,
                                mapping,
                                report,
                                submitting: false,
                                error: None,
                            }));
                        }
                        Ok(Err(import_err)) => {
                            let formatted = locale.format_import_error(&import_err);
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Error,
                                text: locale.banner_import_failed(&formatted),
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

    pub fn set_import_restore_hierarchy(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if matches!(
            &self.active_sheet,
            Some(ActiveSheet::ImportTable(f)) if f.table_name != self.active_table_name
        ) {
            self.active_sheet = None;
            cx.notify();
            return;
        }
        let schema = self.table_state.read(cx).delegate().snapshot.schema.clone();
        if let Some(ActiveSheet::ImportTable(form)) = &mut self.active_sheet {
            if schema.name != form.table_name {
                self.active_sheet = None;
                cx.notify();
                return;
            }
            let effective = schema.tree_enabled && enabled;
            form.mapping.restore_hierarchy = effective;
            if effective {
                let has_id = form
                    .mapping
                    .mappings
                    .iter()
                    .any(|m| m.target == ImportColumnTarget::SourceId);
                let has_parent = form
                    .mapping
                    .mappings
                    .iter()
                    .any(|m| m.target == ImportColumnTarget::SourceParentId);
                if !has_id
                    && let Some(m) = form.mapping.mappings.iter_mut().find(|m| {
                        m.target == ImportColumnTarget::Ignore
                            && m.source_header.trim().eq_ignore_ascii_case("id")
                    })
                {
                    m.target = ImportColumnTarget::SourceId;
                }
                if !has_parent
                    && let Some(m) = form.mapping.mappings.iter_mut().find(|m| {
                        m.target == ImportColumnTarget::Ignore
                            && m.source_header.trim().eq_ignore_ascii_case("parent_id")
                    })
                {
                    m.target = ImportColumnTarget::SourceParentId;
                }
            } else {
                for m in &mut form.mapping.mappings {
                    if matches!(
                        m.target,
                        ImportColumnTarget::SourceId | ImportColumnTarget::SourceParentId
                    ) {
                        m.target = ImportColumnTarget::Ignore;
                    }
                }
            }
            form.error = None;
            form.report = validate_and_plan_import(&schema, &form.parsed, &form.mapping);
            cx.notify();
        }
    }

    pub fn set_import_column_target(
        &mut self,
        source_index: usize,
        target: ImportColumnTarget,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            &self.active_sheet,
            Some(ActiveSheet::ImportTable(f)) if f.table_name != self.active_table_name
        ) {
            self.active_sheet = None;
            cx.notify();
            return;
        }
        let schema = self.table_state.read(cx).delegate().snapshot.schema.clone();
        if let Some(ActiveSheet::ImportTable(form)) = &mut self.active_sheet {
            if schema.name != form.table_name {
                self.active_sheet = None;
                cx.notify();
                return;
            }
            if let Some(entry) = form
                .mapping
                .mappings
                .iter_mut()
                .find(|m| m.source_index == source_index)
            {
                entry.target = target;
                form.error = None;
                form.report = validate_and_plan_import(&schema, &form.parsed, &form.mapping);
                cx.notify();
            }
        }
    }

    pub fn submit_import_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        if matches!(
            &self.active_sheet,
            Some(ActiveSheet::ImportTable(f)) if f.table_name != self.active_table_name
        ) {
            self.active_sheet = None;
            cx.notify();
            return;
        }
        let active_schema_name = self.table_state.read(cx).delegate().snapshot.schema.name.clone();
        let (target_table, format, plan) = match &mut self.active_sheet {
            Some(ActiveSheet::ImportTable(form)) => {
                if form.table_name != active_schema_name {
                    self.active_sheet = None;
                    cx.notify();
                    return;
                }
                if form.submitting {
                    return;
                }
                let Some(plan) = form.report.plan.clone() else {
                    return;
                };
                form.submitting = true;
                form.error = None;
                (form.table_name.clone(), form.parsed.format, plan)
            }
            _ => return,
        };
        cx.notify();

        match &mut self.db {
            DbBackend::Connecting { .. } => {
                if let Some(ActiveSheet::ImportTable(form)) = &mut self.active_sheet {
                    form.submitting = false;
                }
                cx.notify();
            }
            DbBackend::Ready { core, .. } => {
                let core = core.clone();
                let table_c = target_table.clone();
                let rx = self
                    .tokio
                    .spawn(async move { core.import_rows(&table_c, &plan, format).await });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        let locale = current_locale(cx);
                        match res {
                            Ok(Ok(committed)) => {
                                let count = committed.inserted_count;
                                let first_id = committed.inserted_rows.first().map(|r| r.id);
                                if let Some(sum) =
                                    this.tables.iter_mut().find(|t| t.name == target_table)
                                {
                                    sum.row_count += count as i64;
                                }
                                this.undo.record(
                                    &target_table,
                                    UndoEntry::BatchRowsCreated {
                                        rows: committed.inserted_rows.clone(),
                                        is_import: true,
                                    },
                                );
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let delegate = table.delegate_mut();
                                        let snap = &mut delegate.snapshot;
                                        for row in &committed.inserted_rows {
                                            if let Some(pid) = row.parent_id {
                                                snap.tree.expanded.insert(pid);
                                            }
                                            snap.rows.insert(row.id, row.clone());
                                        }
                                        snap.rebuild_index();
                                        if snap.schema.has_formula_columns()
                                            && let Err(err) = this
                                                .formula
                                                .evaluate_snapshot(snap, &delegate.ref_index)
                                        {
                                            tracing::warn!(
                                                "Formula eval after import failed: {err}"
                                            );
                                        }
                                        table.refresh(cx);
                                    });
                                    this.selection.update(cx, |ch, cx| {
                                        if let Some(rid) = first_id {
                                            ch.set_selection(target_table.clone(), Some(rid), cx);
                                        }
                                        ch.notify_data_updated(cx);
                                    });
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                if matches!(
                                    &this.active_sheet,
                                    Some(ActiveSheet::ImportTable(form)) if form.table_name == target_table
                                ) {
                                    this.active_sheet = None;
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: locale.banner_imported_rows(count),
                                });
                            }
                            Ok(Err(err)) => {
                                let err_str = err.to_string();
                                if let Some(ActiveSheet::ImportTable(form)) = &mut this.active_sheet
                                    && form.table_name == target_table
                                {
                                    form.submitting = false;
                                    form.error = Some(locale.banner_import_failed(&err_str));
                                } else {
                                    this.banner = Some(BannerMessage {
                                        kind: BannerKind::Error,
                                        text: locale.banner_import_failed(&err_str),
                                    });
                                }
                            }
                            Err(_) => {
                                if let Some(ActiveSheet::ImportTable(form)) = &mut this.active_sheet
                                    && form.table_name == target_table
                                {
                                    form.submitting = false;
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
}
