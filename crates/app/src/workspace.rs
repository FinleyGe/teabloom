use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dock::{DockArea, DockAreaState, DockEvent, DockLayout, DockSkin},
    h_flex,
    input::{Input, InputEvent, InputState},
    skeleton::Skeleton,
    spinner::Spinner,
    table::{TableEvent, TableState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, hsla, px,
};
use teabloom_core::{
    CachedManifest, CellValue, ChildDeletePolicy, ColType, ColumnOptions, ColumnSchema,
    ConfigSource, CoreError, CoreService, DiskCache, FormulaEngine, LoadedSnapshotWithRefs,
    NewColumnDef, NewTableDef, PgStore, RealtimeEvent, RefTableIndex, RowData, RowId, SortSpec,
    TableSchema, TableSnapshot, TableSummary, TeabloomConfig, build_sample_inventory_snapshot,
    build_sample_suppliers_snapshot, build_sample_todos_snapshot, build_stress_test_snapshot,
    cache_key_for_database_url, validate_column_name,
};

use crate::delegate::{ActiveEdit, TreeGridDelegate};
use crate::panels::{
    DetailCardWidgetFactory, PANEL_DETAIL_CARD, PANEL_SUMMARY_BAR, PANEL_TREE_GRID,
    SummaryBarWidgetFactory, TreeGridWidgetFactory,
};
use crate::runtime::TokioBridge;
use crate::sheets::{
    ActiveSheet, ConnectionForm, CreateTableForm, DraftColumnInput, ManageColumnsForm,
    PHYSICAL_COL_TYPES, col_type_label,
};
use crate::widgets::{
    DockHostRegistry, SelectionChannel, WidgetFactory, WidgetHostContext, dock_area_entity_id,
};

gpui_kit::actions!(
    teabloom,
    [
        QuitApp,
        StartEditCell,
        CancelEditCell,
        ToggleExpandSelected,
        AddSiblingRow,
        AddChildRow,
        DeleteSelectedRow,
        MoveRowUp,
        MoveRowDown,
        IndentRow,
        OutdentRow
    ]
);

const DEFAULT_LAYOUT_NAME: &str = "default";
const LAYOUT_SAVE_DEBOUNCE_MS: u64 = 400;
const DISK_CACHE_DEBOUNCE_MS: u64 = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadingPhase {
    Idle,
    /// First-time connection to PostgreSQL with no warm disk cache yet (blocking skeleton).
    ConnectingInitial { source_label: String },
    /// UI already hydrated from local disk cache; connecting & revalidating PG in background.
    RevalidatingCache { source_label: String },
    /// Switched to a table not yet present in memory or disk cache (blocking grid skeleton).
    LoadingTable { table_name: String },
    /// Non-blocking refresh/revalidation of the currently displayed table.
    RefreshingTable { table_name: String },
    /// Seeding sample or 10k stress-test tables into PostgreSQL.
    Seeding { message: String },
}

impl LoadingPhase {
    pub fn is_busy(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    pub fn is_blocking_grid(&self) -> bool {
        matches!(
            self,
            Self::ConnectingInitial { .. } | Self::LoadingTable { .. }
        )
    }

    pub fn short_label(&self) -> Option<String> {
        match self {
            Self::Idle => None,
            Self::ConnectingInitial { .. } => Some("Connecting...".to_string()),
            Self::RevalidatingCache { .. } => Some("Syncing PG...".to_string()),
            Self::LoadingTable { table_name } => Some(format!("Loading `{table_name}`...")),
            Self::RefreshingTable { table_name } => Some(format!("Refreshing `{table_name}`...")),
            Self::Seeding { .. } => Some("Seeding...".to_string()),
        }
    }

    pub fn status_text(&self) -> Option<String> {
        match self {
            Self::Idle => None,
            Self::ConnectingInitial { source_label } => {
                Some(format!("Connecting to PostgreSQL ({source_label})..."))
            }
            Self::RevalidatingCache { source_label } => Some(format!(
                "Revalidating cached snapshot with PostgreSQL ({source_label})..."
            )),
            Self::LoadingTable { table_name } => {
                Some(format!("Loading `{table_name}` from PostgreSQL..."))
            }
            Self::RefreshingTable { table_name } => {
                Some(format!("Syncing `{table_name}` with PostgreSQL..."))
            }
            Self::Seeding { message } => Some(message.clone()),
        }
    }
}

struct CachedTable {
    snapshot: TableSnapshot,
    dirty: bool,
}

enum DbBackend {
    /// PostgreSQL is configured; either actively connecting/revalidating or offline with cached data.
    Connecting {
        source_label: String,
        cache_key: String,
        hydrated_from_cache: bool,
        offline_error: Option<String>,
    },
    Connected {
        core: Arc<CoreService>,
        source_label: String,
        cache_key: String,
    },
    DemoInMemory {
        reason: String,
        tables: BTreeMap<String, TableSnapshot>,
        next_demo_id: RowId,
    },
}

#[derive(Clone)]
enum BannerKind {
    Info,
    Warning,
    Error,
    OfflineCached,
    ConfirmDeleteChildren { row_id: RowId },
    ConfirmDeleteTable { table_name: String },
    VersionConflict,
}

#[derive(Clone)]
struct BannerMessage {
    kind: BannerKind,
    text: String,
}

#[derive(Clone)]
struct PreservedViewState {
    filter_query: String,
    sort: Option<SortSpec>,
    expanded_ids: HashSet<RowId>,
}

pub struct WorkspaceView {
    tokio: TokioBridge,
    formula: FormulaEngine,
    db: DbBackend,
    tables: Vec<TableSummary>,
    active_table_name: String,
    table_state: Entity<TableState<TreeGridDelegate>>,
    selection: Entity<SelectionChannel>,
    dock_area: Entity<DockArea>,
    _dock_skin: Rc<DockSkin>,
    filter_input: Entity<InputState>,
    banner: Option<BannerMessage>,
    loading_phase: LoadingPhase,
    live_sync_active: bool,
    suppress_layout_save: bool,
    layout_save_seq: u64,
    table_load_seq: u64,
    connect_seq: u64,
    demo_saved_layout: Option<serde_json::Value>,
    disk_cache: Option<DiskCache>,
    table_cache: HashMap<String, CachedTable>,
    cached_layout: Option<serde_json::Value>,
    disk_flush_seq: u64,
    pending_disk_tables: HashSet<String>,
    pending_disk_manifest: bool,
    _disk_flush_task: Option<Task<()>>,
    _layout_save_task: Option<Task<()>>,
    _realtime_task: Option<Task<()>>,
    active_sheet: Option<ActiveSheet>,
    dev_tools_open: bool,
    url_override: Option<String>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceView {
    pub fn new(tokio: TokioBridge, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let formula = FormulaEngine::new();
        let disk_cache = DiskCache::default_location();
        let mut table_cache: HashMap<String, CachedTable> = HashMap::new();

        // Decide cold-start hydration synchronously without flashing Demo data when PG is configured.
        let (
            db,
            initial_summaries,
            initial_active_name,
            initial_snapshot,
            initial_refs,
            initial_ref_schemas,
            initial_layout,
            initial_loading_phase,
            initial_banner,
            should_connect_pg,
        ) = match TeabloomConfig::load() {
            Ok((cfg, source)) => {
                let source_label = config_source_label(&source);
                let cache_key = cache_key_for_database_url(&cfg.database_url);
                let manifest = disk_cache
                    .as_ref()
                    .and_then(|c| c.load_manifest(&cache_key));
                let saved_layout = manifest.as_ref().and_then(|m| m.saved_layout.clone());
                let cached_tables_list = manifest
                    .as_ref()
                    .map(|m| m.tables.clone())
                    .unwrap_or_default();

                // Pick preferred table from manifest: last_active_table if present, else first summary.
                let preferred_name = manifest.as_ref().and_then(|m| {
                    m.last_active_table
                        .as_ref()
                        .filter(|name| m.tables.iter().any(|t| &t.name == *name))
                        .cloned()
                        .or_else(|| m.tables.first().map(|t| t.name.clone()))
                });

                let hydrated_cached = preferred_name.as_deref().and_then(|target| {
                    disk_cache
                        .as_ref()
                        .and_then(|c| c.load_table(&cache_key, target))
                        .map(|raw| (target.to_string(), raw.into_snapshot()))
                });

                if let Some((active_name, mut snap)) = hydrated_cached {
                    let (ref_index, ref_schemas) = hydrate_refs_from_disk_cache(
                        &snap.schema,
                        disk_cache.as_ref(),
                        &cache_key,
                        &mut table_cache,
                    );
                    if snap.schema.has_formula_columns() {
                        let _ = formula.evaluate_snapshot(&mut snap, &ref_index);
                    }
                    table_cache.insert(
                        active_name.clone(),
                        CachedTable {
                            snapshot: snap.clone(),
                            dirty: true,
                        },
                    );
                    (
                        DbBackend::Connecting {
                            source_label: source_label.clone(),
                            cache_key,
                            hydrated_from_cache: true,
                            offline_error: None,
                        },
                        cached_tables_list,
                        active_name,
                        snap,
                        ref_index,
                        ref_schemas,
                        saved_layout,
                        LoadingPhase::RevalidatingCache {
                            source_label: source_label.clone(),
                        },
                        None,
                        true,
                    )
                } else {
                    let placeholder = empty_placeholder_snapshot("", "Connecting to PostgreSQL");
                    (
                        DbBackend::Connecting {
                            source_label: source_label.clone(),
                            cache_key,
                            hydrated_from_cache: false,
                            offline_error: None,
                        },
                        cached_tables_list,
                        String::new(),
                        placeholder,
                        RefTableIndex::default(),
                        HashMap::new(),
                        saved_layout,
                        LoadingPhase::ConnectingInitial {
                            source_label: source_label.clone(),
                        },
                        None,
                        true,
                    )
                }
            }
            Err(err) => {
                let demo_tables = build_demo_tables(&formula);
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
                (
                    DbBackend::DemoInMemory {
                        reason: err.to_string(),
                        tables: demo_tables,
                        next_demo_id,
                    },
                    summaries,
                    "todos".to_string(),
                    snap,
                    refs,
                    ref_schemas,
                    None,
                    LoadingPhase::Idle,
                    Some(BannerMessage {
                        kind: BannerKind::Info,
                        text: format!("Demo mode (in-memory, QuickJS formulas active). {err}"),
                    }),
                    false,
                )
            }
        };

        let initial_selected = initial_snapshot.visible_row(0).map(|v| v.row_id);

        let weak_self = cx.entity().downgrade();
        let table_state = cx.new(|cx| {
            TableState::new(
                TreeGridDelegate::new(
                    initial_snapshot,
                    initial_refs,
                    initial_ref_schemas,
                    weak_self.clone(),
                ),
                window,
                cx,
            )
            .cell_selectable(true)
            .row_selectable(true)
            .col_resizable(true)
            .sortable(true)
        });

        let selection = cx.new(|cx| {
            let mut ch = SelectionChannel::new(&initial_active_name);
            ch.set_selection(initial_active_name.clone(), initial_selected, cx);
            ch
        });

        let (dock_area, dock_skin) =
            DockSkin::dock_area("teabloom-main-dock", Some(1), window, cx);
        let dock_area_id = dock_area_entity_id(&dock_area);
        let host_ctx = WidgetHostContext {
            workspace: weak_self,
            table_state: table_state.clone(),
            selection: selection.clone(),
        };
        DockHostRegistry::register_host(dock_area_id, host_ctx.clone(), cx);

        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter rows (preserves parent tree)...")
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.on_release(move |_, cx| {
            DockHostRegistry::unregister_host(dock_area_id, cx);
        }));

        // Filter input live updates
        subscriptions.push(cx.subscribe_in(
            &filter_input,
            window,
            |this, state, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    let q = state.read(cx).value().to_string();
                    this.table_state.update(cx, |table, cx| {
                        table.delegate_mut().snapshot.set_filter(q);
                        table.refresh(cx);
                    });
                    cx.notify();
                }
            },
        ));

        // DataTable events -> inline edit & SelectionChannel updates
        subscriptions.push(cx.subscribe_in(
            &table_state,
            window,
            |this, _table, event, window, cx| match event {
                TableEvent::DoubleClickedCell(row_ix, col_ix) => {
                    this.sync_selection_from_row_ix(Some(*row_ix), cx);
                    this.begin_edit_at(*row_ix, *col_ix, window, cx);
                }
                TableEvent::SelectCell(row_ix, _) | TableEvent::SelectRow(row_ix) => {
                    this.close_picker_if_open(window, cx);
                    this.sync_selection_from_row_ix(Some(*row_ix), cx);
                    cx.notify();
                }
                TableEvent::ClearSelection => {
                    this.close_picker_if_open(window, cx);
                    this.sync_selection_from_row_ix(None, cx);
                    cx.notify();
                }
                _ => {}
            },
        ));

        // Persist DockArea layout changes with debounce
        subscriptions.push(cx.subscribe_in(
            &dock_area,
            window,
            |this, _area, event, window, cx| {
                if matches!(event, DockEvent::LayoutChanged) && !this.suppress_layout_save {
                    this.schedule_layout_save(window, cx);
                }
            },
        ));

        let mut view = Self {
            tokio,
            formula,
            db,
            tables: initial_summaries,
            active_table_name: initial_active_name,
            table_state,
            selection,
            dock_area,
            _dock_skin: dock_skin,
            filter_input,
            banner: initial_banner,
            loading_phase: initial_loading_phase,
            live_sync_active: false,
            suppress_layout_save: should_connect_pg,
            layout_save_seq: 0,
            table_load_seq: 0,
            connect_seq: 0,
            demo_saved_layout: None,
            disk_cache,
            table_cache,
            cached_layout: initial_layout.clone(),
            disk_flush_seq: 0,
            pending_disk_tables: HashSet::new(),
            pending_disk_manifest: false,
            _disk_flush_task: None,
            _layout_save_task: None,
            _realtime_task: None,
            active_sheet: None,
            dev_tools_open: false,
            url_override: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };

        view.install_default_layout(window, cx);
        if let Some(layout_json) = initial_layout {
            view.restore_saved_layout(layout_json, window, cx);
        }
        // Keep layout saves suppressed until live PG connects (or immediately enabled in Demo mode).
        view.suppress_layout_save = should_connect_pg;

        if should_connect_pg {
            cx.spawn_in(window, async move |weak, cx| {
                let _ = weak.update_in(cx, |this, window, cx| {
                    this.connect_postgres(window, cx);
                });
            })
            .detach();
        }

        view
    }

    pub fn loading_phase(&self) -> &LoadingPhase {
        &self.loading_phase
    }

    pub fn is_read_only(&self) -> bool {
        matches!(self.db, DbBackend::Connecting { .. })
    }

    fn cache_key(&self) -> Option<&str> {
        match &self.db {
            DbBackend::Connecting { cache_key, .. } | DbBackend::Connected { cache_key, .. } => {
                Some(cache_key.as_str())
            }
            DbBackend::DemoInMemory { .. } => None,
        }
    }

    fn guard_writable(&mut self, cx: &mut Context<Self>) -> bool {
        if let DbBackend::Connecting { offline_error, .. } = &self.db {
            let msg = if offline_error.is_some() {
                "Offline read-only mode (cached data). Click Retry Connect to edit.".to_string()
            } else {
                "Connecting to PostgreSQL — cached data is read-only until live sync completes."
                    .to_string()
            };
            self.banner = Some(BannerMessage {
                kind: if offline_error.is_some() {
                    BannerKind::OfflineCached
                } else {
                    BannerKind::Warning
                },
                text: msg,
            });
            cx.notify();
            return false;
        }
        true
    }

    fn widget_host_context(&self, cx: &Context<Self>) -> WidgetHostContext {
        WidgetHostContext {
            workspace: cx.entity().downgrade(),
            table_state: self.table_state.clone(),
            selection: self.selection.clone(),
        }
    }

    fn install_default_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.widget_host_context(cx);
        let prev_suppress = self.suppress_layout_save;
        self.suppress_layout_save = true;

        let grid_panel = TreeGridWidgetFactory.create_panel(
            PANEL_TREE_GRID.to_string(),
            serde_json::Value::Null,
            host.clone(),
            window,
            cx,
        );
        let detail_panel = DetailCardWidgetFactory.create_panel(
            PANEL_DETAIL_CARD.to_string(),
            serde_json::Value::Null,
            host.clone(),
            window,
            cx,
        );
        let summary_panel = SummaryBarWidgetFactory.create_panel(
            PANEL_SUMMARY_BAR.to_string(),
            serde_json::Value::Null,
            host,
            window,
            cx,
        );

        let layout = DockLayout::h_split()
            .child(DockLayout::tabs().panel_view(grid_panel, cx), None)
            .child(
                DockLayout::v_split()
                    .child(DockLayout::tabs().panel_view(detail_panel, cx), None)
                    .child(
                        DockLayout::tabs().panel_view(summary_panel, cx),
                        Some(px(340.0)),
                    ),
                Some(px(370.0)),
            );

        self.dock_area.update(cx, |area, cx| {
            area.set_center(layout, window, cx);
        });

        self.suppress_layout_save = prev_suppress;
    }

    pub fn reset_dock_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.install_default_layout(window, cx);
        if !self.suppress_layout_save {
            self.schedule_layout_save(window, cx);
        }
        self.banner = Some(BannerMessage {
            kind: BannerKind::Info,
            text: "Restored default 3-panel Dock layout.".to_string(),
        });
        cx.notify();
    }

    fn restore_saved_layout(
        &mut self,
        layout_json: serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let parsed: Result<DockAreaState, _> = serde_json::from_value(layout_json);
        let Ok(state) = parsed else {
            tracing::warn!("Saved DockAreaState JSON could not be parsed; keeping default layout");
            return;
        };

        self.suppress_layout_save = true;
        let load_res = self.dock_area.update(cx, |area, cx| area.load(state, window, cx));
        if let Err(err) = load_res {
            tracing::warn!("DockArea::load failed ({err}); falling back to default layout");
            self.install_default_layout(window, cx);
        }
        self.suppress_layout_save = false;
    }

    fn schedule_layout_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_read_only() {
            return;
        }
        self.layout_save_seq = self.layout_save_seq.wrapping_add(1);
        let seq = self.layout_save_seq;

        let task = cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(LAYOUT_SAVE_DEBOUNCE_MS))
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.layout_save_seq != seq || this.suppress_layout_save || this.is_read_only() {
                    return;
                }
                let state = this.dock_area.read(cx).dump(cx);
                let Ok(json) = serde_json::to_value(&state) else {
                    return;
                };
                match &this.db {
                    DbBackend::Connected { core, .. } => {
                        let store = core.store().clone();
                        this.cached_layout = Some(json.clone());
                        this.schedule_disk_flush(None, true, cx);
                        this.tokio.spawn_detached(async move {
                            if let Err(err) =
                                store.save_page_layout(DEFAULT_LAYOUT_NAME, &json).await
                            {
                                tracing::warn!("Failed to persist dock layout: {err}");
                            }
                        });
                    }
                    DbBackend::Connecting { .. } => {}
                    DbBackend::DemoInMemory { .. } => {
                        this.demo_saved_layout = Some(json);
                    }
                }
            });
        });

        self._layout_save_task = Some(task);
    }

    // -----------------------------------------------------------------------
    // In-Memory & Local Disk Cache Coordination
    // -----------------------------------------------------------------------

    /// Snapshot the currently displayed table back into `table_cache` (with transient filter cleared).
    fn stash_active_snapshot_into_cache(&mut self, cx: &App) {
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
    fn mirror_active_snapshot_to_cache(&mut self, also_manifest: bool, cx: &mut Context<Self>) {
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
    fn record_loaded_into_cache(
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
    fn clean_cached_ref_snapshots(&self, exclude_table: &str) -> HashMap<String, TableSnapshot> {
        self.table_cache
            .iter()
            .filter(|(name, entry)| !entry.dirty && name.as_str() != exclude_table)
            .map(|(name, entry)| (name.clone(), entry.snapshot.clone()))
            .collect()
    }

    /// Debounced, off-thread persistence of queued table payloads and workspace manifest.
    fn schedule_disk_flush(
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
                        (!this.active_table_name.is_empty()).then(|| this.active_table_name.clone()),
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
                            if let Err(err) = disk_cache.save_raw_table(&cache_key, &schema, &rows) {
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
    fn prune_removed_tables_from_cache(&mut self) {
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
        if let (Some(disk_cache), Some(cache_key)) =
            (self.disk_cache.clone(), self.cache_key().map(ToOwned::to_owned))
        {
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
    fn fallback_to_demo(&mut self, reason: String, banner: BannerMessage, cx: &mut Context<Self>) {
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
        self.live_sync_active = false;
        self.loading_phase = LoadingPhase::Idle;
        self.suppress_layout_save = false;
        self.apply_loaded_snapshot(snap, refs, ref_schemas, None, cx);
        self.banner = Some(banner);
    }

    fn close_picker_if_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    fn sync_selection_from_row_ix(&mut self, row_ix: Option<usize>, cx: &mut Context<Self>) {
        let row_id = row_ix.and_then(|ix| {
            self.table_state
                .read(cx)
                .delegate()
                .snapshot
                .visible_row(ix)
                .map(|v| v.row_id)
        });
        let table_name = self.active_table_name.clone();
        self.selection.update(cx, |ch, cx| {
            ch.set_selection(table_name, row_id, cx);
        });
    }

    fn capture_view_state(&self, cx: &App) -> PreservedViewState {
        let snap = &self.table_state.read(cx).delegate().snapshot;
        PreservedViewState {
            filter_query: snap.filter_query.clone(),
            sort: snap.sort.clone(),
            expanded_ids: snap.tree.expanded.clone(),
        }
    }

    fn apply_loaded_snapshot(
        &mut self,
        mut snap: TableSnapshot,
        ref_index: RefTableIndex,
        ref_schemas: HashMap<String, TableSchema>,
        preserved: Option<PreservedViewState>,
        cx: &mut Context<Self>,
    ) {
        if let Some(prev) = preserved {
            snap.filter_query = prev.filter_query;
            snap.sort = prev.sort;
            snap.tree.expanded = prev
                .expanded_ids
                .into_iter()
                .filter(|id| snap.rows.contains_key(id))
                .collect();
            snap.rebuild_index();
        }

        let table_name = snap.schema.name.clone();
        let prev_selected = self.selection.read(cx).selected_for(&table_name);
        let next_selected = prev_selected
            .filter(|id| snap.rows.contains_key(id))
            .or_else(|| snap.visible_row(0).map(|v| v.row_id));

        self.active_table_name = table_name.clone();
        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().set_snapshot(snap, ref_index, ref_schemas);
            table.refresh(cx);
        });
        self.selection.update(cx, |ch, cx| {
            ch.set_selection(table_name, next_selected, cx);
            ch.notify_data_updated(cx);
        });
    }

    fn recompute_active_formulas_for(&mut self, changed_ids: &[RowId], cx: &mut Context<Self>) {
        recompute_table_formulas(
            &self.formula,
            &self.table_state,
            &self.selection,
            changed_ids,
            cx,
        );
    }

    pub fn set_warning_banner(&mut self, text: String, cx: &mut Context<Self>) {
        self.banner = Some(BannerMessage {
            kind: BannerKind::Warning,
            text,
        });
        cx.notify();
    }

    pub fn is_grid_editing(&self, cx: &App) -> bool {
        self.table_state.read(cx).delegate().is_editing()
    }

    // -----------------------------------------------------------------------
    // PostgreSQL Connection & Real-time PgListener
    // -----------------------------------------------------------------------

    pub fn connect_postgres(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connect_seq = self.connect_seq.wrapping_add(1);
        let connect_seq = self.connect_seq;

        let cfg_res = if let Some(override_url) = self.url_override.clone() {
            Ok((
                TeabloomConfig {
                    database_url: override_url,
                },
                ConfigSource::File(
                    TeabloomConfig::default_config_path()
                        .unwrap_or_else(|| std::path::PathBuf::from("config.toml")),
                ),
            ))
        } else {
            TeabloomConfig::load()
        };
        let (cfg, source) = match cfg_res {
            Ok(pair) => pair,
            Err(err) => {
                self.loading_phase = LoadingPhase::Idle;
                self.live_sync_active = false;
                if let DbBackend::Connecting {
                    hydrated_from_cache: true,
                    offline_error,
                    ..
                } = &mut self.db
                {
                    *offline_error = Some(err.to_string());
                    self.suppress_layout_save = true;
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::OfflineCached,
                        text: format!(
                            "PostgreSQL config unavailable ({err}). Showing cached data in read-only mode."
                        ),
                    });
                } else if let DbBackend::DemoInMemory { reason, .. } = &mut self.db {
                    *reason = err.to_string();
                    self.suppress_layout_save = false;
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::Info,
                        text: format!("Demo mode (in-memory, QuickJS formulas active). {err}"),
                    });
                } else {
                    let banner = BannerMessage {
                        kind: BannerKind::Info,
                        text: format!("Demo mode (in-memory, QuickJS formulas active). {err}"),
                    };
                    self.fallback_to_demo(err.to_string(), banner, cx);
                }
                cx.notify();
                return;
            }
        };

        let source_label = config_source_label(&source);
        let cache_key = cache_key_for_database_url(&cfg.database_url);

        // Preserve hydrated_from_cache if we already displayed real cached data for this DB.
        let hydrated_from_cache = match &self.db {
            DbBackend::Connecting {
                cache_key: prev_key,
                hydrated_from_cache,
                ..
            } if prev_key == &cache_key => *hydrated_from_cache,
            DbBackend::Connected {
                cache_key: prev_key,
                ..
            } if prev_key == &cache_key => !self.active_table_name.is_empty(),
            _ => false,
        };

        let preferred_table = if hydrated_from_cache && !self.active_table_name.is_empty() {
            Some(self.active_table_name.clone())
        } else {
            None
        };

        self.db = DbBackend::Connecting {
            source_label: source_label.clone(),
            cache_key: cache_key.clone(),
            hydrated_from_cache,
            offline_error: None,
        };
        self.suppress_layout_save = true;
        self.loading_phase = if hydrated_from_cache {
            LoadingPhase::RevalidatingCache {
                source_label: source_label.clone(),
            }
        } else {
            LoadingPhase::ConnectingInitial {
                source_label: source_label.clone(),
            }
        };
        self.banner = None;
        cx.notify();

        let formula = self.formula.clone();
        let rx = self.tokio.spawn(async move {
            let store = PgStore::connect(&cfg.database_url).await?;
            store.run_migrations().await?;
            let core = Arc::new(CoreService::new(store, formula));
            let mut tables = core.list_tables().await?;
            if tables.is_empty() {
                core.store().seed_sample_tables().await?;
                tables = core.list_tables().await?;
            }
            let target_table = preferred_table
                .filter(|pref| tables.iter().any(|t| &t.name == pref))
                .or_else(|| tables.first().map(|t| t.name.clone()));

            // Eliminate serial RTTs: fetch the initial table (+ refs concurrently) and saved Dock
            // layout in parallel.
            let empty_refs = HashMap::new();
            let snapshot_fut = async {
                match &target_table {
                    Some(name) => core
                        .load_evaluated_snapshot_with_cache(name, &empty_refs)
                        .await
                        .map(Some),
                    None => Ok(None),
                }
            };
            let layout_fut = async {
                core.store()
                    .load_page_layout(DEFAULT_LAYOUT_NAME)
                    .await
                    .ok()
                    .flatten()
                    .map(|p| p.dock_state_json)
            };
            let (first_loaded_res, saved_layout) = tokio::join!(snapshot_fut, layout_fut);
            let first_loaded = first_loaded_res?;
            Ok::<_, CoreError>((core, tables, first_loaded, saved_layout))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.connect_seq != connect_seq {
                    return;
                }
                match res {
                    Ok(Ok((core, tables, first_loaded, saved_layout))) => {
                        let db_url = core.store().database_url().to_string();
                        let current_active = this.active_table_name.clone();
                        this.db = DbBackend::Connected {
                            core,
                            source_label: source_label.clone(),
                            cache_key: cache_key.clone(),
                        };
                        this.tables = tables;
                        this.loading_phase = LoadingPhase::Idle;

                        // Mark any pre-connect cached tables dirty and drop deleted tables.
                        for entry in this.table_cache.values_mut() {
                            entry.dirty = true;
                        }
                        this.prune_removed_tables_from_cache();

                        if let Some(loaded) = first_loaded {
                            this.record_loaded_into_cache(&loaded, true, cx);
                            let loaded_name = loaded.snapshot.schema.name.clone();
                            let user_switched_elsewhere = !current_active.is_empty()
                                && current_active != loaded_name
                                && this.tables.iter().any(|t| t.name == current_active);

                            if user_switched_elsewhere {
                                // User navigated to another cached table while PG was connecting;
                                // keep their selection and immediately revalidate that table.
                                this.revalidate_active_table_from_pg(window, cx);
                            } else {
                                let preserved = if current_active == loaded_name {
                                    Some(this.capture_view_state(cx))
                                } else {
                                    None
                                };
                                this.apply_loaded_snapshot(
                                    loaded.snapshot,
                                    loaded.ref_index,
                                    loaded.ref_schemas,
                                    preserved,
                                    cx,
                                );
                            }
                        } else {
                            this.schedule_disk_flush(None, true, cx);
                        }

                        if let Some(layout_json) = saved_layout {
                            if this.cached_layout.as_ref() != Some(&layout_json) {
                                this.restore_saved_layout(layout_json.clone(), window, cx);
                            }
                            this.cached_layout = Some(layout_json);
                        }
                        this.suppress_layout_save = false;
                        this.start_realtime_listener(db_url, window, cx);
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Info,
                            text: format!(
                                "Connected to PostgreSQL ({source_label}) · LISTEN/NOTIFY live sync active."
                            ),
                        });
                    }
                    Ok(Err(err)) => {
                        this.loading_phase = LoadingPhase::Idle;
                        this.live_sync_active = false;
                        if hydrated_from_cache {
                            this.db = DbBackend::Connecting {
                                source_label: source_label.clone(),
                                cache_key: cache_key.clone(),
                                hydrated_from_cache: true,
                                offline_error: Some(err.to_string()),
                            };
                            this.suppress_layout_save = true;
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::OfflineCached,
                                text: format!(
                                    "PostgreSQL unreachable ({err}). Showing cached data in read-only mode."
                                ),
                            });
                        } else {
                            let banner = BannerMessage {
                                kind: BannerKind::Warning,
                                text: format!(
                                    "PostgreSQL connection failed ({err}). Running in local Demo mode."
                                ),
                            };
                            this.fallback_to_demo(err.to_string(), banner, cx);
                        }
                    }
                    Err(_) => {
                        this.loading_phase = LoadingPhase::Idle;
                        this.live_sync_active = false;
                        if hydrated_from_cache {
                            this.db = DbBackend::Connecting {
                                source_label: source_label.clone(),
                                cache_key: cache_key.clone(),
                                hydrated_from_cache: true,
                                offline_error: Some("Background worker stopped.".to_string()),
                            };
                            this.suppress_layout_save = true;
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::OfflineCached,
                                text: "Background PostgreSQL worker stopped. Showing cached data in read-only mode.".to_string(),
                            });
                        } else {
                            let banner = BannerMessage {
                                kind: BannerKind::Error,
                                text: "Background PostgreSQL worker stopped unexpectedly. Running in local Demo mode.".to_string(),
                            };
                            this.fallback_to_demo(
                                "Background worker stopped".to_string(),
                                banner,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn revalidate_active_table_from_pg(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let DbBackend::Connected { core, .. } = &self.db else {
            return;
        };
        if self.active_table_name.is_empty() {
            return;
        }
        let core = core.clone();
        let active = self.active_table_name.clone();
        let target = active.clone();
        let load_seq = self.table_load_seq;
        let clean_refs = self.clean_cached_ref_snapshots(&active);
        self.loading_phase = LoadingPhase::RefreshingTable {
            table_name: active.clone(),
        };
        cx.notify();

        let rx = self.tokio.spawn(async move {
            core.load_evaluated_snapshot_with_cache(&active, &clean_refs)
                .await
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                let is_current =
                    this.table_load_seq == load_seq && this.active_table_name == target;
                if is_current {
                    this.loading_phase = LoadingPhase::Idle;
                }
                if let Ok(Ok(loaded)) = res {
                    this.record_loaded_into_cache(&loaded, true, cx);
                    if is_current {
                        let preserved = this.capture_view_state(cx);
                        this.apply_loaded_snapshot(
                            loaded.snapshot,
                            loaded.ref_index,
                            loaded.ref_schemas,
                            Some(preserved),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_realtime_listener(
        &mut self,
        database_url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut rx = self.tokio.spawn_realtime(database_url);
        self.live_sync_active = true;

        let task = cx.spawn_in(window, async move |weak, cx| {
            while let Some(event) = rx.recv().await {
                let alive = weak.update_in(cx, |this, window, cx| {
                    this.handle_realtime_event(event, window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
            let _ = weak.update(cx, |this, cx| {
                this.live_sync_active = false;
                cx.notify();
            });
        });

        self._realtime_task = Some(task);
    }

    fn reload_referenced_table_for_active(
        &mut self,
        ref_table: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let DbBackend::Connected { core, .. } = &self.db else {
            return;
        };
        let store = core.store().clone();
        let ref_name = ref_table.clone();
        let rx = self.tokio.spawn(async move {
            let (tables_res, ref_snap_res) = tokio::join!(
                store.list_tables(),
                store.load_table_snapshot(&ref_name)
            );
            Ok::<_, CoreError>((tables_res?, ref_snap_res?))
        });

        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Ok((tables, ref_snap))) = rx.await {
                let _ = weak.update(cx, |this, cx| {
                    this.tables = tables;
                    this.prune_removed_tables_from_cache();
                    this.table_cache.insert(
                        ref_table.clone(),
                        CachedTable {
                            snapshot: ref_snap,
                            dirty: false,
                        },
                    );
                    this.schedule_disk_flush(Some(ref_table.clone()), true, cx);

                    // If the active table still references `ref_table`, rebuild its RefTableIndex
                    // and re-evaluate formulas locally without re-fetching the active table!
                    let active_refs = this
                        .table_state
                        .read(cx)
                        .delegate()
                        .snapshot
                        .schema
                        .referenced_tables();
                    if active_refs.iter().any(|t| t == &ref_table) {
                        let mut ref_snaps = HashMap::new();
                        let mut ref_schemas = HashMap::new();
                        for rname in active_refs {
                            if let Some(entry) = this.table_cache.get(&rname) {
                                ref_schemas.insert(rname.clone(), entry.snapshot.schema.clone());
                                ref_snaps.insert(rname, entry.snapshot.clone());
                            }
                        }
                        let new_ref_index = RefTableIndex::from_snapshots(&ref_snaps);
                        let formula = this.formula.clone();
                        this.table_state.update(cx, |tbl, cx| {
                            let delegate = tbl.delegate_mut();
                            delegate.ref_index = new_ref_index;
                            for (k, v) in ref_schemas {
                                delegate.ref_schemas.insert(k, v);
                            }
                            if delegate.snapshot.schema.has_formula_columns() {
                                let _ = formula
                                    .evaluate_snapshot(&mut delegate.snapshot, &delegate.ref_index);
                            }
                            tbl.refresh(cx);
                        });
                        this.selection
                            .update(cx, |ch, cx| ch.notify_data_updated(cx));
                        this.mirror_active_snapshot_to_cache(false, cx);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn handle_realtime_event(
        &mut self,
        event: RealtimeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let DbBackend::Connected { core, .. } = &self.db else {
            return;
        };
        let core = core.clone();

        match event {
            RealtimeEvent::RowChanges {
                table,
                upserted_ids,
                deleted_ids,
                versions,
            } => {
                if table == self.active_table_name {
                    let load_seq = self.table_load_seq;
                    // 1. Apply deletions locally while capturing parent_ids for tree rollup recalc.
                    let (schema, ids_to_fetch, deleted_parents, fallback_sel) = {
                        let mut affected_parents = Vec::new();
                        let mut fetch_ids = Vec::new();
                        let current_sel = self.selection.read(cx).active_row_id();
                        let (schema, fallback_sel) = self.table_state.update(cx, |tbl, cx| {
                            let (schema, fallback_sel) = {
                                let snap = &mut tbl.delegate_mut().snapshot;
                                for &del_id in &deleted_ids {
                                    if let Some(row) = snap.row(del_id) {
                                        if let Some(pid) = row.parent_id {
                                            affected_parents.push(pid);
                                        }
                                        let _ = snap.remove_row_local(
                                            del_id,
                                            ChildDeletePolicy::Reparent,
                                        );
                                    }
                                }
                                for &uid in &upserted_ids {
                                    let incoming_ver =
                                        versions.get(&uid).copied().unwrap_or(i64::MAX);
                                    let already_applied = snap
                                        .row(uid)
                                        .is_some_and(|local| local.row_version >= incoming_ver);
                                    if !already_applied {
                                        fetch_ids.push(uid);
                                    }
                                }
                                let next_sel = if current_sel
                                    .is_some_and(|id| !snap.rows.contains_key(&id))
                                {
                                    Some(snap.visible_row(0).map(|v| v.row_id))
                                } else {
                                    None
                                };
                                (snap.schema.clone(), next_sel)
                            };
                            if !deleted_ids.is_empty() {
                                tbl.refresh(cx);
                            }
                            (schema, fallback_sel)
                        });
                        (schema, fetch_ids, affected_parents, fallback_sel)
                    };

                    if let Some(next_sel) = fallback_sel {
                        let active = self.active_table_name.clone();
                        self.selection.update(cx, |ch, cx| {
                            ch.set_selection(active, next_sel, cx);
                        });
                    }

                    if ids_to_fetch.is_empty() {
                        if !deleted_parents.is_empty() {
                            self.recompute_active_formulas_for(&deleted_parents, cx);
                        } else if !deleted_ids.is_empty() {
                            self.selection.update(cx, |ch, cx| ch.notify_data_updated(cx));
                        }
                        if !deleted_ids.is_empty() {
                            self.mirror_active_snapshot_to_cache(true, cx);
                        }
                        self.refresh_table_summaries(window, cx);
                        return;
                    }

                    // 2. Batch-fetch only the changed rows from PostgreSQL and incrementally recompute.
                    let store = core.store().clone();
                    let rx = self.tokio.spawn(async move {
                        let (rows_res, tables_res) = tokio::join!(
                            store.fetch_rows_by_ids(&schema, &ids_to_fetch),
                            store.list_tables()
                        );
                        Ok::<_, CoreError>((rows_res?, tables_res?))
                    });

                    cx.spawn_in(window, async move |weak, cx| {
                        let res = rx.await;
                        let _ = weak.update(cx, |this, cx| {
                            if let Ok(Ok((rows, tables))) = res {
                                this.tables = tables;
                                this.prune_removed_tables_from_cache();
                                if this.table_load_seq == load_seq
                                    && this.active_table_name == table
                                {
                                    let mut dirty_ids = deleted_parents;
                                    this.table_state.update(cx, |tbl, _| {
                                        let snap = &mut tbl.delegate_mut().snapshot;
                                        for row in rows {
                                            if let Some(prev_parent) =
                                                snap.row(row.id).and_then(|r| r.parent_id)
                                                && prev_parent != row.parent_id.unwrap_or(-1)
                                            {
                                                dirty_ids.push(prev_parent);
                                            }
                                            dirty_ids.push(row.id);
                                            snap.upsert_row(row);
                                        }
                                    });
                                    this.recompute_active_formulas_for(&dirty_ids, cx);
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&table) {
                                    entry.dirty = true;
                                }
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                } else {
                    // Mark the changed non-active table dirty in our in-memory cache.
                    if let Some(entry) = self.table_cache.get_mut(&table) {
                        entry.dirty = true;
                    }
                    // If the active table references `table`, reload ONLY the referenced table
                    // and re-evaluate active formulas locally.
                    let is_referenced = self
                        .table_state
                        .read(cx)
                        .delegate()
                        .snapshot
                        .schema
                        .referenced_tables()
                        .iter()
                        .any(|t| t == &table);
                    if is_referenced {
                        self.reload_referenced_table_for_active(table, window, cx);
                    } else {
                        self.refresh_table_summaries(window, cx);
                    }
                }
            }
            RealtimeEvent::SchemaChanged { table } => {
                if let Some(entry) = self.table_cache.get_mut(&table) {
                    entry.dirty = true;
                }
                if table == self.active_table_name {
                    let load_seq = self.table_load_seq;
                    let target = table.clone();
                    let preserved = self.capture_view_state(cx);
                    let clean_refs = self.clean_cached_ref_snapshots(&table);
                    let rx = self.tokio.spawn(async move {
                        let (tables_res, loaded_res) = tokio::join!(
                            core.list_tables(),
                            core.load_evaluated_snapshot_with_cache(&table, &clean_refs)
                        );
                        Ok::<_, CoreError>((tables_res?, loaded_res?))
                    });
                    cx.spawn_in(window, async move |weak, cx| {
                        if let Ok(Ok((tables, loaded))) = rx.await {
                            let _ = weak.update(cx, |this, cx| {
                                this.tables = tables;
                                this.prune_removed_tables_from_cache();
                                this.record_loaded_into_cache(&loaded, true, cx);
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
                                    this.banner = Some(BannerMessage {
                                        kind: BannerKind::Info,
                                        text: "Schema / formula updated live from PostgreSQL."
                                            .to_string(),
                                    });
                                }
                                cx.notify();
                            });
                        }
                    })
                    .detach();
                } else {
                    let is_referenced = self
                        .table_state
                        .read(cx)
                        .delegate()
                        .snapshot
                        .schema
                        .referenced_tables()
                        .iter()
                        .any(|t| t == &table);
                    if is_referenced {
                        self.reload_referenced_table_for_active(table, window, cx);
                    } else {
                        self.refresh_table_summaries(window, cx);
                    }
                }
            }
            RealtimeEvent::TablesChanged => {
                self.refresh_table_summaries(window, cx);
            }
            RealtimeEvent::Reconnected => {
                // Listener missed notifications while disconnected: invalidate all cached tables.
                for entry in self.table_cache.values_mut() {
                    entry.dirty = true;
                }
                let load_seq = self.table_load_seq;
                let active = self.active_table_name.clone();
                let target = active.clone();
                let preserved = self.capture_view_state(cx);
                let rx = self.tokio.spawn(async move {
                    let empty_refs = HashMap::new();
                    let tables_fut = core.list_tables();
                    let loaded_fut = async {
                        if !active.is_empty() {
                            core.load_evaluated_snapshot_with_cache(&active, &empty_refs)
                                .await
                                .map(Some)
                        } else {
                            Ok(None)
                        }
                    };
                    let (tables_res, loaded_res) = tokio::join!(tables_fut, loaded_fut);
                    Ok::<_, CoreError>((tables_res?, loaded_res?))
                });
                cx.spawn_in(window, async move |weak, cx| {
                    if let Ok(Ok((tables, loaded))) = rx.await {
                        let _ = weak.update(cx, |this, cx| {
                            this.tables = tables;
                            this.prune_removed_tables_from_cache();
                            if let Some(loaded) = loaded {
                                this.record_loaded_into_cache(&loaded, true, cx);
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
                            } else {
                                this.schedule_disk_flush(None, true, cx);
                            }
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Info,
                                text: "Live PostgreSQL listener reconnected and resynchronized."
                                    .to_string(),
                            });
                            cx.notify();
                        });
                    }
                })
                .detach();
            }
        }
    }

    fn refresh_table_summaries(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let DbBackend::Connected { core, .. } = &self.db else {
            return;
        };
        let core = core.clone();
        let rx = self.tokio.spawn(async move { core.list_tables().await });
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Ok(tables)) = rx.await {
                let _ = weak.update(cx, |this, cx| {
                    this.tables = tables;
                    this.prune_removed_tables_from_cache();
                    this.schedule_disk_flush(None, true, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Table Switching, Refresh & Seeding
    // -----------------------------------------------------------------------

    pub fn select_table(
        &mut self,
        table_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if table_name == self.active_table_name && !self.loading_phase.is_blocking_grid() {
            return;
        }

        // Preserve current active table in memory cache before switching away.
        self.stash_active_snapshot_into_cache(cx);

        self.cancel_active_edit(window, cx);
        self.filter_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
        });
        self.table_load_seq = self.table_load_seq.wrapping_add(1);
        let load_seq = self.table_load_seq;

        match &mut self.db {
            DbBackend::DemoInMemory { tables, .. } => {
                if let Some(mut snap) = tables.get(&table_name).cloned() {
                    let (ref_index, ref_schemas) = build_demo_refs_for(&snap.schema, tables);
                    if snap.schema.has_formula_columns() {
                        let _ = self.formula.evaluate_snapshot(&mut snap, &ref_index);
                        tables.insert(table_name.clone(), snap.clone());
                    }
                    self.apply_loaded_snapshot(snap, ref_index, ref_schemas, None, cx);
                    self.banner = None;
                    cx.notify();
                }
            }
            DbBackend::Connecting { cache_key, .. } => {
                let cache_key = cache_key.clone();
                let cached_snap = self
                    .table_cache
                    .get(&table_name)
                    .map(|c| c.snapshot.clone())
                    .or_else(|| {
                        self.disk_cache
                            .as_ref()
                            .and_then(|c| c.load_table(&cache_key, &table_name))
                            .map(|raw| raw.into_snapshot())
                    });

                if let Some(mut snap) = cached_snap {
                    let (ref_index, ref_schemas) = hydrate_refs_from_disk_cache(
                        &snap.schema,
                        self.disk_cache.as_ref(),
                        &cache_key,
                        &mut self.table_cache,
                    );
                    if snap.schema.has_formula_columns() {
                        let _ = self.formula.evaluate_snapshot(&mut snap, &ref_index);
                    }
                    self.table_cache.insert(
                        table_name.clone(),
                        CachedTable {
                            snapshot: snap.clone(),
                            dirty: true,
                        },
                    );
                    self.apply_loaded_snapshot(snap, ref_index, ref_schemas, None, cx);
                } else {
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::Info,
                        text: format!(
                            "Table `{table_name}` is not cached locally yet — waiting for PostgreSQL connection."
                        ),
                    });
                }
                cx.notify();
            }
            DbBackend::Connected {
                core, cache_key, ..
            } => {
                let core = core.clone();
                let cache_key = cache_key.clone();

                // Tier 1: Clean in-memory cache hit (including clean referenced tables) -> 0ms switch!
                let clean_hit = self.table_cache.get(&table_name).and_then(|entry| {
                    if entry.dirty {
                        return None;
                    }
                    let mut ref_snaps = HashMap::new();
                    let mut ref_schemas = HashMap::new();
                    for ref_name in entry.snapshot.schema.referenced_tables() {
                        if ref_name == table_name {
                            continue;
                        }
                        let ref_entry = self.table_cache.get(&ref_name)?;
                        if ref_entry.dirty {
                            return None;
                        }
                        ref_schemas.insert(ref_name.clone(), ref_entry.snapshot.schema.clone());
                        ref_snaps.insert(ref_name, ref_entry.snapshot.clone());
                    }
                    Some((
                        entry.snapshot.clone(),
                        RefTableIndex::from_snapshots(&ref_snaps),
                        ref_schemas,
                    ))
                });

                if let Some((mut snap, ref_index, ref_schemas)) = clean_hit {
                    if snap.schema.has_formula_columns() && snap.computed.is_empty() {
                        let _ = self.formula.evaluate_snapshot(&mut snap, &ref_index);
                        self.table_cache.insert(
                            table_name.clone(),
                            CachedTable {
                                snapshot: snap.clone(),
                                dirty: false,
                            },
                        );
                    }
                    self.loading_phase = LoadingPhase::Idle;
                    self.apply_loaded_snapshot(snap, ref_index, ref_schemas, None, cx);
                    self.banner = None;
                    self.schedule_disk_flush(None, true, cx);
                    cx.notify();
                    return;
                }

                // Tier 2: Dirty in-memory hit OR lazy disk-cache hit -> 0ms preview + background PG revalidation.
                let stale_preview = self
                    .table_cache
                    .get(&table_name)
                    .map(|c| c.snapshot.clone())
                    .or_else(|| {
                        self.disk_cache
                            .as_ref()
                            .and_then(|c| c.load_table(&cache_key, &table_name))
                            .map(|raw| raw.into_snapshot())
                    });

                let is_preview = if let Some(mut snap) = stale_preview {
                    let (ref_index, ref_schemas) = hydrate_refs_from_disk_cache(
                        &snap.schema,
                        self.disk_cache.as_ref(),
                        &cache_key,
                        &mut self.table_cache,
                    );
                    if snap.schema.has_formula_columns() {
                        let _ = self.formula.evaluate_snapshot(&mut snap, &ref_index);
                    }
                    self.apply_loaded_snapshot(snap, ref_index, ref_schemas, None, cx);
                    self.loading_phase = LoadingPhase::RefreshingTable {
                        table_name: table_name.clone(),
                    };
                    true
                } else {
                    // Tier 3: Complete cache miss -> blocking table skeleton + spinner until PG responds.
                    let display_name = self
                        .tables
                        .iter()
                        .find(|t| t.name == table_name)
                        .map(|t| t.display_name.clone())
                        .unwrap_or_else(|| table_name.clone());
                    let placeholder = empty_placeholder_snapshot(&table_name, &display_name);
                    self.apply_loaded_snapshot(
                        placeholder,
                        RefTableIndex::default(),
                        HashMap::new(),
                        None,
                        cx,
                    );
                    self.loading_phase = LoadingPhase::LoadingTable {
                        table_name: table_name.clone(),
                    };
                    false
                };

                self.banner = None;
                cx.notify();

                let clean_refs = self.clean_cached_ref_snapshots(&table_name);
                let name = table_name.clone();
                let rx = self.tokio.spawn(async move {
                    core.load_evaluated_snapshot_with_cache(&name, &clean_refs)
                        .await
                });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        let is_current = this.table_load_seq == load_seq;
                        if is_current {
                            this.loading_phase = LoadingPhase::Idle;
                        }
                        match res {
                            Ok(Ok(loaded)) => {
                                this.record_loaded_into_cache(&loaded, is_current, cx);
                                if is_current {
                                    let preserved =
                                        is_preview.then(|| this.capture_view_state(cx));
                                    this.apply_loaded_snapshot(
                                        loaded.snapshot,
                                        loaded.ref_index,
                                        loaded.ref_schemas,
                                        preserved,
                                        cx,
                                    );
                                    this.banner = None;
                                }
                            }
                            Ok(Err(err)) if is_current => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to load `{table_name}`: {err}"),
                                });
                            }
                            _ => {}
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    pub fn refresh_current_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.active_table_name.clone();
        let target = active.clone();
        let load_seq = self.table_load_seq;
        let preserved = self.capture_view_state(cx);
        match &self.db {
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                // Manual refresh forces a full re-read of the active table and its referenced tables.
                for entry in self.table_cache.values_mut() {
                    entry.dirty = true;
                }
                self.loading_phase = LoadingPhase::RefreshingTable {
                    table_name: if active.is_empty() {
                        "tables".to_string()
                    } else {
                        active.clone()
                    },
                };
                cx.notify();
                let rx = self.tokio.spawn(async move {
                    let empty_refs = HashMap::new();
                    let tables_fut = core.list_tables();
                    let loaded_fut = async {
                        if !active.is_empty() {
                            core.load_evaluated_snapshot_with_cache(&active, &empty_refs)
                                .await
                                .map(Some)
                        } else {
                            Ok(None)
                        }
                    };
                    let (tables_res, loaded_res) = tokio::join!(tables_fut, loaded_fut);
                    Ok::<_, CoreError>((tables_res?, loaded_res?))
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        let is_current =
                            this.table_load_seq == load_seq && this.active_table_name == target;
                        if is_current {
                            this.loading_phase = LoadingPhase::Idle;
                        }
                        match res {
                            Ok(Ok((tables, loaded))) => {
                                this.tables = tables;
                                this.prune_removed_tables_from_cache();
                                if let Some(loaded) = loaded {
                                    this.record_loaded_into_cache(&loaded, true, cx);
                                    if is_current {
                                        this.apply_loaded_snapshot(
                                            loaded.snapshot,
                                            loaded.ref_index,
                                            loaded.ref_schemas,
                                            Some(preserved),
                                            cx,
                                        );
                                        this.banner = None;
                                    }
                                } else {
                                    this.schedule_disk_flush(None, true, cx);
                                }
                            }
                            Ok(Err(err)) if is_current => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Refresh failed: {err}"),
                                });
                            }
                            _ => {}
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            DbBackend::Connecting { .. } | DbBackend::DemoInMemory { .. } => {
                self.connect_postgres(window, cx);
            }
        }
    }

    pub fn seed_pg_samples(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let DbBackend::Connected { core, .. } = &self.db else {
            return;
        };
        let core = core.clone();
        let active = self.active_table_name.clone();
        let target = active.clone();
        let load_seq = self.table_load_seq;
        self.loading_phase = LoadingPhase::Seeding {
            message: "Seeding sample tables into PostgreSQL...".to_string(),
        };
        cx.notify();

        let rx = self.tokio.spawn(async move {
            let created = core.store().seed_sample_tables().await?;
            let empty_refs = HashMap::new();
            let tables_fut = core.list_tables();
            let loaded_fut = async {
                if !active.is_empty() {
                    core.load_evaluated_snapshot_with_cache(&active, &empty_refs)
                        .await
                        .ok()
                } else {
                    None
                }
            };
            let (tables_res, loaded) = tokio::join!(tables_fut, loaded_fut);
            Ok::<_, CoreError>((created, tables_res?, loaded))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, _window, cx| {
                let is_current =
                    this.table_load_seq == load_seq && this.active_table_name == target;
                if is_current {
                    this.loading_phase = LoadingPhase::Idle;
                }
                match res {
                    Ok(Ok((created, tables, loaded))) => {
                        this.tables = tables;
                        for entry in this.table_cache.values_mut() {
                            entry.dirty = true;
                        }
                        this.prune_removed_tables_from_cache();
                        if let Some(loaded) = loaded {
                            this.record_loaded_into_cache(&loaded, true, cx);
                            if is_current {
                                this.apply_loaded_snapshot(
                                    loaded.snapshot,
                                    loaded.ref_index,
                                    loaded.ref_schemas,
                                    None,
                                    cx,
                                );
                            }
                        } else {
                            this.schedule_disk_flush(None, true, cx);
                        }
                        let msg = if created.is_empty() {
                            "Sample tables (`suppliers`, `todos`, `inventory`) verified & V0.2 formulas ensured.".to_string()
                        } else {
                            format!("Seeded sample tables: {}", created.join(", "))
                        };
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Info,
                            text: msg,
                        });
                    }
                    Ok(Err(err)) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: format!("Seed failed: {err}"),
                        });
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn seed_pg_stress_10k(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let DbBackend::Connected { core, .. } = &self.db else {
            self.select_table("inventory_bench_10k".to_string(), window, cx);
            return;
        };
        let core = core.clone();
        self.table_load_seq = self.table_load_seq.wrapping_add(1);
        let load_seq = self.table_load_seq;
        self.loading_phase = LoadingPhase::Seeding {
            message: "Seeding 10,000-row 4-level tree table into PostgreSQL...".to_string(),
        };
        self.banner = Some(BannerMessage {
            kind: BannerKind::Info,
            text: "Seeding 10,000-row 4-level tree table into PostgreSQL...".to_string(),
        });
        cx.notify();

        let rx = self.tokio.spawn(async move {
            let inserted = core
                .store()
                .seed_stress_table("inventory_bench_10k", 10_000)
                .await?;
            let empty_refs = HashMap::new();
            let (tables_res, loaded_res) = tokio::join!(
                core.list_tables(),
                core.load_evaluated_snapshot_with_cache("inventory_bench_10k", &empty_refs)
            );
            Ok::<_, CoreError>((inserted, tables_res?, loaded_res?))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, _window, cx| {
                let is_current = this.table_load_seq == load_seq;
                if is_current {
                    this.loading_phase = LoadingPhase::Idle;
                }
                match res {
                    Ok(Ok((inserted, tables, loaded))) => {
                        this.tables = tables;
                        this.record_loaded_into_cache(&loaded, true, cx);
                        if is_current {
                            this.apply_loaded_snapshot(
                                loaded.snapshot,
                                loaded.ref_index,
                                loaded.ref_schemas,
                                None,
                                cx,
                            );
                            let msg = if inserted == 0 {
                                "Loaded existing `inventory_bench_10k` table.".to_string()
                            } else {
                                format!(
                                    "Seeded and loaded {inserted} rows into `inventory_bench_10k`."
                                )
                            };
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Info,
                                text: msg,
                            });
                        }
                    }
                    Ok(Err(err)) if is_current => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: format!("10k stress seed failed: {err}"),
                        });
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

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
            id: snap
                .schema
                .column_by_name(name)
                .map(|c| c.id)
                .unwrap_or(-1),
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
                    if let Some(existing) =
                        snap.schema.columns.iter_mut().find(|c| c.name == name)
                    {
                        existing.display_name = display_name.clone();
                        existing.formula_expr = Some(formula_expr.clone());
                        existing.formula_version += 1;
                        existing.options.unit = unit.clone();
                    } else {
                        let next_id = snap
                            .schema
                            .columns
                            .iter()
                            .map(|c| c.id)
                            .max()
                            .unwrap_or(0)
                            + 1;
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
        let info = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let snap = &delegate.snapshot;
            let Some(visible) = snap.visible_row(row_ix) else {
                return;
            };
            let Some(col) = snap.schema.columns.get(col_ix) else {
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

    pub fn cancel_active_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_edit = self.table_state.update(cx, |table, cx| {
            let had = table.delegate_mut().active_edit.take().is_some();
            if had {
                cx.notify();
            }
            had
        });
        if had_edit {
            let handle = self.table_state.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    fn commit_active_text_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                patch.insert(col_name, new_value);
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
                next.values.insert(col_name, updated);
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
                self.banner = None;
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let store = core.store().clone();
                let target_table = schema.name.clone();
                let rx = self.tokio.spawn(async move {
                    store
                        .adjust_numeric(&schema, row_id, &col_name, delta, min_value, None)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        match res {
                            Ok(Ok(row)) => {
                                let rid = row.id;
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

    pub fn selected_row_id(&self, cx: &App) -> Option<RowId> {
        let table = self.table_state.read(cx);
        let row_ix = table
            .selected_cell()
            .map(|(r, _)| r)
            .or_else(|| table.selected_row());
        row_ix
            .and_then(|ix| table.delegate().snapshot.visible_row(ix).map(|v| v.row_id))
            .or_else(|| self.selection.read(cx).active_row_id())
    }

    pub fn add_row(
        &mut self,
        as_child_of_selected: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let (schema, parent_id, sort_order) = {
            let table = self.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            if snap.schema.name.is_empty() {
                return;
            }
            let parent_id = if snap.schema.tree_enabled && as_child_of_selected {
                self.selected_row_id(cx)
            } else if snap.schema.tree_enabled {
                self.selected_row_id(cx)
                    .and_then(|id| snap.row(id))
                    .and_then(|r| r.parent_id)
            } else {
                None
            };
            let sort_order = snap.next_sort_order_for_parent(parent_id);
            (snap.schema.clone(), parent_id, sort_order)
        };

        let mut values = BTreeMap::new();
        if let Some(primary) = schema.primary_column() {
            let label = if parent_id.is_some() {
                "New Child Item"
            } else {
                "New Item"
            };
            values.insert(primary.name.clone(), CellValue::Text(label.to_string()));
        }
        for col in &schema.columns {
            if values.contains_key(&col.name) || col.is_formula {
                continue;
            }
            match col.col_type {
                ColType::Boolean => {
                    values.insert(col.name.clone(), CellValue::Boolean(false));
                }
                ColType::SingleSelect => {
                    if let Some(first) = col.options.choices.first() {
                        values.insert(col.name.clone(), CellValue::Text(first.value.clone()));
                    }
                }
                ColType::Integer => {
                    values.insert(col.name.clone(), CellValue::Integer(0));
                }
                _ => {}
            }
        }

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory {
                tables,
                next_demo_id,
                ..
            } => {
                let id = *next_demo_id;
                *next_demo_id += 1;
                let now = Utc::now();
                let row = RowData {
                    id,
                    parent_id,
                    sort_order,
                    row_version: 1,
                    values,
                    created_at: now,
                    updated_at: now,
                };
                self.table_state.update(cx, |table, _| {
                    table.delegate_mut().snapshot.upsert_row(row);
                });
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &[id],
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(self.active_table_name.clone(), snap);
                self.tables = summarize_demo_tables(tables);
                self.selection.update(cx, |ch, cx| {
                    ch.set_selection(self.active_table_name.clone(), Some(id), cx);
                });
                self.banner = None;
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let store = core.store().clone();
                let target_table = schema.name.clone();
                let rx = self.tokio.spawn(async move {
                    store
                        .create_row(&schema, &values, parent_id, sort_order)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        match res {
                            Ok(Ok(row)) => {
                                let rid = row.id;
                                if let Some(sum) = this
                                    .tables
                                    .iter_mut()
                                    .find(|t| t.name == target_table)
                                {
                                    sum.row_count += 1;
                                }
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, _| {
                                        table.delegate_mut().snapshot.upsert_row(row);
                                    });
                                    this.recompute_active_formulas_for(&[rid], cx);
                                    this.selection.update(cx, |ch, cx| {
                                        ch.set_selection(
                                            this.active_table_name.clone(),
                                            Some(rid),
                                            cx,
                                        );
                                    });
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = None;
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Add row failed: {err}"),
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

    pub fn delete_row_with_policy(
        &mut self,
        row_id: RowId,
        policy: ChildDeletePolicy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let (schema, parent_before_delete) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            (
                snap.schema.clone(),
                snap.row(row_id).and_then(|r| r.parent_id),
            )
        };

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                let res = self.table_state.update(cx, |table, cx| {
                    let r = table
                        .delegate_mut()
                        .snapshot
                        .remove_row_local(row_id, policy);
                    if r.is_ok() {
                        table.refresh(cx);
                    }
                    r
                });
                match res {
                    Ok(_) => {
                        if let Some(pid) = parent_before_delete {
                            recompute_table_formulas(
                                &self.formula,
                                &self.table_state,
                                &self.selection,
                                &[pid],
                                cx,
                            );
                        }
                        let snap = self.table_state.read(cx).delegate().snapshot.clone();
                        let next_sel = snap.visible_row(0).map(|v| v.row_id);
                        tables.insert(self.active_table_name.clone(), snap);
                        self.tables = summarize_demo_tables(tables);
                        self.selection.update(cx, |ch, cx| {
                            ch.set_selection(self.active_table_name.clone(), next_sel, cx);
                        });
                        self.banner = None;
                    }
                    Err(CoreError::HasChildren {
                        row_id,
                        child_count,
                    }) => {
                        self.banner = Some(BannerMessage {
                            kind: BannerKind::ConfirmDeleteChildren { row_id },
                            text: format!(
                                "Row #{row_id} has {child_count} child row(s). Choose how to delete:"
                            ),
                        });
                    }
                    Err(err) => {
                        self.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: err.to_string(),
                        });
                    }
                }
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let store = core.store().clone();
                let target_table = schema.name.clone();
                let rx = self
                    .tokio
                    .spawn(async move { store.delete_row(&schema, row_id, policy).await });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        match res {
                            Ok(Ok(deleted)) => {
                                if let Some(sum) = this
                                    .tables
                                    .iter_mut()
                                    .find(|t| t.name == target_table)
                                {
                                    sum.row_count = (sum.row_count - deleted as i64).max(0);
                                }
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let _ = table
                                            .delegate_mut()
                                            .snapshot
                                            .remove_row_local(row_id, policy);
                                        table.refresh(cx);
                                    });
                                    if let Some(pid) = parent_before_delete {
                                        this.recompute_active_formulas_for(&[pid], cx);
                                    }
                                    let next_sel = this
                                        .table_state
                                        .read(cx)
                                        .delegate()
                                        .snapshot
                                        .visible_row(0)
                                        .map(|v| v.row_id);
                                    this.selection.update(cx, |ch, cx| {
                                        ch.set_selection(
                                            this.active_table_name.clone(),
                                            next_sel,
                                            cx,
                                        );
                                    });
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&target_table)
                                {
                                    entry.dirty = true;
                                }
                                this.banner = None;
                            }
                            Ok(Err(CoreError::HasChildren {
                                row_id,
                                child_count,
                            })) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::ConfirmDeleteChildren { row_id },
                                    text: format!(
                                        "Row #{row_id} has {child_count} child row(s). Choose how to delete:"
                                    ),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Delete failed: {err}"),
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
    // Grid Action Dispatch (invoked from TreeGridPanel)
    // -----------------------------------------------------------------------

    pub fn handle_start_edit_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.table_state.read(cx).delegate().is_editing() {
            return;
        }
        if let Some((row_ix, col_ix)) = self.table_state.read(cx).selected_cell() {
            self.begin_edit_at(row_ix, col_ix, window, cx);
        }
    }

    pub fn handle_toggle_expand_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.table_state.read(cx).delegate().is_editing() {
            return;
        }
        let selected = self.table_state.read(cx).selected_cell();
        if let Some((row_ix, col_ix)) = selected {
            let cell_info = {
                let snap = &self.table_state.read(cx).delegate().snapshot;
                let vis = snap.visible_row(row_ix).cloned();
                let col = snap.schema.columns.get(col_ix).cloned();
                vis.zip(col).map(|(v, c)| {
                    let val = snap.cell_value(v.row_id, &c).clone();
                    (v, c, val)
                })
            };
            if let Some((vis, col, val)) = cell_info {
                if col.col_type == ColType::Boolean && !col.is_formula {
                    let next = !matches!(val, CellValue::Boolean(true));
                    self.commit_cell_value(
                        vis.row_id,
                        col.name,
                        CellValue::Boolean(next),
                        window,
                        cx,
                    );
                } else if vis.has_children {
                    self.table_state.update(cx, |table, cx| {
                        table.delegate_mut().snapshot.toggle_expand(vis.row_id);
                        table.refresh(cx);
                    });
                    cx.notify();
                }
            }
        }
    }

    pub fn handle_delete_selected_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(row_id) = self.selected_row_id(cx) {
            self.delete_row_with_policy(row_id, ChildDeletePolicy::Reject, window, cx);
        }
    }

    // -----------------------------------------------------------------------
    // Tree Node Movement & Reordering (Up / Down / Indent / Outdent / Reparent)
    // -----------------------------------------------------------------------

    pub fn move_selected_row_vertical(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let Some(row_id) = self.selected_row_id(cx) else {
            return;
        };

        let move_info = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            if !snap.schema.tree_enabled {
                return;
            }
            let Some(row) = snap.row(row_id) else {
                return;
            };
            let parent_id = row.parent_id;
            let siblings = snap.siblings_of(parent_id);
            let Some(pos) = siblings.iter().position(|&id| id == row_id) else {
                return;
            };
            let target_pos = (pos as isize + delta).clamp(0, siblings.len().saturating_sub(1) as isize) as usize;
            if target_pos == pos {
                return;
            }
            let without_self: Vec<RowId> = siblings.into_iter().filter(|&id| id != row_id).collect();
            let after_sibling = if target_pos == 0 {
                None
            } else {
                without_self.get(target_pos - 1).copied()
            };
            let had_col_sort = snap.sort.is_some();
            (parent_id, after_sibling, had_col_sort)
        };

        let (parent_id, after_sibling, had_col_sort) = move_info;
        if had_col_sort {
            self.table_state.update(cx, |table, cx| {
                table.delegate_mut().snapshot.set_sort(None);
                table.refresh(cx);
            });
        }
        self.execute_move_row(row_id, parent_id, after_sibling, window, cx);
    }

    pub fn indent_selected_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let Some(row_id) = self.selected_row_id(cx) else {
            return;
        };
        let target = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            if !snap.schema.tree_enabled {
                return;
            }
            let Some(row) = snap.row(row_id) else {
                return;
            };
            let siblings = snap.siblings_of(row.parent_id);
            let Some(pos) = siblings.iter().position(|&id| id == row_id) else {
                return;
            };
            if pos == 0 {
                None
            } else {
                let new_parent = siblings[pos - 1];
                let last_child = snap.siblings_of(Some(new_parent)).last().copied();
                Some((Some(new_parent), last_child))
            }
        };
        match target {
            Some((new_parent, after_sibling)) => {
                self.execute_move_row(row_id, new_parent, after_sibling, window, cx);
            }
            None => {
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: "Cannot indent: row is already the first sibling at this level."
                        .to_string(),
                });
                cx.notify();
            }
        }
    }

    pub fn outdent_selected_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let Some(row_id) = self.selected_row_id(cx) else {
            return;
        };
        let target = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            if !snap.schema.tree_enabled {
                return;
            }
            let Some(row) = snap.row(row_id) else {
                return;
            };
            let Some(parent_id) = row.parent_id else {
                return;
            };
            let grandparent_id = snap.row(parent_id).and_then(|p| p.parent_id);
            (grandparent_id, Some(parent_id))
        };
        self.execute_move_row(row_id, target.0, target.1, window, cx);
    }

    pub fn reparent_row(
        &mut self,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) {
            return;
        }
        let after_sibling = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            if !snap.schema.tree_enabled {
                return;
            }
            if snap.row(row_id).map(|r| r.parent_id) == Some(new_parent_id) {
                return;
            }
            snap.siblings_of(new_parent_id)
                .into_iter()
                .rfind(|&id| id != row_id)
        };
        self.execute_move_row(row_id, new_parent_id, after_sibling, window, cx);
    }

    fn execute_move_row(
        &mut self,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        after_sibling: Option<RowId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let plan_res = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            let old_parent_id = snap.row(row_id).and_then(|r| r.parent_id);
            snap.plan_move_row(row_id, new_parent_id, after_sibling)
                .map(|plan| (old_parent_id, plan))
        };

        let (old_parent_id, plan) = match plan_res {
            Ok(pair) => pair,
            Err(err) => {
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Error,
                    text: format!("Cannot move row #{row_id}: {err}"),
                });
                cx.notify();
                return;
            }
        };

        let mut recompute_ids = vec![row_id];
        if let Some(old_pid) = old_parent_id {
            recompute_ids.push(old_pid);
        }
        if let Some(new_pid) = new_parent_id {
            recompute_ids.push(new_pid);
        }

        let active_table = self.active_table_name.clone();

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                let apply_res = self.table_state.update(cx, |table, cx| {
                    let res = table
                        .delegate_mut()
                        .snapshot
                        .apply_move_local(row_id, new_parent_id, &plan);
                    if res.is_ok() {
                        table.refresh(cx);
                    }
                    res
                });
                if let Err(err) = apply_res {
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::Error,
                        text: format!("Cannot move row #{row_id}: {err}"),
                    });
                    cx.notify();
                    return;
                }
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &recompute_ids,
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(active_table, snap);
                self.select_row_by_id(row_id, cx);
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let plan_clone = plan.clone();
                let table_name = active_table.clone();
                let rx = self.tokio.spawn(async move {
                    core.move_node_with_rebalance(&table_name, row_id, new_parent_id, &plan_clone)
                        .await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(updated_row)) => {
                                if this.active_table_name == active_table {
                                    this.table_state.update(cx, |table, cx| {
                                        let snap = &mut table.delegate_mut().snapshot;
                                        let _ = snap.apply_move_local(row_id, new_parent_id, &plan);
                                        snap.upsert_row(updated_row);
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&recompute_ids, cx);
                                    this.mirror_active_snapshot_to_cache(false, cx);
                                    this.select_row_by_id(row_id, cx);
                                }
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to move row #{row_id}: {err}"),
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

    fn select_row_by_id(&mut self, row_id: RowId, cx: &mut Context<Self>) {
        let vis_ix = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .tree
            .visible_rows
            .iter()
            .position(|vr| vr.row_id == row_id);
        if let Some(ix) = vis_ix {
            self.table_state.update(cx, |table, cx| {
                table.set_selected_row(ix, cx);
            });
            self.sync_selection_from_row_ix(Some(ix), cx);
        }
    }

    // -----------------------------------------------------------------------
    // Schema DDL Sheets (Create Table / Add & Drop Columns / Drop Table) & PG Config
    // -----------------------------------------------------------------------

    pub fn open_create_table_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let default_ref = self.tables.first().map(|t| t.name.clone());
        let form = CreateTableForm::new(default_ref, window, cx);
        self.active_sheet = Some(ActiveSheet::CreateTable(form));
        cx.notify();
    }

    pub fn open_manage_columns_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        if self.active_table_name.is_empty() {
            return;
        }
        let default_ref = self
            .tables
            .iter()
            .find(|t| t.name != self.active_table_name)
            .or_else(|| self.tables.first())
            .map(|t| t.name.clone());
        let form = ManageColumnsForm::new(default_ref, window, cx);
        self.active_sheet = Some(ActiveSheet::ManageColumns(form));
        cx.notify();
    }

    pub fn open_connection_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current_url = match &self.db {
            DbBackend::Connected { core, .. } => Some(core.store().database_url().to_string()),
            _ => self.url_override.clone(),
        };
        let form = ConnectionForm::new(current_url.as_deref(), window, cx);
        self.active_sheet = Some(ActiveSheet::ConnectionSettings(form));
        cx.notify();
    }

    pub fn close_sheet(&mut self, cx: &mut Context<Self>) {
        self.active_sheet = None;
        cx.notify();
    }

    fn submit_create_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            DbBackend::DemoInMemory { tables, .. } => {
                let next_table_id = tables.values().map(|s| s.schema.id).max().unwrap_or(0) + 1;
                let mut columns = Vec::with_capacity(def.columns.len());
                let mut primary_col_id = None;
                for (idx, col) in def.columns.iter().enumerate() {
                    let cid = (next_table_id * 100) + (idx as i64) + 1;
                    if def.primary_column_name.as_deref() == Some(col.name.as_str())
                        || primary_col_id.is_none()
                    {
                        primary_col_id = Some(cid);
                    }
                    columns.push(ColumnSchema {
                        id: cid,
                        table_id: next_table_id,
                        name: col.name.clone(),
                        display_name: col.display_name.clone(),
                        col_type: col.col_type,
                        is_formula: col.is_formula,
                        formula_expr: col.formula_expr.clone(),
                        formula_version: 1,
                        options: col.options.clone(),
                        width_px: col.width_px,
                        position: idx as i32,
                    });
                }
                let schema = TableSchema {
                    id: next_table_id,
                    name: def.name.clone(),
                    display_name: def.display_name.clone(),
                    tree_enabled: def.tree_enabled,
                    primary_col_id,
                    columns,
                };
                let snap = TableSnapshot::new(schema, Vec::new());
                let new_name = def.name.clone();
                tables.insert(new_name.clone(), snap);
                self.tables = summarize_demo_tables(tables);
                self.active_sheet = None;
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("Created table `{new_name}` (Demo mode)."),
                });
                self.select_table(new_name, window, cx);
            }
            DbBackend::Connected { core, .. } => {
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
                                    text: format!("Created PostgreSQL table `{new_name}`."),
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

    fn submit_add_column(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let built = match &self.active_sheet {
            Some(ActiveSheet::ManageColumns(form)) => form.build_column_def(cx),
            _ => return,
        };
        let def: NewColumnDef = match built {
            Ok(d) => d,
            Err(msg) => {
                if let Some(ActiveSheet::ManageColumns(form)) = &mut self.active_sheet {
                    form.error = Some(msg);
                }
                cx.notify();
                return;
            }
        };

        let active_table = self.active_table_name.clone();
        let preserved = self.capture_view_state(cx);
        let clean_refs = self.clean_cached_ref_snapshots(&active_table);

        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                let exists = self
                    .table_state
                    .read(cx)
                    .delegate()
                    .snapshot
                    .schema
                    .column_by_name(&def.name)
                    .is_some();
                if exists {
                    if let Some(ActiveSheet::ManageColumns(form)) = &mut self.active_sheet {
                        form.error = Some(format!("Column `{}` already exists.", def.name));
                    }
                    cx.notify();
                    return;
                }
                let col_name = def.name.clone();
                let new_schema_for_refs = self.table_state.update(cx, |table, _cx| {
                    let delegate = table.delegate_mut();
                    let next_id = delegate
                        .snapshot
                        .schema
                        .columns
                        .iter()
                        .map(|c| c.id)
                        .max()
                        .unwrap_or(0)
                        + 1;
                    let next_pos = delegate.snapshot.schema.columns.len() as i32;
                    let col = ColumnSchema {
                        id: next_id,
                        table_id: delegate.snapshot.schema.id,
                        name: def.name.clone(),
                        display_name: def.display_name.clone(),
                        col_type: def.col_type,
                        is_formula: false,
                        formula_expr: None,
                        formula_version: 1,
                        options: def.options.clone(),
                        width_px: def.width_px,
                        position: next_pos,
                    };
                    delegate.snapshot.add_column_local(col);
                    delegate.snapshot.schema.clone()
                });
                let (ref_index, ref_schemas) = build_demo_refs_for(&new_schema_for_refs, tables);
                self.table_state.update(cx, |table, cx| {
                    let delegate = table.delegate_mut();
                    delegate.ref_index = ref_index;
                    delegate.ref_schemas = ref_schemas;
                    table.refresh(cx);
                });
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(active_table, snap);
                self.selection
                    .update(cx, |ch, cx| ch.notify_data_updated(cx));
                self.active_sheet = None;
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("Added column `{col_name}` (Demo mode)."),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                if let Some(ActiveSheet::ManageColumns(form)) = &mut self.active_sheet {
                    form.error = None;
                    form.submitting = true;
                }
                cx.notify();

                let core = core.clone();
                let col_name = def.name.clone();
                let target = active_table.clone();
                let load_seq = self.table_load_seq;
                let rx = self.tokio.spawn(async move {
                    core.add_column(&active_table, &def).await?;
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
                                this.active_sheet = None;
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("Added column `{col_name}` to `{target}`."),
                                });
                            }
                            Ok(Err(err)) => {
                                if let Some(ActiveSheet::ManageColumns(form)) =
                                    &mut this.active_sheet
                                {
                                    form.submitting = false;
                                    form.error = Some(err.to_string());
                                }
                            }
                            Err(_) => {
                                if let Some(ActiveSheet::ManageColumns(form)) =
                                    &mut this.active_sheet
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

    pub fn drop_column(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), CoreError> {
        if !self.guard_writable(cx) {
            return Err(CoreError::ConstraintViolation(
                "Read-only mode while connecting to PostgreSQL".to_string(),
            ));
        }

        let active_table = self.active_table_name.clone();
        let preserved = self.capture_view_state(cx);
        let clean_refs = self.clean_cached_ref_snapshots(&active_table);

        match &mut self.db {
            DbBackend::Connecting { .. } => Err(CoreError::ConstraintViolation(
                "Read-only mode while connecting to PostgreSQL".to_string(),
            )),
            DbBackend::DemoInMemory { tables, .. } => {
                let formula = self.formula.clone();
                let res = self.table_state.update(cx, |table, cx| {
                    let delegate = table.delegate_mut();
                    delegate.active_edit = None;
                    let r = delegate.snapshot.drop_column_local(&col_name);
                    if r.is_ok() {
                        if delegate.snapshot.schema.has_formula_columns() {
                            let _ = formula
                                .evaluate_snapshot(&mut delegate.snapshot, &delegate.ref_index);
                        }
                        table.refresh(cx);
                    }
                    r
                });
                res?;
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(active_table, snap);
                self.selection
                    .update(cx, |ch, cx| ch.notify_data_updated(cx));
                if let Some(ActiveSheet::ManageColumns(form)) = &mut self.active_sheet {
                    form.pending_drop_col = None;
                    form.error = None;
                }
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("Removed column `{col_name}` (Demo mode)."),
                });
                cx.notify();
                Ok(())
            }
            DbBackend::Connected { core, .. } => {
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
                                if let Some(ActiveSheet::ManageColumns(form)) =
                                    &mut this.active_sheet
                                {
                                    form.pending_drop_col = None;
                                    form.error = None;
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("Removed column `{col_name}` from `{target}`."),
                                });
                            }
                            Ok(Err(err)) => {
                                if let Some(ActiveSheet::ManageColumns(form)) =
                                    &mut this.active_sheet
                                {
                                    form.error = Some(err.to_string());
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to drop column `{col_name}`: {err}"),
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

    fn request_drop_table(&mut self, table_name: String, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        if self.tables.len() <= 1 {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Warning,
                text: "Cannot delete the last remaining table. Create another table first."
                    .to_string(),
            });
            cx.notify();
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

    fn confirm_drop_table(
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
            DbBackend::DemoInMemory { tables, .. } => {
                if tables.len() <= 1 {
                    return;
                }
                tables.remove(&table_name);
                self.tables = summarize_demo_tables(tables);
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("Deleted table `{table_name}` (Demo mode)."),
                });
                if let Some(next) = self.tables.first().map(|t| t.name.clone()) {
                    self.select_table(next, window, cx);
                } else {
                    cx.notify();
                }
            }
            DbBackend::Connected { core, .. } => {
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
                                this.prune_removed_tables_from_cache();
                                this.schedule_disk_flush(None, true, cx);
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("Deleted table `{table_name}` from PostgreSQL."),
                                });
                                if this.active_table_name == table_name
                                    && let Some(next) = this.tables.first().map(|t| t.name.clone())
                                {
                                    this.select_table(next, window, cx);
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

    fn submit_connection_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_url = match &self.active_sheet {
            Some(ActiveSheet::ConnectionSettings(form)) => {
                form.url_input.read(cx).value().trim().to_string()
            }
            _ => return,
        };
        let cfg = TeabloomConfig {
            database_url: raw_url,
        };
        let validated_url = match cfg.validate() {
            Ok(u) => u,
            Err(err) => {
                if let Some(ActiveSheet::ConnectionSettings(form)) = &mut self.active_sheet {
                    form.error = Some(err.to_string());
                    form.status = None;
                }
                cx.notify();
                return;
            }
        };

        if let Some(ActiveSheet::ConnectionSettings(form)) = &mut self.active_sheet {
            form.testing = true;
            form.error = None;
            form.status = Some("Testing PostgreSQL connection...".to_string());
        }
        cx.notify();

        let test_url = validated_url.clone();
        let rx = self.tokio.spawn(async move {
            let store = PgStore::connect(&test_url).await?;
            // Lightweight round-trip check before persisting credentials.
            store.run_migrations().await?;
            Ok::<_, CoreError>(())
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                match res {
                    Ok(Ok(())) => {
                        let save_cfg = TeabloomConfig {
                            database_url: validated_url.clone(),
                        };
                        match save_cfg.save_to_default_path() {
                            Ok(saved_path) => {
                                this.url_override = Some(validated_url);
                                this.table_cache.clear();
                                this.active_sheet = None;
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!(
                                        "Saved PostgreSQL config to {}. Connecting...",
                                        saved_path.display()
                                    ),
                                });
                                this.connect_postgres(window, cx);
                            }
                            Err(err) => {
                                if let Some(ActiveSheet::ConnectionSettings(form)) =
                                    &mut this.active_sheet
                                {
                                    form.testing = false;
                                    form.status = None;
                                    form.error = Some(format!(
                                        "Connection succeeded, but saving config.toml failed: {err}"
                                    ));
                                }
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        if let Some(ActiveSheet::ConnectionSettings(form)) = &mut this.active_sheet
                        {
                            form.testing = false;
                            form.status = None;
                            form.error = Some(format!("Connection failed: {err}"));
                        }
                    }
                    Err(_) => {
                        if let Some(ActiveSheet::ConnectionSettings(form)) = &mut this.active_sheet
                        {
                            form.testing = false;
                            form.status = None;
                            form.error = Some("Background connection check stopped.".to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let is_pg = matches!(self.db, DbBackend::Connected { .. });
        let is_connecting = matches!(
            self.loading_phase,
            LoadingPhase::ConnectingInitial { .. } | LoadingPhase::RevalidatingCache { .. }
        );
        let is_offline_cached = matches!(
            self.db,
            DbBackend::Connecting {
                offline_error: Some(_),
                ..
            }
        );
        let is_seeding = matches!(self.loading_phase, LoadingPhase::Seeding { .. });
        let is_refreshing = matches!(
            self.loading_phase,
            LoadingPhase::ConnectingInitial { .. }
                | LoadingPhase::RevalidatingCache { .. }
                | LoadingPhase::RefreshingTable { .. }
        );
        let show_sidebar_skeleton =
            matches!(self.loading_phase, LoadingPhase::ConnectingInitial { .. })
                && self.tables.is_empty();

        let status_dot = if is_pg {
            hsla(142.0 / 360.0, 0.72, 0.45, 1.0)
        } else if is_offline_cached {
            hsla(0.0, 0.78, 0.55, 1.0)
        } else {
            hsla(38.0 / 360.0, 0.90, 0.50, 1.0)
        };
        let status_label = match (&self.db, &self.loading_phase) {
            (_, LoadingPhase::ConnectingInitial { .. }) => "Connecting to PG...",
            (_, LoadingPhase::RevalidatingCache { .. }) => "Syncing PG (Cached)...",
            (
                DbBackend::Connecting {
                    offline_error: Some(_),
                    ..
                },
                _,
            ) => "Offline (Cached · RO)",
            (DbBackend::Connecting { .. }, _) => "Connecting to PG...",
            (DbBackend::Connected { .. }, LoadingPhase::Seeding { .. }) => "Seeding PostgreSQL...",
            (DbBackend::Connected { .. }, _) => {
                if self.live_sync_active {
                    "PG Live (LISTEN/NOTIFY)"
                } else {
                    "PostgreSQL Connected"
                }
            }
            (DbBackend::DemoInMemory { .. }, _) => "Demo Mode (QuickJS)",
        };

        v_flex()
            .w(px(224.0))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                v_flex()
                    .px_3()
                    .py_3()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Teabloom"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(concat!("v", env!("CARGO_PKG_VERSION"))),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(if is_connecting || is_seeding {
                                Spinner::new()
                                    .xsmall()
                                    .color(theme.primary)
                                    .into_any_element()
                            } else {
                                div()
                                    .w(px(8.0))
                                    .h(px(8.0))
                                    .rounded_full()
                                    .bg(status_dot)
                                    .into_any_element()
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(status_label),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .p_2()
                    .gap_1()
                    .child(
                        h_flex()
                            .px_2()
                            .py_1()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child("TABLES"),
                            )
                            .child(
                                Button::new("btn-new-table")
                                    .xsmall()
                                    .ghost()
                                    .disabled(self.is_read_only() || is_connecting)
                                    .label("+ New")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_create_table_sheet(window, cx);
                                    })),
                            ),
                    )
                    .when(show_sidebar_skeleton, |el| {
                        el.children((0..5).map(|i| {
                            let width = match i % 3 {
                                0 => px(112.0),
                                1 => px(88.0),
                                _ => px(130.0),
                            };
                            h_flex()
                                .w_full()
                                .px_2()
                                .py(px(7.0))
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(Skeleton::new().w(px(14.0)).h(px(14.0)).rounded(px(3.0)))
                                        .child(Skeleton::new().w(width).h(px(12.0)).rounded(px(4.0))),
                                )
                                .child(
                                    Skeleton::new()
                                        .secondary()
                                        .w(px(22.0))
                                        .h(px(10.0))
                                        .rounded(px(3.0)),
                                )
                        }))
                    })
                    .when(!show_sidebar_skeleton, |el| {
                        el.children(self.tables.iter().map(|tbl| {
                            let is_active = tbl.name == self.active_table_name;
                            let is_tbl_loading = match &self.loading_phase {
                                LoadingPhase::LoadingTable { table_name }
                                | LoadingPhase::RefreshingTable { table_name } => {
                                    table_name == &tbl.name
                                }
                                LoadingPhase::RevalidatingCache { .. } => is_active,
                                _ => false,
                            };
                            let tbl_name = tbl.name.clone();
                            h_flex()
                                .id(("sidebar-table", tbl.id as usize))
                                .w_full()
                                .px_2()
                                .py(px(6.0))
                                .rounded(px(6.0))
                                .items_center()
                                .justify_between()
                                .cursor_pointer()
                                .bg(if is_active {
                                    theme.secondary
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .hover(|s| s.bg(theme.secondary.opacity(0.7)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_table(tbl_name.clone(), window, cx);
                                }))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .min_w_0()
                                        .child(
                                            Icon::new(if tbl.tree_enabled {
                                                IconName::Folder
                                            } else {
                                                IconName::Inbox
                                            })
                                            .size(px(14.0))
                                            .text_color(if is_active {
                                                theme.foreground
                                            } else {
                                                theme.muted_foreground
                                            }),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_color(theme.foreground)
                                                .child(tbl.display_name.clone()),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .when(is_tbl_loading, |row_el| {
                                            row_el.child(
                                                Spinner::new()
                                                    .xsmall()
                                                    .color(theme.muted_foreground),
                                            )
                                        })
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(tbl.row_count.to_string()),
                                        ),
                                )
                        }))
                    }),
            )
            .child(
                v_flex()
                    .p_2()
                    .gap_1()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("btn-db-settings")
                            .small()
                            .ghost()
                            .label("Database Connection")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_connection_sheet(window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-refresh")
                            .small()
                            .ghost()
                            .loading(is_refreshing)
                            .label(if is_pg {
                                "Refresh Tables"
                            } else if is_connecting {
                                "Connecting..."
                            } else {
                                "Retry PG Connect"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_current_table(window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-reset-layout")
                            .small()
                            .ghost()
                            .label("Reset Dock Layout")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.reset_dock_layout(window, cx);
                            })),
                    )
                    .when(is_pg, |el| {
                        let dev_open = self.dev_tools_open || self.tables.is_empty();
                        el.child(
                            Button::new("btn-toggle-dev-tools")
                                .xsmall()
                                .ghost()
                                .label(if dev_open {
                                    "Dev Tools ▾"
                                } else {
                                    "Dev Tools ▸"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.dev_tools_open = !this.dev_tools_open;
                                    cx.notify();
                                })),
                        )
                        .when(dev_open, |sub| {
                            sub.child(
                                Button::new("btn-seed-samples")
                                    .small()
                                    .ghost()
                                    .disabled(is_seeding)
                                    .loading(is_seeding)
                                    .label("Seed Sample Tables")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.seed_pg_samples(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-seed-10k")
                                    .small()
                                    .ghost()
                                    .disabled(is_seeding)
                                    .loading(is_seeding)
                                    .label("Seed 10k Stress Table")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.seed_pg_stress_10k(window, cx);
                                    })),
                            )
                        })
                    }),
            )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (title, tree_enabled, visible, total, formula_count) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            (
                snap.schema.display_name.clone(),
                snap.schema.tree_enabled,
                snap.visible_count(),
                snap.total_rows(),
                snap.schema.columns.iter().filter(|c| c.is_formula).count(),
            )
        };
        let has_selected = self.selected_row_id(cx).is_some();
        let is_read_only = self.is_read_only();
        let is_blocking = self.loading_phase.is_blocking_grid();
        let write_disabled = is_read_only || is_blocking;
        let phase_badge = self.loading_phase.short_label();

        h_flex()
            .w_full()
            .px_3()
            .py_2()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_base()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(title),
                    )
                    .when(!is_blocking, |el| {
                        el.child(
                            div()
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(theme.secondary)
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("{visible} / {total} rows")),
                        )
                    })
                    .when(formula_count > 0 && !is_blocking, |el| {
                        el.child(
                            div()
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(hsla(215.0 / 360.0, 0.80, 0.55, 0.14))
                                .text_xs()
                                .text_color(hsla(215.0 / 360.0, 0.75, 0.42, 1.0))
                                .child(format!("ƒ {formula_count} formula")),
                        )
                    })
                    .when(is_read_only && !is_blocking, |el| {
                        el.child(
                            div()
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(hsla(38.0 / 360.0, 0.90, 0.50, 0.14))
                                .text_xs()
                                .text_color(hsla(38.0 / 360.0, 0.80, 0.36, 1.0))
                                .child("Read-only (cached)"),
                        )
                    })
                    .when_some(phase_badge, |el, label| {
                        el.child(
                            h_flex()
                                .px_2()
                                .py(px(2.0))
                                .gap_1()
                                .items_center()
                                .rounded(px(4.0))
                                .bg(theme.secondary)
                                .child(Spinner::new().xsmall().color(theme.primary))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(label),
                                ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(220.0))
                            .child(Input::new(&self.filter_input).small().disabled(is_blocking)),
                    )
                    .when(tree_enabled && !is_blocking, |el| {
                        el.child(
                            Button::new("btn-expand-all")
                                .small()
                                .ghost()
                                .label("Expand")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.table_state.update(cx, |table, cx| {
                                        table.delegate_mut().snapshot.expand_all();
                                        table.refresh(cx);
                                    });
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("btn-collapse-all")
                                .small()
                                .ghost()
                                .label("Collapse")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.table_state.update(cx, |table, cx| {
                                        table.delegate_mut().snapshot.collapse_all();
                                        table.refresh(cx);
                                    });
                                    cx.notify();
                                })),
                        )
                    })
                    .when(tree_enabled && has_selected && !is_blocking, |el| {
                        el.child(
                            Button::new("btn-move-up")
                                .small()
                                .ghost()
                                .disabled(write_disabled)
                                .label("↑")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.move_selected_row_vertical(-1, window, cx);
                                })),
                        )
                        .child(
                            Button::new("btn-move-down")
                                .small()
                                .ghost()
                                .disabled(write_disabled)
                                .label("↓")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.move_selected_row_vertical(1, window, cx);
                                })),
                        )
                        .child(
                            Button::new("btn-indent-row")
                                .small()
                                .ghost()
                                .disabled(write_disabled)
                                .label("→")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.indent_selected_row(window, cx);
                                })),
                        )
                        .child(
                            Button::new("btn-outdent-row")
                                .small()
                                .ghost()
                                .disabled(write_disabled)
                                .label("←")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.outdent_selected_row(window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("btn-manage-columns")
                            .small()
                            .outline()
                            .disabled(write_disabled || self.active_table_name.is_empty())
                            .label("Schema")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_manage_columns_sheet(window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-add-row")
                            .small()
                            .primary()
                            .disabled(write_disabled)
                            .label("+ Row")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_row(false, window, cx);
                            })),
                    )
                    .when(tree_enabled, |el| {
                        el.child(
                            Button::new("btn-add-child")
                                .small()
                                .outline()
                                .disabled(write_disabled)
                                .label("+ Child")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_row(true, window, cx);
                                })),
                        )
                    })
                    .when(has_selected, |el| {
                        el.child(
                            Button::new("btn-delete-row")
                                .small()
                                .danger()
                                .disabled(write_disabled)
                                .label("Delete")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(row_id) = this.selected_row_id(cx) {
                                        this.delete_row_with_policy(
                                            row_id,
                                            ChildDeletePolicy::Reject,
                                            window,
                                            cx,
                                        );
                                    }
                                })),
                        )
                    }),
            )
    }

    fn render_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let banner = self.banner.as_ref()?;
        let theme = cx.theme();
        let (bg, border, text_col) = match &banner.kind {
            BannerKind::Info => (
                hsla(215.0 / 360.0, 0.80, 0.55, 0.10),
                hsla(215.0 / 360.0, 0.70, 0.55, 0.30),
                theme.foreground,
            ),
            BannerKind::Warning
            | BannerKind::OfflineCached
            | BannerKind::VersionConflict
            | BannerKind::ConfirmDeleteChildren { .. } => (
                hsla(38.0 / 360.0, 0.90, 0.50, 0.12),
                hsla(38.0 / 360.0, 0.80, 0.50, 0.38),
                theme.foreground,
            ),
            BannerKind::Error | BannerKind::ConfirmDeleteTable { .. } => (
                hsla(0.0, 0.80, 0.55, 0.12),
                hsla(0.0, 0.70, 0.55, 0.38),
                theme.foreground,
            ),
        };

        let kind = banner.kind.clone();
        let text = banner.text.clone();

        Some(
            h_flex()
                .w_full()
                .px_3()
                .py(px(6.0))
                .gap_2()
                .items_center()
                .justify_between()
                .bg(bg)
                .border_b_1()
                .border_color(border)
                .child(div().text_xs().text_color(text_col).child(text))
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .when_some(
                            match kind {
                                BannerKind::ConfirmDeleteChildren { row_id, .. } => Some(row_id),
                                _ => None,
                            },
                            |el, row_id| {
                                el.child(
                                    Button::new("btn-del-reparent")
                                        .small()
                                        .outline()
                                        .label("Reparent Children")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.delete_row_with_policy(
                                                row_id,
                                                ChildDeletePolicy::Reparent,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("btn-del-cascade")
                                        .small()
                                        .danger()
                                        .label("Delete Subtree")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.delete_row_with_policy(
                                                row_id,
                                                ChildDeletePolicy::Cascade,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            },
                        )
                        .when(matches!(kind, BannerKind::VersionConflict), |el| {
                            el.child(
                                Button::new("btn-reload-conflict")
                                    .small()
                                    .outline()
                                    .label("Reload Table")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh_current_table(window, cx);
                                    })),
                            )
                        })
                        .when_some(
                            match kind.clone() {
                                BannerKind::ConfirmDeleteTable { table_name } => Some(table_name),
                                _ => None,
                            },
                            |el, table_name| {
                                el.child(
                                    Button::new("btn-confirm-drop-table")
                                        .small()
                                        .danger()
                                        .label("Confirm Delete Table")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.confirm_drop_table(table_name.clone(), window, cx);
                                        })),
                                )
                            },
                        )
                        .when(matches!(kind, BannerKind::OfflineCached), |el| {
                            el.child(
                                Button::new("btn-retry-offline")
                                    .small()
                                    .outline()
                                    .label("Retry Connect")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.connect_postgres(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-config-pg-offline")
                                    .small()
                                    .ghost()
                                    .label("Configure PG")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_connection_sheet(window, cx);
                                    })),
                            )
                        })
                        .when(
                            matches!(kind, BannerKind::Info | BannerKind::Warning)
                                && matches!(self.db, DbBackend::DemoInMemory { .. }),
                            |el| {
                                el.child(
                                    Button::new("btn-config-pg-demo")
                                        .small()
                                        .outline()
                                        .label("Connect PostgreSQL")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_connection_sheet(window, cx);
                                        })),
                                )
                            },
                        )
                        .child(
                            Button::new("btn-dismiss-banner")
                                .small()
                                .ghost()
                                .label("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.banner = None;
                                    cx.notify();
                                })),
                        ),
                ),
        )
    }

    fn render_active_sheet(&self, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let sheet = self.active_sheet.as_ref()?;
        let theme = cx.theme().clone();
        let available_tables: Vec<String> = self.tables.iter().map(|t| t.name.clone()).collect();

        match sheet {
            ActiveSheet::CreateTable(form) => {
                let tree_enabled = form.tree_enabled;
                let submitting = form.submitting;
                let error_text = form.error.clone();
                let col_count = form.columns.len();

                let mut cols_list = v_flex().w_full().gap_2();
                for (idx, draft) in form.columns.iter().enumerate() {
                    let cur_type = draft.col_type;
                    let cur_ref = draft.ref_table.clone();
                    let cur_stepper = draft.stepper;

                    let mut type_pills = h_flex().flex_wrap().gap_1();
                    for &ty in PHYSICAL_COL_TYPES {
                        let selected = ty == cur_type;
                        type_pills = type_pills.child(
                            div()
                                .id(("ct-type", idx * 16 + ty as usize))
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(if selected {
                                    theme.primary
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    theme.primary.opacity(0.14)
                                } else {
                                    theme.background
                                })
                                .text_xs()
                                .text_color(theme.foreground)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(ActiveSheet::CreateTable(f)) =
                                        &mut this.active_sheet
                                        && let Some(c) = f.columns.get_mut(idx)
                                    {
                                        c.col_type = ty;
                                        cx.notify();
                                    }
                                }))
                                .child(col_type_label(ty)),
                        );
                    }

                    let mut row_card = v_flex()
                        .w_full()
                        .p_2()
                        .gap_2()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap_2()
                                .child(div().flex_1().child(Input::new(&draft.title_input).small()))
                                .child(div().flex_1().child(Input::new(&draft.id_input).small()))
                                .when(col_count > 1, |el| {
                                    el.child(
                                        Button::new(("ct-rm-col", idx))
                                            .xsmall()
                                            .ghost()
                                            .label("Remove")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(ActiveSheet::CreateTable(f)) =
                                                    &mut this.active_sheet
                                                    && f.columns.len() > 1
                                                    && idx < f.columns.len()
                                                {
                                                    f.columns.remove(idx);
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                }),
                        )
                        .child(type_pills);

                    if matches!(cur_type, ColType::SingleSelect | ColType::MultiSelect) {
                        row_card = row_card.child(Input::new(&draft.choices_input).small());
                    } else if cur_type == ColType::Reference {
                        let mut ref_pills = h_flex().flex_wrap().items_center().gap_1().child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Target table:"),
                        );
                        for (t_idx, tname) in available_tables.iter().enumerate() {
                            let selected = cur_ref.as_deref() == Some(tname.as_str());
                            let t_c = tname.clone();
                            ref_pills = ref_pills.child(
                                div()
                                    .id(("ct-ref", idx * 64 + t_idx))
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if selected {
                                        theme.primary
                                    } else {
                                        theme.border
                                    })
                                    .bg(if selected {
                                        theme.primary.opacity(0.14)
                                    } else {
                                        theme.secondary.opacity(0.4)
                                    })
                                    .text_xs()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(ActiveSheet::CreateTable(f)) =
                                            &mut this.active_sheet
                                            && let Some(c) = f.columns.get_mut(idx)
                                        {
                                            c.ref_table = Some(t_c.clone());
                                            cx.notify();
                                        }
                                    }))
                                    .child(tname.clone()),
                            );
                        }
                        row_card = row_card.child(ref_pills);
                    } else if cur_type.is_numeric() {
                        row_card = row_card.child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Checkbox::new(("ct-stepper", idx))
                                        .checked(cur_stepper)
                                        .on_click(cx.listener(move |this, next, _, cx| {
                                            if let Some(ActiveSheet::CreateTable(f)) =
                                                &mut this.active_sheet
                                                && let Some(c) = f.columns.get_mut(idx)
                                            {
                                                c.stepper = *next;
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("Show inline -/+ atomic stepper buttons"),
                                ),
                        );
                    }

                    cols_list = cols_list.child(row_card);
                }

                Some(
                    v_flex()
                        .w_full()
                        .max_h(px(360.0))
                        .id("sheet-create-table")
                        .overflow_y_scroll()
                        .p_3()
                        .gap_3()
                        .bg(theme.sidebar)
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child("Create New Table"),
                                )
                                .child(
                                    Button::new("btn-close-create-table")
                                        .xsmall()
                                        .ghost()
                                        .label("Close")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_sheet(cx);
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap_2()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("Display Name"),
                                        )
                                        .child(Input::new(&form.display_name_input).small()),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("Table ID (optional snake_case)"),
                                        )
                                        .child(Input::new(&form.table_id_input).small()),
                                )
                                .child(
                                    h_flex()
                                        .pt_4()
                                        .items_center()
                                        .gap_2()
                                        .child(Checkbox::new("ct-tree-enabled").checked(tree_enabled).on_click(
                                            cx.listener(|this, next, _, cx| {
                                                if let Some(ActiveSheet::CreateTable(f)) =
                                                    &mut this.active_sheet
                                                {
                                                    f.tree_enabled = *next;
                                                    cx.notify();
                                                }
                                            }),
                                        ))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.foreground)
                                                .child("Enable Tree Hierarchy"),
                                        ),
                                ),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(theme.muted_foreground)
                                                .child("INITIAL COLUMNS (FIRST COLUMN IS PRIMARY)"),
                                        )
                                        .child(
                                            Button::new("btn-ct-add-col")
                                                .xsmall()
                                                .outline()
                                                .label("+ Add Field")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    let default_ref =
                                                        this.tables.first().map(|t| t.name.clone());
                                                    let draft = DraftColumnInput::new(
                                                        "",
                                                        "",
                                                        ColType::Text,
                                                        default_ref,
                                                        window,
                                                        cx,
                                                    );
                                                    if let Some(ActiveSheet::CreateTable(f)) =
                                                        &mut this.active_sheet
                                                    {
                                                        f.columns.push(draft);
                                                        cx.notify();
                                                    }
                                                })),
                                        ),
                                )
                                .child(cols_list),
                        )
                        .when_some(error_text, |el, msg| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(hsla(0.0, 0.72, 0.45, 1.0))
                                    .child(msg),
                            )
                        })
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Button::new("btn-submit-create-table")
                                        .small()
                                        .primary()
                                        .loading(submitting)
                                        .disabled(submitting)
                                        .label("Create Table")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_create_table(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("btn-cancel-create-table")
                                        .small()
                                        .ghost()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_sheet(cx);
                                        })),
                                ),
                        )
                        .into_any_element(),
                )
            }
            ActiveSheet::ManageColumns(form) => {
                let cur_type = form.col_type;
                let cur_ref = form.ref_table.clone();
                let cur_stepper = form.stepper;
                let pending_drop = form.pending_drop_col.clone();
                let submitting = form.submitting;
                let error_text = form.error.clone();
                let active_table = self.active_table_name.clone();
                let can_delete_table = self.tables.len() > 1;

                let existing_cols: Vec<(String, String, ColType, bool, bool)> = {
                    let snap = &self.table_state.read(cx).delegate().snapshot;
                    snap.schema
                        .columns
                        .iter()
                        .map(|c| {
                            (
                                c.name.clone(),
                                c.display_name.clone(),
                                c.col_type,
                                c.is_formula,
                                c.options.stepper,
                            )
                        })
                        .collect()
                };
                let can_drop_col = existing_cols.len() > 1;

                let mut existing_pills = h_flex().flex_wrap().gap_2();
                for (idx, (cname, disp, ctype, is_formula, has_stepper)) in
                    existing_cols.into_iter().enumerate()
                {
                    let is_confirming = pending_drop.as_deref() == Some(cname.as_str());
                    let cname_a = cname.clone();
                    let cname_b = cname.clone();
                    let tag = if is_formula {
                        "Formula".to_string()
                    } else if has_stepper {
                        format!("{} · -/+", col_type_label(ctype))
                    } else {
                        col_type_label(ctype).to_string()
                    };

                    existing_pills = existing_pills.child(
                        h_flex()
                            .px_2()
                            .py(px(4.0))
                            .gap_2()
                            .items_center()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.background)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .child(format!("{disp} ({cname})")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(tag),
                            )
                            .when(can_drop_col, |el| {
                                if is_confirming {
                                    el.child(
                                        Button::new(("mc-confirm-drop", idx))
                                            .xsmall()
                                            .danger()
                                            .label("Confirm")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let _ =
                                                    this.drop_column(cname_a.clone(), window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new(("mc-cancel-drop", idx))
                                            .xsmall()
                                            .ghost()
                                            .label("No")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(ActiveSheet::ManageColumns(f)) =
                                                    &mut this.active_sheet
                                                {
                                                    f.pending_drop_col = None;
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                } else {
                                    el.child(
                                        Button::new(("mc-ask-drop", idx))
                                            .xsmall()
                                            .ghost()
                                            .label("×")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(ActiveSheet::ManageColumns(f)) =
                                                    &mut this.active_sheet
                                                {
                                                    f.pending_drop_col = Some(cname_b.clone());
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                }
                            }),
                    );
                }

                let mut type_pills = h_flex().flex_wrap().gap_1();
                for &ty in PHYSICAL_COL_TYPES {
                    let selected = ty == cur_type;
                    type_pills = type_pills.child(
                        div()
                            .id(("mc-type", ty as usize))
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(if selected {
                                theme.primary
                            } else {
                                theme.border
                            })
                            .bg(if selected {
                                theme.primary.opacity(0.14)
                            } else {
                                theme.background
                            })
                            .text_xs()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(ActiveSheet::ManageColumns(f)) = &mut this.active_sheet
                                {
                                    f.col_type = ty;
                                    cx.notify();
                                }
                            }))
                            .child(col_type_label(ty)),
                    );
                }

                let active_for_drop = active_table.clone();

                Some(
                    v_flex()
                        .w_full()
                        .max_h(px(360.0))
                        .id("sheet-manage-columns")
                        .overflow_y_scroll()
                        .p_3()
                        .gap_3()
                        .bg(theme.sidebar)
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child(format!("Table Schema — `{active_table}`")),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .when(can_delete_table, |el| {
                                            el.child(
                                                Button::new("btn-sheet-delete-table")
                                                    .xsmall()
                                                    .danger()
                                                    .label("Delete Table")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.request_drop_table(
                                                            active_for_drop.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("btn-close-manage-columns")
                                                .xsmall()
                                                .ghost()
                                                .label("Close")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.close_sheet(cx);
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme.muted_foreground)
                                        .child("EXISTING COLUMNS"),
                                )
                                .child(existing_pills),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .pt_2()
                                .gap_2()
                                .border_t_1()
                                .border_color(theme.border)
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme.muted_foreground)
                                        .child("ADD PHYSICAL COLUMN (FOR FORMULAS, USE FORMULA STUDIO)"),
                                )
                                .child(
                                    h_flex()
                                        .w_full()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .child(Input::new(&form.display_name_input).small()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .child(Input::new(&form.col_id_input).small()),
                                        )
                                        .child(
                                            div()
                                                .w(px(110.0))
                                                .child(Input::new(&form.unit_input).small()),
                                        ),
                                )
                                .child(type_pills)
                                .when(
                                    matches!(cur_type, ColType::SingleSelect | ColType::MultiSelect),
                                    |el| el.child(Input::new(&form.choices_input).small()),
                                )
                                .when(cur_type == ColType::Reference, |el| {
                                    let mut ref_pills = h_flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child("Target table:"),
                                        );
                                    for (t_idx, tname) in available_tables.iter().enumerate() {
                                        let selected = cur_ref.as_deref() == Some(tname.as_str());
                                        let t_c = tname.clone();
                                        ref_pills = ref_pills.child(
                                            div()
                                                .id(("mc-ref", t_idx))
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .border_1()
                                                .border_color(if selected {
                                                    theme.primary
                                                } else {
                                                    theme.border
                                                })
                                                .bg(if selected {
                                                    theme.primary.opacity(0.14)
                                                } else {
                                                    theme.background
                                                })
                                                .text_xs()
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(ActiveSheet::ManageColumns(f)) =
                                                        &mut this.active_sheet
                                                    {
                                                        f.ref_table = Some(t_c.clone());
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(tname.clone()),
                                        );
                                    }
                                    el.child(ref_pills)
                                })
                                .when(cur_type.is_numeric(), |el| {
                                    el.child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Checkbox::new("mc-stepper")
                                                    .checked(cur_stepper)
                                                    .on_click(cx.listener(|this, next, _, cx| {
                                                        if let Some(ActiveSheet::ManageColumns(f)) =
                                                            &mut this.active_sheet
                                                        {
                                                            f.stepper = *next;
                                                            cx.notify();
                                                        }
                                                    })),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child("Show inline -/+ atomic stepper buttons"),
                                            ),
                                    )
                                })
                                .when_some(error_text, |el, msg| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .text_color(hsla(0.0, 0.72, 0.45, 1.0))
                                            .child(msg),
                                    )
                                })
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Button::new("btn-submit-add-column")
                                                .small()
                                                .primary()
                                                .loading(submitting)
                                                .disabled(submitting)
                                                .label("Add Column")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.submit_add_column(window, cx);
                                                })),
                                        ),
                                ),
                        )
                        .into_any_element(),
                )
            }
            ActiveSheet::ConnectionSettings(form) => {
                let testing = form.testing;
                let error_text = form.error.clone();
                let status_text = form.status.clone();
                let env_override = form.env_override_active;
                let cfg_path = TeabloomConfig::default_config_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "~/.config/teabloom/config.toml".to_string());

                Some(
                    v_flex()
                        .w_full()
                        .p_3()
                        .gap_2()
                        .bg(theme.sidebar)
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child("PostgreSQL Connection Settings"),
                                )
                                .child(
                                    Button::new("btn-close-db-settings")
                                        .xsmall()
                                        .ghost()
                                        .label("Close")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_sheet(cx);
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "Saved with 0600 permissions to {cfg_path}. Auto-runs migrations on connect."
                                )),
                        )
                        .when(env_override, |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(hsla(32.0 / 360.0, 0.80, 0.35, 1.0))
                                    .child(
                                        "Note: DATABASE_URL env var is set in this shell. Saving here connects immediately for this session and persists config.toml for future launches.",
                                    ),
                            )
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap_2()
                                .child(div().flex_1().child(Input::new(&form.url_input).small()))
                                .child(
                                    Button::new("btn-submit-db-connect")
                                        .small()
                                        .primary()
                                        .loading(testing)
                                        .disabled(testing)
                                        .label("Test & Connect")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_connection_settings(window, cx);
                                        })),
                                ),
                        )
                        .when_some(status_text, |el, msg| {
                            el.child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(Spinner::new().xsmall().color(theme.primary))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(msg),
                                    ),
                            )
                        })
                        .when_some(error_text, |el, msg| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(hsla(0.0, 0.72, 0.45, 1.0))
                                    .child(msg),
                            )
                        })
                        .into_any_element(),
                )
            }
        }
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let selected_info: SharedString = {
            let table = self.table_state.read(cx);
            let snap = &table.delegate().snapshot;
            if let Some((r, c)) = table.selected_cell() {
                if let Some(vis) = snap.visible_row(r) {
                    let ver = snap.row(vis.row_id).map(|row| row.row_version).unwrap_or(0);
                    let col_name = snap
                        .schema
                        .columns
                        .get(c)
                        .map(|col| col.display_name.as_str())
                        .unwrap_or("?");
                    format!(
                        "Cell ({}, {}) · Row #{} (v{}, depth {})",
                        r + 1,
                        col_name,
                        vis.row_id,
                        ver,
                        vis.depth
                    )
                    .into()
                } else {
                    "Ready".into()
                }
            } else if let Some(rid) = self.selection.read(cx).active_row_id() {
                format!("Row #{rid} selected").into()
            } else {
                "Select a cell to edit".into()
            }
        };

        let cached_count = self.table_cache.len();
        let right_hint: SharedString = match &self.db {
            DbBackend::Connecting {
                source_label,
                hydrated_from_cache,
                offline_error,
                ..
            } => {
                if offline_error.is_some() {
                    format!("Offline cached ({source_label}) · Read-only · Click Retry Connect")
                        .into()
                } else if *hydrated_from_cache {
                    format!("PG ({source_label}) · Hydrated from local cache · Revalidating...")
                        .into()
                } else {
                    format!("Connecting to PG ({source_label})...").into()
                }
            }
            DbBackend::Connected { source_label, .. } => {
                let sync = if self.live_sync_active {
                    "Live Sync ON"
                } else {
                    "Sync Offline"
                };
                format!("PG ({source_label}) · {sync} · {cached_count} cached").into()
            }
            DbBackend::DemoInMemory { .. } => {
                "Demo Mode (QuickJS active) · Drag tabs to rearrange Dock · Set DATABASE_URL for PG"
                    .into()
            }
        };

        let phase_status = self.loading_phase.status_text();

        h_flex()
            .w_full()
            .px_3()
            .py(px(5.0))
            .items_center()
            .justify_between()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .when_some(phase_status, |el, status| {
                        el.child(Spinner::new().xsmall().color(theme.primary))
                            .child(div().text_color(theme.foreground).child(status))
                            .child(div().child("·"))
                    })
                    .child(selected_info),
            )
            .child(right_hint)
    }
}

impl Focusable for WorkspaceView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        h_flex()
            .key_context("TeabloomWorkspace")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_sidebar(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.render_toolbar(cx))
                    .children(self.render_banner(cx))
                    .children(self.render_active_sheet(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(self.dock_area.clone()),
                    )
                    .child(self.render_status_bar(cx)),
            )
    }
}

fn recompute_table_formulas(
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

fn build_demo_tables(formula: &FormulaEngine) -> BTreeMap<String, TableSnapshot> {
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

fn build_demo_refs_for(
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

fn summarize_demo_tables(tables: &BTreeMap<String, TableSnapshot>) -> Vec<TableSummary> {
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

fn config_source_label(source: &ConfigSource) -> String {
    match source {
        ConfigSource::EnvVar => "DATABASE_URL".to_string(),
        ConfigSource::File(p) => p.display().to_string(),
    }
}

fn empty_placeholder_snapshot(name: &str, display_name: &str) -> TableSnapshot {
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

fn hydrate_refs_from_disk_cache(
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
