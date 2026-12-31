use std::collections::{HashMap, HashSet};
#[cfg(not(target_family = "wasm"))]
use std::sync::Arc;
#[cfg(not(target_family = "wasm"))]
use std::time::Duration;

use gpui_kit::component::table::TableState;
use gpui_kit::{App, Context, Entity, Window};
#[cfg(not(target_family = "wasm"))]
use teabloom_core::{
    AuditContext, CachedManifest, ConfigSource, CoreService, DiskCache, InMemoryStore, RowData,
};
use teabloom_core::{
    FormulaEngine, LoadedSnapshotWithRefs, RefTableIndex, RowId, TableSchema, TableSnapshot,
    TableSummary, ViewType,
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
        if self.active_table_name.is_empty() || self.cache_key().is_none() {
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
        self.maybe_reevaluate_active_filter_formula(cx);
        if !self.is_postgres_connected() || self.active_table_name.is_empty() {
            return;
        }
        let mut snap = self.table_state.read(cx).delegate().snapshot.clone();
        if snap.schema.name.is_empty() || snap.schema.name != self.active_table_name {
            return;
        }
        if !snap.filter_query.is_empty() || snap.formula_matched_row_ids.is_some() {
            snap.filter_query.clear();
            snap.formula_matched_row_ids = None;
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
        if !self.is_postgres_connected() {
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
        #[cfg(not(target_family = "wasm"))]
        self.pending_disk_tables.insert(primary_name);
        for (ref_name, ref_snap) in &loaded.fetched_ref_snapshots {
            self.table_cache.insert(
                ref_name.clone(),
                CachedTable {
                    snapshot: ref_snap.clone(),
                    dirty: false,
                },
            );
            #[cfg(not(target_family = "wasm"))]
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
    #[cfg(target_family = "wasm")]
    pub(super) fn schedule_disk_flush(
        &mut self,
        _table_name: Option<String>,
        _include_manifest: bool,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Debounced, off-thread persistence of queued table payloads and workspace manifest.
    #[cfg(not(target_family = "wasm"))]
    pub(super) fn schedule_disk_flush(
        &mut self,
        table_name: Option<String>,
        include_manifest: bool,
        cx: &mut Context<Self>,
    ) {
        if self.disk_cache.is_none() || !self.is_postgres_connected() {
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
            #[cfg(not(target_family = "wasm"))]
            self.pending_disk_tables.remove(name);
        }
        #[cfg(not(target_family = "wasm"))]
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

    /// Fall back cleanly to Demo in-memory tables (unified behind `CoreService` + `InMemoryStore`)
    /// when PostgreSQL is unavailable and no disk cache exists.
    #[cfg(not(target_family = "wasm"))]
    pub(super) fn fallback_to_demo(
        &mut self,
        reason: String,
        banner: BannerMessage,
        cx: &mut Context<Self>,
    ) {
        let actor = self.effective_actor_name();
        let demo = build_demo_core_state(&self.tokio, &self.formula, actor.as_deref());
        let mut views_by_table = HashMap::new();
        let mut active_view_id_by_table = HashMap::new();
        for summary in &demo.summaries {
            if let Ok(views) = self.tokio.block_on(demo.core.list_views(&summary.name))
                && let Some(first) = views.first()
            {
                active_view_id_by_table.insert(summary.name.clone(), first.id);
                views_by_table.insert(summary.name.clone(), views);
            }
        }

        self.set_db(DbBackend::Ready {
            core: demo.core,
            kind: BackendKind::Demo { reason },
            cache_key: None,
        });
        self.tables = demo.summaries;
        self.table_cache.clear();
        self.views_by_table = views_by_table;
        self.active_view_id_by_table = active_view_id_by_table;
        self.live_sync_active = false;
        self._realtime_task = None;
        self.loading_phase = LoadingPhase::Idle;
        self.suppress_layout_save = false;
        self.table_state.update(cx, |table, _| {
            table.delegate_mut().set_read_only(false);
        });
        self.apply_loaded_snapshot(demo.snapshot, demo.refs, demo.ref_schemas, None, cx);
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
            formula_matched_row_ids: snap.formula_matched_row_ids.clone(),
            group_by: snap.group_by.clone(),
            collapsed_groups: snap.collapsed_groups.clone(),
            sorts: snap.sorts.clone(),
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
        let prev_table_name = self.active_table_name.clone();
        let prev_view_id = self.active_view().map(|v| v.id);
        let active_view = self.active_view_for(&table_name).cloned();
        let active_view_id = active_view.as_ref().map(|v| v.id);
        let active_view_has_formula = active_view
            .as_ref()
            .and_then(|v| v.config.filter_formula.as_deref())
            .is_some_and(|s| !s.trim().is_empty());
        if prev_table_name != table_name
            && !prev_table_name.is_empty()
            && let Some(old_vid) = prev_view_id
        {
            self.filter_eval_tracker
                .cancel_inflight(&prev_table_name, old_vid);
        }
        let (
            flat_mode,
            view_filter,
            view_structured_filters,
            view_group_by,
            view_sorts,
            hidden_columns,
            column_order,
            show_row_numbers,
            freeze_first_column,
            column_widths,
        ) = if let Some(view) = active_view {
            let eff_sorts = view.config.effective_sorts();
            (
                view.view_type == ViewType::Grid,
                view.config.filter_query,
                view.config.filters,
                view.config.group_by,
                eff_sorts,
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
                Vec::new(),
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
            snap.formula_matched_row_ids = if active_view_has_formula {
                prev.formula_matched_row_ids
            } else {
                None
            };
            snap.group_by = prev.group_by;
            snap.collapsed_groups = prev.collapsed_groups;
            snap.sorts = prev.sorts;
            snap.tree.expanded = prev
                .expanded_ids
                .into_iter()
                .filter(|id| snap.rows.contains_key(id))
                .collect();
        } else {
            snap.filter_query = view_filter;
            snap.structured_filters = view_structured_filters;
            snap.formula_matched_row_ids = if active_view_has_formula {
                active_view_id.and_then(|vid| {
                    self.filter_eval_tracker
                        .last_valid_matched(&table_name, vid)
                        .cloned()
                })
            } else {
                None
            };
            snap.group_by = view_group_by;
            snap.sorts = view_sorts;
        }
        snap.rebuild_index();

        let prev_selected = self.selection.read(cx).selected_for(&table_name);
        let next_selected = prev_selected
            .filter(|id| snap.rows.contains_key(id))
            .or_else(|| snap.visible_row(0).map(|v| v.row_id));

        let existing_ids: HashSet<RowId> = snap.rows.keys().copied().collect();
        let is_read_only = self.is_read_only();
        let is_view_locked = self
            .active_view_for(&table_name)
            .is_some_and(|v| v.config.locked);
        if self.active_table_name != table_name {
            self.filter_panel = None;
            self.sort_panel_open = false;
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
                is_view_locked,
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
        self.maybe_reevaluate_active_filter_formula(cx);
    }

    /// Transition the workspace into the clean connected-but-empty-tables state
    /// (used after connecting to a 0-table database or dropping the last table).
    pub(super) fn apply_empty_tables_state(&mut self, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let empty_snap = empty_tables_placeholder_snapshot(locale);
        self.apply_loaded_snapshot(
            empty_snap,
            RefTableIndex::default(),
            HashMap::new(),
            None,
            cx,
        );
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

#[cfg(not(target_family = "wasm"))]
pub(super) struct DemoCoreState {
    pub core: Arc<CoreService>,
    pub summaries: Vec<TableSummary>,
    pub snapshot: TableSnapshot,
    pub refs: RefTableIndex,
    pub ref_schemas: HashMap<String, TableSchema>,
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn build_demo_core_state(
    tokio: &TokioBridge,
    formula: &FormulaEngine,
    actor_name: Option<&str>,
) -> DemoCoreState {
    let store = InMemoryStore::with_sample_tables()
        .with_audit_context(AuditContext::desktop_with_actor(actor_name));
    let core = Arc::new(CoreService::from_store(store, formula.clone()));
    let (summaries, snapshot, refs, ref_schemas) = tokio.block_on(async {
        let _ = core.seed_stress_table("inventory_bench_10k", 10_000).await;
        let summaries = core.list_tables().await.unwrap_or_default();
        let (snapshot, refs, ref_schemas) = core
            .load_evaluated_snapshot("todos")
            .await
            .expect("demo todos table exists");
        (summaries, snapshot, refs, ref_schemas)
    });
    DemoCoreState {
        core,
        summaries,
        snapshot,
        refs,
        ref_schemas,
    }
}

#[cfg(not(target_family = "wasm"))]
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

pub(super) fn connecting_placeholder_snapshot(locale: Locale, is_web_remote: bool) -> TableSnapshot {
    let title = if is_web_remote {
        locale.connecting_server_placeholder_title()
    } else {
        locale.connecting_placeholder_title()
    };
    empty_placeholder_snapshot("", title)
}

pub(super) fn empty_tables_placeholder_snapshot(locale: Locale) -> TableSnapshot {
    empty_placeholder_snapshot("", locale.empty_tables_title())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PostDropTableAction {
    KeepActive,
    SelectTable(String),
    EnterEmptyState,
}

/// Decide the next active-table transition after dropping `dropped_table_name`
/// (or refreshing a table list where the active table may have been removed).
pub(super) fn resolve_post_drop_table_action(
    remaining_tables: &[TableSummary],
    active_table_name: &str,
    dropped_table_name: &str,
) -> PostDropTableAction {
    if remaining_tables.is_empty() {
        return PostDropTableAction::EnterEmptyState;
    }
    if active_table_name == dropped_table_name
        || (!active_table_name.is_empty()
            && !remaining_tables.iter().any(|t| t.name == active_table_name))
    {
        return PostDropTableAction::SelectTable(remaining_tables[0].name.clone());
    }
    PostDropTableAction::KeepActive
}

#[cfg(not(target_family = "wasm"))]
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
