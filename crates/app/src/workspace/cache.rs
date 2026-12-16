use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use gpui_kit::component::table::TableState;
use gpui_kit::{App, Context, Entity, Window};
use teabloom_core::{
    CachedManifest, ConfigSource, DiskCache, FormulaEngine, LoadedSnapshotWithRefs, RefTableIndex,
    RowData, RowId, TableSchema, TableSnapshot, TableSummary, ViewType,
    build_sample_inventory_snapshot, build_sample_suppliers_snapshot, build_sample_todos_snapshot,
    build_stress_test_snapshot,
};

use crate::delegate::TreeGridDelegate;
use crate::widgets::SelectionChannel;

use super::*;

impl WorkspaceView {
    // -----------------------------------------------------------------------
    // In-Memory & Local Disk Cache Coordination
    // -----------------------------------------------------------------------

    /// Snapshot the currently displayed table back into `table_cache` (with transient filter cleared).
    pub(super) fn stash_active_snapshot_into_cache(&mut self, cx: &App) {
        if self.active_table_name.is_empty() || matches!(self.db, DbBackend::DemoInMemory { .. }) {
            return;
        }
        let mut snap = self.table_state.read(cx).delegate().snapshot.clone();
        if snap.schema.name.is_empty() || snap.schema.name != self.active_table_name {
            return;
        }
        if !snap.filter_query.is_empty() {
            snap.filter_query.clear();
            snap.rebuild_index();
        }
        let dirty = self
            .table_cache
            .get(&self.active_table_name)
            .map(|c| c.dirty)
            .unwrap_or_else(|| self.is_read_only());
        self.table_cache.insert(
            self.active_table_name.clone(),
            CachedTable {
                snapshot: snap,
                dirty,
            },
        );
    }

    /// Mirror the active table's updated snapshot into memory cache (`dirty = false` when connected)
    /// and schedule debounced off-thread disk persistence.
    pub(super) fn mirror_active_snapshot_to_cache(
        &mut self,
        also_manifest: bool,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.db, DbBackend::Connected { .. }) || self.active_table_name.is_empty() {
            return;
        }
        let mut snap = self.table_state.read(cx).delegate().snapshot.clone();
        if snap.schema.name.is_empty() || snap.schema.name != self.active_table_name {
            return;
        }
        if !snap.filter_query.is_empty() {
            snap.filter_query.clear();
            snap.rebuild_index();
        }
        let table_name = snap.schema.name.clone();
        self.table_cache.insert(
            table_name.clone(),
            CachedTable {
                snapshot: snap,
                dirty: false,
            },
        );
        self.schedule_disk_flush(Some(table_name), also_manifest, cx);
    }

    /// Store a freshly fetched `LoadedSnapshotWithRefs` (both primary table and any freshly loaded
    /// reference tables) into memory cache and schedule off-thread disk persistence.
    pub(super) fn record_loaded_into_cache(
        &mut self,
        loaded: &LoadedSnapshotWithRefs,
        include_manifest: bool,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.db, DbBackend::Connected { .. }) {
            return;
        }
        let primary_name = loaded.snapshot.schema.name.clone();
        self.table_cache.insert(
            primary_name.clone(),
            CachedTable {
                snapshot: loaded.snapshot.clone(),
                dirty: false,
            },
        );
        self.pending_disk_tables.insert(primary_name);
        for (ref_name, ref_snap) in &loaded.fetched_ref_snapshots {
            self.table_cache.insert(
                ref_name.clone(),
                CachedTable {
                    snapshot: ref_snap.clone(),
                    dirty: false,
                },
            );
            self.pending_disk_tables.insert(ref_name.clone());
        }
        self.schedule_disk_flush(None, include_manifest, cx);
    }

    /// Collect all clean (`!dirty`) snapshots currently in `table_cache` for passing into
    /// `CoreService::load_evaluated_snapshot_with_cache`.
    pub(super) fn clean_cached_ref_snapshots(
        &self,
        exclude_table: &str,
    ) -> HashMap<String, TableSnapshot> {
        self.table_cache
            .iter()
            .filter(|(name, entry)| !entry.dirty && name.as_str() != exclude_table)
            .map(|(name, entry)| (name.clone(), entry.snapshot.clone()))
            .collect()
    }

    /// Debounced, off-thread persistence of queued table payloads and workspace manifest.
    pub(super) fn schedule_disk_flush(
        &mut self,
        table_name: Option<String>,
        include_manifest: bool,
        cx: &mut Context<Self>,
    ) {
        if self.disk_cache.is_none() || !matches!(self.db, DbBackend::Connected { .. }) {
            return;
        }
        if let Some(name) = table_name
            && !name.is_empty()
        {
            self.pending_disk_tables.insert(name);
        }
        if include_manifest {
            self.pending_disk_manifest = true;
        }
        if self.pending_disk_tables.is_empty() && !self.pending_disk_manifest {
            return;
        }

        self.disk_flush_seq = self.disk_flush_seq.wrapping_add(1);
        let seq = self.disk_flush_seq;

        let task = cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(DISK_CACHE_DEBOUNCE_MS))
                .await;
            let _ = weak.update(cx, |this, _cx| {
                if this.disk_flush_seq != seq {
                    return;
                }
                let Some(disk_cache) = this.disk_cache.clone() else {
                    return;
                };
                let Some(cache_key) = this.cache_key().map(ToOwned::to_owned) else {
                    return;
                };

                let table_names: Vec<String> = this.pending_disk_tables.drain().collect();
                let flush_manifest = this.pending_disk_manifest;
                this.pending_disk_manifest = false;

                let mut raw_tables: Vec<(TableSchema, Vec<RowData>)> =
                    Vec::with_capacity(table_names.len());
                for name in table_names {
                    if let Some(entry) = this.table_cache.get(&name) {
                        let rows: Vec<RowData> = entry.snapshot.rows.values().cloned().collect();
                        raw_tables.push((entry.snapshot.schema.clone(), rows));
                    }
                }

                let manifest = if flush_manifest {
                    Some(CachedManifest::new(
                        this.tables.clone(),
                        (!this.active_table_name.is_empty())
                            .then(|| this.active_table_name.clone()),
                        this.cached_layout.clone(),
                    ))
                } else {
                    None
                };

                if raw_tables.is_empty() && manifest.is_none() {
                    return;
                }

                this.tokio.spawn_detached(async move {
                    let _ = tokio::task::spawn_blocking(move || {
                        for (schema, rows) in raw_tables {
                            if let Err(err) = disk_cache.save_raw_table(&cache_key, &schema, &rows)
                            {
                                tracing::warn!(
                                    "DiskCache save_raw_table(`{}`) failed: {err}",
                                    schema.name
                                );
                            }
                        }
                        if let Some(m) = manifest
                            && let Err(err) = disk_cache.save_manifest(&cache_key, &m)
                        {
                            tracing::warn!("DiskCache save_manifest failed: {err}");
                        }
                    })
                    .await;
                });
            });
        });

        self._disk_flush_task = Some(task);
    }

    /// Prune tables that no longer exist in `self.tables` from both in-memory and local disk caches.
    pub(super) fn prune_removed_tables_from_cache(&mut self) {
        let valid: HashSet<&str> = self.tables.iter().map(|t| t.name.as_str()).collect();
        let removed: Vec<String> = self
            .table_cache
            .keys()
            .filter(|name| !valid.contains(name.as_str()))
            .cloned()
            .collect();
        if removed.is_empty() {
            return;
        }
        for name in &removed {
            self.table_cache.remove(name);
            self.pending_disk_tables.remove(name);
        }
        if let (Some(disk_cache), Some(cache_key)) = (
            self.disk_cache.clone(),
            self.cache_key().map(ToOwned::to_owned),
        ) {
            self.tokio.spawn_detached(async move {
                let _ = tokio::task::spawn_blocking(move || {
                    for name in removed {
                        let _ = disk_cache.remove_table(&cache_key, &name);
                    }
                })
                .await;
            });
        }
    }

    /// Fall back cleanly to Demo in-memory tables when PostgreSQL is unavailable and no disk cache exists.
    pub(super) fn fallback_to_demo(
        &mut self,
        reason: String,
        banner: BannerMessage,
        cx: &mut Context<Self>,
    ) {
        let demo_tables = build_demo_tables(&self.formula);
        let snap = demo_tables
            .get("todos")
            .cloned()
            .expect("demo todos table exists");
        let (refs, ref_schemas) = build_demo_refs_for(&snap.schema, &demo_tables);
        let summaries = summarize_demo_tables(&demo_tables);
        let next_demo_id = demo_tables
            .values()
            .flat_map(|s| s.rows.keys().copied())
            .max()
            .unwrap_or(100)
            + 1;

        self.db = DbBackend::DemoInMemory {
            reason,
            tables: demo_tables,
            next_demo_id,
        };
        self.tables = summaries;
        self.table_cache.clear();
        self.views_by_table.clear();
        self.active_view_id_by_table.clear();
        self.live_sync_active = false;
        self.loading_phase = LoadingPhase::Idle;
        self.suppress_layout_save = false;
        self.table_state.update(cx, |table, _| {
            table.delegate_mut().set_read_only(false);
        });
        self.apply_loaded_snapshot(snap, refs, ref_schemas, None, cx);
        self.banner = Some(banner);
    }

    pub(super) fn close_picker_if_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let should_close = self
            .table_state
            .read(cx)
            .delegate()
            .active_edit
            .as_ref()
            .is_some_and(|e| e.input.is_none());
        if should_close {
            self.cancel_active_edit(window, cx);
        }
    }

    pub(super) fn sync_selection_from_row_ix(
        &mut self,
        row_ix: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let row_id = row_ix.and_then(|ix| {
            self.table_state
                .read(cx)
                .delegate()
                .snapshot
                .data_row_at(ix)
                .map(|v| v.row_id)
        });
        let table_name = self.active_table_name.clone();
        self.batch_edit_popover = None;
        self.selection.update(cx, |ch, cx| {
            ch.set_selection(table_name, row_id, cx);
        });
        self.sync_delegate_multi_selection(cx);
    }

    pub(super) fn capture_view_state(&self, cx: &App) -> PreservedViewState {
        let snap = &self.table_state.read(cx).delegate().snapshot;
        PreservedViewState {
            filter_query: snap.filter_query.clone(),
            structured_filters: snap.structured_filters.clone(),
            group_by: snap.group_by.clone(),
            collapsed_groups: snap.collapsed_groups.clone(),
            sort: snap.sort.clone(),
            expanded_ids: snap.tree.expanded.clone(),
        }
    }

    pub(super) fn apply_loaded_snapshot(
        &mut self,
        mut snap: TableSnapshot,
        ref_index: RefTableIndex,
        ref_schemas: HashMap<String, TableSchema>,
        preserved: Option<PreservedViewState>,
        cx: &mut Context<Self>,
    ) {
        let table_name = snap.schema.name.clone();
        if !table_name.is_empty() {
            self.ensure_table_has_default_view(
                &table_name,
                snap.schema.id,
                snap.schema.tree_enabled,
            );
        }
        let active_view = self.active_view_for(&table_name).cloned();
        let (
            flat_mode,
            view_filter,
            view_structured_filters,
            view_group_by,
            view_sort,
            hidden_columns,
            column_order,
            show_row_numbers,
            freeze_first_column,
            column_widths,
        ) = if let Some(view) = active_view {
            (
                view.view_type == ViewType::Grid,
                view.config.filter_query,
                view.config.filters,
                view.config.group_by,
                view.config.sort,
                view.config.hidden_columns,
                view.config.column_order,
                view.config.show_row_numbers,
                view.config.freeze_first_column,
                view.config.column_widths,
            )
        } else {
            (
                false,
                String::new(),
                None,
                None,
                None,
                Vec::new(),
                Vec::new(),
                true,
                true,
                BTreeMap::new(),
            )
        };

        snap.set_flat_mode(flat_mode);
        if let Some(prev) = preserved {
            snap.filter_query = prev.filter_query;
            snap.structured_filters = prev.structured_filters;
            snap.group_by = prev.group_by;
            snap.collapsed_groups = prev.collapsed_groups;
            snap.sort = prev.sort;
            snap.tree.expanded = prev
                .expanded_ids
                .into_iter()
                .filter(|id| snap.rows.contains_key(id))
                .collect();
        } else {
            snap.filter_query = view_filter;
            snap.structured_filters = view_structured_filters;
            snap.group_by = view_group_by;
            snap.sort = view_sort;
        }
        snap.rebuild_index();

        let prev_selected = self.selection.read(cx).selected_for(&table_name);
        let next_selected = prev_selected
            .filter(|id| snap.rows.contains_key(id))
            .or_else(|| snap.visible_row(0).map(|v| v.row_id));

        let existing_ids: HashSet<RowId> = snap.rows.keys().copied().collect();
        let is_read_only = self.is_read_only();
        if self.active_table_name != table_name {
            self.filter_panel = None;
            self.group_by_panel_open = false;
        } else if self
            .filter_panel
            .as_ref()
            .is_some_and(|p| p.table_name != table_name)
        {
            self.filter_panel = None;
        }
        self.active_table_name = table_name.clone();
        if self
            .active_sheet
            .as_ref()
            .is_some_and(|s| s.is_mismatched_for_table(&table_name))
        {
            self.active_sheet = None;
        }
        self.batch_edit_popover = None;
        self.selection.update(cx, |ch, cx| {
            ch.prune_missing(&table_name, &existing_ids, cx);
        });
        let multi_for_table = self.selection.read(cx).multi_selected_for(&table_name);
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.set_snapshot(snap, ref_index, ref_schemas);
            delegate.set_focused_row_id(next_selected);
            delegate.set_selected_rows(multi_for_table);
            delegate.set_view_projection(
                &hidden_columns,
                &column_order,
                show_row_numbers,
                freeze_first_column,
                &column_widths,
                is_read_only,
            );
            table.refresh(cx);
        });
        self.selection.update(cx, |ch, cx| {
            let existing_multi = ch.multi_selected_for(&table_name);
            if existing_multi.is_empty() {
                ch.set_selection(table_name, next_selected, cx);
            } else {
                ch.set_multi_selection(table_name, existing_multi, next_selected, cx);
            }
            ch.notify_data_updated(cx);
        });
    }

    pub(super) fn recompute_active_formulas_for(
        &mut self,
        changed_ids: &[RowId],
        cx: &mut Context<Self>,
    ) {
        recompute_table_formulas(
            &self.formula,
            &self.table_state,
            &self.selection,
            changed_ids,
            cx,
        );
    }
}

pub(super) fn recompute_table_formulas(
    formula: &FormulaEngine,
    table_state: &Entity<TableState<TreeGridDelegate>>,
    selection: &Entity<SelectionChannel>,
    changed_ids: &[RowId],
    cx: &mut App,
) {
    table_state.update(cx, |table, cx| {
        let delegate = table.delegate_mut();
        if delegate.snapshot.schema.has_formula_columns()
            && let Err(err) = formula.recompute_incremental(
                &mut delegate.snapshot,
                changed_ids,
                &delegate.ref_index,
            )
        {
            tracing::warn!("Incremental formula recompute error: {err}");
        }
        table.refresh(cx);
    });
    selection.update(cx, |ch, cx| {
        ch.notify_data_updated(cx);
    });
}

pub(super) fn build_demo_tables(formula: &FormulaEngine) -> BTreeMap<String, TableSnapshot> {
    let mut map = BTreeMap::new();
    let suppliers = build_sample_suppliers_snapshot();
    let mut todos = build_sample_todos_snapshot();
    let mut inv = build_sample_inventory_snapshot();
    // Keep 10k benchmark table formula-free to preserve V0.1 10k-row speed.
    let bench = build_stress_test_snapshot(10_000);

    let mut ref_snaps = HashMap::new();
    ref_snaps.insert(suppliers.schema.name.clone(), suppliers.clone());
    let ref_index = RefTableIndex::from_snapshots(&ref_snaps);

    let _ = formula.evaluate_snapshot(&mut todos, &RefTableIndex::default());
    let _ = formula.evaluate_snapshot(&mut inv, &ref_index);

    map.insert(suppliers.schema.name.clone(), suppliers);
    map.insert(todos.schema.name.clone(), todos);
    map.insert(inv.schema.name.clone(), inv);
    map.insert(bench.schema.name.clone(), bench);
    map
}

pub(super) fn build_demo_refs_for(
    schema: &TableSchema,
    tables: &BTreeMap<String, TableSnapshot>,
) -> (RefTableIndex, HashMap<String, TableSchema>) {
    let mut ref_snaps = HashMap::new();
    let mut ref_schemas = HashMap::new();
    for ref_name in schema.referenced_tables() {
        if let Some(snap) = tables.get(&ref_name) {
            ref_schemas.insert(ref_name.clone(), snap.schema.clone());
            ref_snaps.insert(ref_name, snap.clone());
        }
    }
    (RefTableIndex::from_snapshots(&ref_snaps), ref_schemas)
}

pub(super) fn summarize_demo_tables(tables: &BTreeMap<String, TableSnapshot>) -> Vec<TableSummary> {
    let mut list: Vec<TableSummary> = tables
        .values()
        .map(|snap| TableSummary {
            id: snap.schema.id,
            name: snap.schema.name.clone(),
            display_name: snap.schema.display_name.clone(),
            tree_enabled: snap.schema.tree_enabled,
            primary_col_id: snap.schema.primary_col_id,
            row_count: snap.total_rows() as i64,
        })
        .collect();
    list.sort_by_key(|t| t.id);
    list
}

pub(super) fn config_source_label(source: &ConfigSource) -> String {
    match source {
        ConfigSource::EnvVar => "DATABASE_URL".to_string(),
        ConfigSource::File(p) => p.display().to_string(),
    }
}

pub(super) fn empty_placeholder_snapshot(name: &str, display_name: &str) -> TableSnapshot {
    TableSnapshot::new(
        TableSchema {
            id: 0,
            name: name.to_string(),
            display_name: display_name.to_string(),
            tree_enabled: false,
            primary_col_id: None,
            columns: Vec::new(),
        },
        Vec::new(),
    )
}

pub(super) fn hydrate_refs_from_disk_cache(
    schema: &TableSchema,
    disk_cache: Option<&DiskCache>,
    cache_key: &str,
    table_cache: &mut HashMap<String, CachedTable>,
) -> (RefTableIndex, HashMap<String, TableSchema>) {
    let mut ref_snaps = HashMap::new();
    let mut ref_schemas = HashMap::new();

    for ref_name in schema.referenced_tables() {
        if ref_name == schema.name {
            continue;
        }
        if let Some(entry) = table_cache.get(&ref_name) {
            ref_schemas.insert(ref_name.clone(), entry.snapshot.schema.clone());
            ref_snaps.insert(ref_name, entry.snapshot.clone());
            continue;
        }
        if let Some(cached) = disk_cache.and_then(|c| c.load_table(cache_key, &ref_name)) {
            let snap = cached.into_snapshot();
            ref_schemas.insert(ref_name.clone(), snap.schema.clone());
            ref_snaps.insert(ref_name.clone(), snap.clone());
            table_cache.insert(
                ref_name,
                CachedTable {
                    snapshot: snap,
                    dirty: true,
                },
            );
        }
    }

    (RefTableIndex::from_snapshots(&ref_snaps), ref_schemas)
}
