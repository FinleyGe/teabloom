use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Placement, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dock::{
        DockArea, DockAreaState, DockEvent, DockLayout, DockPlacement, DockSkin, DockToggleEvent,
        InsertTarget, NodeId, PaneNode, PaneRef, PanelId,
    },
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    skeleton::Skeleton,
    spinner::Spinner,
    table::{TableEvent, TableState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px,
};
use teabloom_core::{
    CachedManifest, CellValue, ChildDeletePolicy, ColType, ColumnOptions, ColumnSchema,
    ColumnUpdatePatch, ConfigSource, CoreError, CoreService, DiskCache, FormulaEngine,
    LoadedSnapshotWithRefs, NewColumnDef, NewTableDef, PgStore, RealtimeEvent, RefTableIndex,
    RowData, RowId, SortOrderPlan, SortSpec, TableSchema, TableSnapshot, TableSummary,
    TeabloomConfig, ViewConfig, ViewDef, ViewType, build_sample_inventory_snapshot,
    build_sample_suppliers_snapshot, build_sample_todos_snapshot, build_stress_test_snapshot,
    cache_key_for_database_url, validate_column_name,
};

use crate::build_app_menus;
use crate::delegate::{ActiveEdit, ActiveHeaderEdit, TreeGridDelegate};
use crate::i18n::{
    I18n, Locale, LocalePreference, current_locale, current_preference, format_i64,
};
use crate::panels::{
    DetailCardPanel, DetailCardWidgetFactory, PANEL_DETAIL_CARD, PANEL_SUMMARY_BAR,
    PANEL_TREE_GRID, SummaryBarPanel, SummaryBarWidgetFactory, TreeGridWidgetFactory,
};
use crate::runtime::TokioBridge;
use crate::sheets::{
    ActiveSheet, CreateTableForm, DraftColumnInput, EditColumnForm, PHYSICAL_COL_TYPES,
    QuickAddColumnForm, RenameTableForm, SettingsForm, SettingsSection, ViewForm, ViewFormMode,
    col_type_label, deduplicate_column_name,
};
use crate::theme;
use crate::undo::{UndoEntry, UndoManager};
use crate::widgets::{
    DockHostRegistry, SelectionChannel, WidgetFactory, WidgetHostContext, dock_area_entity_id,
};

gpui_kit::actions!(
    teabloom,
    [
        QuitApp,
        OpenSettings,
        CloseSettings,
        ToggleLeftSidebar,
        ToggleRightDock,
        UndoAction,
        RedoAction,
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
const DOCK_LAYOUT_VERSION: usize = 2;
const DEFAULT_RIGHT_DOCK_WIDTH: f32 = 370.0;
const DEFAULT_SUMMARY_HEIGHT: f32 = 340.0;
const LAYOUT_SAVE_DEBOUNCE_MS: u64 = 400;
const DISK_CACHE_DEBOUNCE_MS: u64 = 500;
const VIEW_SAVE_DEBOUNCE_MS: u64 = 350;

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

    pub fn short_label(&self, locale: Locale) -> Option<String> {
        match self {
            Self::Idle => None,
            Self::ConnectingInitial { .. } => Some(locale.phase_connecting().to_string()),
            Self::RevalidatingCache { .. } => Some(locale.phase_syncing().to_string()),
            Self::LoadingTable { .. } => Some(locale.phase_loading_short().to_string()),
            Self::RefreshingTable { .. } => Some(locale.phase_refreshing_short().to_string()),
            Self::Seeding { .. } => Some(locale.phase_seeding().to_string()),
        }
    }

    pub fn status_text(&self, locale: Locale) -> Option<String> {
        match self {
            Self::Idle => None,
            Self::ConnectingInitial { .. } => Some(locale.phase_connecting().to_string()),
            Self::RevalidatingCache { .. } => Some(locale.phase_syncing().to_string()),
            Self::LoadingTable { table_name } => Some(locale.phase_loading_table(table_name)),
            Self::RefreshingTable { table_name } => Some(locale.phase_refreshing_table(table_name)),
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
        cache_key: String,
        hydrated_from_cache: bool,
        offline_error: Option<String>,
    },
    Connected {
        core: Arc<CoreService>,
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
    sidebar_open: bool,
    last_right_dock_width: Pixels,
    layout_needs_save: bool,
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
    quick_add_col_popover: Option<QuickAddColumnForm>,
    edit_col_popover: Option<EditColumnForm>,
    settings_page: Option<SettingsForm>,
    undo: UndoManager,
    views_by_table: HashMap<String, Vec<ViewDef>>,
    active_view_id_by_table: HashMap<String, i64>,
    next_demo_view_id: i64,
    suppress_filter_sync: bool,
    view_save_seq: u64,
    _view_save_task: Option<Task<()>>,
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
                    let placeholder = empty_placeholder_snapshot(
                        "",
                        current_locale(cx).connecting_placeholder_title(),
                    );
                    (
                        DbBackend::Connecting {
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
                        text: current_locale(cx).banner_demo_mode(&err.to_string()),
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
            DockSkin::dock_area("teabloom-main-dock", Some(DOCK_LAYOUT_VERSION), window, cx);
        dock_skin.set_toggle_button_visible(false, cx);
        let dock_area_id = dock_area_entity_id(&dock_area);
        let host_ctx = WidgetHostContext {
            workspace: weak_self,
            table_state: table_state.clone(),
            selection: selection.clone(),
        };
        DockHostRegistry::register_host(dock_area_id, host_ctx.clone(), cx);

        let filter_placeholder = current_locale(cx).filter_placeholder();
        let filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(filter_placeholder));

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.on_release(move |_, cx| {
            DockHostRegistry::unregister_host(dock_area_id, cx);
        }));

        // Filter input live updates
        subscriptions.push(cx.subscribe_in(
            &filter_input,
            window,
            |this, state, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    if this.suppress_filter_sync {
                        return;
                    }
                    let q = state.read(cx).value().to_string();
                    this.table_state.update(cx, |table, cx| {
                        table.delegate_mut().snapshot.set_filter(q.clone());
                        table.refresh(cx);
                    });
                    if let Some(view) = this.active_view_mut() {
                        view.config.filter_query = q;
                    }
                    this.schedule_active_view_save(window, cx);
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

        // Persist DockArea layout changes with debounce and keep bottom bar toggles in sync
        subscriptions.push(cx.subscribe_in(
            &dock_area,
            window,
            |this, _area, event, window, cx| {
                if matches!(event, DockEvent::LayoutChanged) {
                    let (right_empty, right_size) = {
                        let area = this.dock_area.read(cx);
                        (
                            area.has_dock(DockPlacement::Right)
                                && area.is_empty(DockPlacement::Right, cx),
                            area.dock_size(DockPlacement::Right),
                        )
                    };
                    if let Some(size) = right_size.filter(|s| *s > px(100.0)) {
                        this.last_right_dock_width = size;
                    }
                    if right_empty {
                        this.dock_area.update(cx, |area, cx| {
                            area.remove_dock(DockPlacement::Right, window, cx);
                        });
                        if window.focused(cx).is_none() {
                            this.focus_grid(window, cx);
                        }
                    }
                    if !this.suppress_layout_save {
                        this.schedule_layout_save(window, cx);
                    }
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &dock_area,
            window,
            |this, _area, event: &DockToggleEvent, window, cx| {
                if event.placement() == DockPlacement::Right
                    && !event.is_open()
                    && (right_dock_contains_focus(this.dock_area.read(cx), window, cx)
                        || window.focused(cx).is_none())
                {
                    this.focus_grid(window, cx);
                }
                cx.notify();
            },
        ));

        let mut views_by_table: HashMap<String, Vec<ViewDef>> = HashMap::new();
        let mut active_view_id_by_table: HashMap<String, i64> = HashMap::new();
        let mut next_demo_view_id: i64 = 1;
        for summary in &initial_summaries {
            let vid = next_demo_view_id;
            next_demo_view_id += 1;
            let vtype = if summary.tree_enabled {
                ViewType::TreeGrid
            } else {
                ViewType::Grid
            };
            views_by_table.insert(
                summary.name.clone(),
                vec![ViewDef {
                    id: vid,
                    table_id: summary.id,
                    name: "Default".to_string(),
                    view_type: vtype,
                    config: ViewConfig::default(),
                    position: 0,
                }],
            );
            active_view_id_by_table.insert(summary.name.clone(), vid);
        }

        table_state.update(cx, |table, _| {
            table.delegate_mut().set_read_only(should_connect_pg);
        });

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
            sidebar_open: true,
            last_right_dock_width: px(DEFAULT_RIGHT_DOCK_WIDTH),
            layout_needs_save: false,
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
            quick_add_col_popover: None,
            edit_col_popover: None,
            settings_page: None,
            undo: UndoManager::new(),
            views_by_table,
            active_view_id_by_table,
            next_demo_view_id,
            suppress_filter_sync: false,
            view_save_seq: 0,
            _view_save_task: None,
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
        if !should_connect_pg && view.layout_needs_save {
            view.layout_needs_save = false;
            view.schedule_layout_save(window, cx);
        }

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
            let locale = current_locale(cx);
            let msg = if offline_error.is_some() {
                locale.banner_offline_read_only_edit().to_string()
            } else {
                locale.banner_syncing_read_only_edit().to_string()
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

        let center_layout = DockLayout::tabs().panel_view(grid_panel, cx);
        let right_layout = DockLayout::v_split()
            .child(DockLayout::tabs().panel_view(detail_panel, cx), None)
            .child(
                DockLayout::tabs().panel_view(summary_panel, cx),
                Some(px(DEFAULT_SUMMARY_HEIGHT)),
            );

        self.dock_area.update(cx, |area, cx| {
            area.set_version(Some(DOCK_LAYOUT_VERSION), cx);
            area.set_center(center_layout, window, cx);
            area.set_dock(DockPlacement::Right, right_layout, window, cx);
            area.set_dock_size(
                DockPlacement::Right,
                px(DEFAULT_RIGHT_DOCK_WIDTH),
                window,
                cx,
            );
            if !area.is_dock_open(DockPlacement::Right) {
                area.toggle_dock(DockPlacement::Right, window, cx);
            }
        });
        self.last_right_dock_width = px(DEFAULT_RIGHT_DOCK_WIDTH);

        self.suppress_layout_save = prev_suppress;
    }

    pub fn reset_dock_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = true;
        self.install_default_layout(window, cx);
        if !self.suppress_layout_save {
            self.schedule_layout_save(window, cx);
        }
        let msg = current_locale(cx).banner_layout_restored().to_string();
        if let Some(settings) = &mut self.settings_page {
            settings.notice = Some(msg);
        } else {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: msg,
            });
        }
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

        if state.version != Some(DOCK_LAYOUT_VERSION) {
            tracing::info!(
                "Migrating saved dock layout from version {:?} to v{DOCK_LAYOUT_VERSION}",
                state.version
            );
            self.install_default_layout(window, cx);
            if self.suppress_layout_save || self.is_read_only() {
                self.layout_needs_save = true;
            } else {
                self.schedule_layout_save(window, cx);
            }
            return;
        }

        let prev_suppress = self.suppress_layout_save;
        self.suppress_layout_save = true;
        let load_res = self.dock_area.update(cx, |area, cx| {
            let res = area.load(state, window, cx);
            if res.is_ok()
                && area.has_dock(DockPlacement::Right)
                && area.is_empty(DockPlacement::Right, cx)
            {
                area.remove_dock(DockPlacement::Right, window, cx);
            }
            res
        });
        if let Err(err) = load_res {
            tracing::warn!("DockArea::load failed ({err}); falling back to default layout");
            self.install_default_layout(window, cx);
        } else if let Some(size) = self
            .dock_area
            .read(cx)
            .dock_size(DockPlacement::Right)
            .filter(|s| *s > px(100.0))
        {
            self.last_right_dock_width = size;
        }
        self.suppress_layout_save = prev_suppress;
    }

    fn focus_grid(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.table_state.read(cx).focus_handle(cx).focus(window, cx);
    }

    fn toggle_left_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        if !self.sidebar_open && window.focused(cx).is_none() {
            self.focus_grid(window, cx);
        }
        cx.notify();
    }

    fn is_panel_visible(&self, panel_name: &str, cx: &App) -> bool {
        find_panel_by_name(self.dock_area.read(cx), panel_name, cx).is_some_and(|loc| loc.is_visible)
    }

    fn is_right_dock_open(&self, cx: &App) -> bool {
        let area = self.dock_area.read(cx);
        area.is_dock_open(DockPlacement::Right) && !area.is_empty(DockPlacement::Right, cx)
    }

    fn toggle_right_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let right_empty = self.dock_area.read(cx).is_empty(DockPlacement::Right, cx);
        if right_empty {
            let (detail_loc, summary_loc) = {
                let area = self.dock_area.read(cx);
                (
                    find_panel_by_name(area, PANEL_DETAIL_CARD, cx),
                    find_panel_by_name(area, PANEL_SUMMARY_BAR, cx),
                )
            };
            let host = self.widget_host_context(cx);
            let layout = match (detail_loc.is_some(), summary_loc.is_some()) {
                (false, false) => {
                    let detail = DetailCardWidgetFactory.create_panel(
                        PANEL_DETAIL_CARD.to_string(),
                        serde_json::Value::Null,
                        host.clone(),
                        window,
                        cx,
                    );
                    let summary = SummaryBarWidgetFactory.create_panel(
                        PANEL_SUMMARY_BAR.to_string(),
                        serde_json::Value::Null,
                        host,
                        window,
                        cx,
                    );
                    DockLayout::v_split()
                        .child(DockLayout::tabs().panel_view(detail, cx), None)
                        .child(
                            DockLayout::tabs().panel_view(summary, cx),
                            Some(px(DEFAULT_SUMMARY_HEIGHT)),
                        )
                }
                (false, true) => {
                    let detail = DetailCardWidgetFactory.create_panel(
                        PANEL_DETAIL_CARD.to_string(),
                        serde_json::Value::Null,
                        host,
                        window,
                        cx,
                    );
                    DockLayout::tabs().panel_view(detail, cx)
                }
                (true, false) => {
                    let summary = SummaryBarWidgetFactory.create_panel(
                        PANEL_SUMMARY_BAR.to_string(),
                        serde_json::Value::Null,
                        host,
                        window,
                        cx,
                    );
                    DockLayout::tabs().panel_view(summary, cx)
                }
                (true, true) => {
                    // Both panels were dragged out of the right dock (e.g. into Center);
                    // re-dock them into the right dock cleanly.
                    self.dock_area.update(cx, |area, cx| {
                        if let Some(loc) = detail_loc
                            && let Some(view) = area.panel(loc.panel_id).map(|p| p.view())
                            && let Ok(entity) = view.downcast::<DetailCardPanel>()
                        {
                            area.remove_panel(entity, window, cx);
                        }
                        if let Some(loc) = summary_loc
                            && let Some(view) = area.panel(loc.panel_id).map(|p| p.view())
                            && let Ok(entity) = view.downcast::<SummaryBarPanel>()
                        {
                            area.remove_panel(entity, window, cx);
                        }
                    });
                    let detail = DetailCardWidgetFactory.create_panel(
                        PANEL_DETAIL_CARD.to_string(),
                        serde_json::Value::Null,
                        host.clone(),
                        window,
                        cx,
                    );
                    let summary = SummaryBarWidgetFactory.create_panel(
                        PANEL_SUMMARY_BAR.to_string(),
                        serde_json::Value::Null,
                        host,
                        window,
                        cx,
                    );
                    DockLayout::v_split()
                        .child(DockLayout::tabs().panel_view(detail, cx), None)
                        .child(
                            DockLayout::tabs().panel_view(summary, cx),
                            Some(px(DEFAULT_SUMMARY_HEIGHT)),
                        )
                }
            };

            let width = self.last_right_dock_width;
            self.dock_area.update(cx, |area, cx| {
                area.set_dock(DockPlacement::Right, layout, window, cx);
                area.set_dock_size(DockPlacement::Right, width, window, cx);
                if !area.is_dock_open(DockPlacement::Right) {
                    area.toggle_dock(DockPlacement::Right, window, cx);
                }
            });
            cx.notify();
            return;
        }

        let (was_open, right_had_focus) = {
            let area = self.dock_area.read(cx);
            (
                area.is_dock_open(DockPlacement::Right),
                right_dock_contains_focus(area, window, cx),
            )
        };
        self.dock_area.update(cx, |area, cx| {
            area.toggle_dock(DockPlacement::Right, window, cx);
        });
        if was_open && (right_had_focus || window.focused(cx).is_none()) {
            self.focus_grid(window, cx);
        }
        cx.notify();
    }

    fn toggle_right_panel(
        &mut self,
        panel_name: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = find_panel_by_name(self.dock_area.read(cx), panel_name, cx);
        if let Some(loc) = existing {
            if loc.is_visible {
                let had_focus = self
                    .dock_area
                    .read(cx)
                    .panel(loc.panel_id)
                    .is_some_and(|v| v.focus_handle(cx).contains_focused(window, cx));
                self.dock_area.update(cx, |area, cx| {
                    let view = area.panel(loc.panel_id).map(|p| p.view());
                    if let Some(view) = view {
                        match panel_name {
                            PANEL_DETAIL_CARD => {
                                if let Ok(entity) = view.downcast::<DetailCardPanel>() {
                                    area.remove_panel(entity, window, cx);
                                }
                            }
                            PANEL_SUMMARY_BAR => {
                                if let Ok(entity) = view.downcast::<SummaryBarPanel>() {
                                    area.remove_panel(entity, window, cx);
                                }
                            }
                            _ => {}
                        }
                    }
                    if area.has_dock(DockPlacement::Right) && area.is_empty(DockPlacement::Right, cx)
                    {
                        area.remove_dock(DockPlacement::Right, window, cx);
                    }
                });
                if had_focus || window.focused(cx).is_none() {
                    self.focus_grid(window, cx);
                }
            } else {
                self.dock_area.update(cx, |area, cx| {
                    if loc.placement != DockPlacement::Center && !area.is_dock_open(loc.placement) {
                        area.toggle_dock(loc.placement, window, cx);
                    }
                    area.select_panel(loc.panel_id, window, cx);
                });
            }
            cx.notify();
            return;
        }

        // Panel was previously closed — recreate and dock it on the right.
        let host = self.widget_host_context(cx);
        let new_panel = if panel_name == PANEL_DETAIL_CARD {
            DetailCardWidgetFactory.create_panel(
                PANEL_DETAIL_CARD.to_string(),
                serde_json::Value::Null,
                host,
                window,
                cx,
            )
        } else if panel_name == PANEL_SUMMARY_BAR {
            SummaryBarWidgetFactory.create_panel(
                PANEL_SUMMARY_BAR.to_string(),
                serde_json::Value::Null,
                host,
                window,
                cx,
            )
        } else {
            return;
        };
        let new_panel_id = new_panel.panel_id(cx);
        let width = self.last_right_dock_width;

        self.dock_area.update(cx, |area, cx| {
            if area.is_empty(DockPlacement::Right, cx) {
                area.set_dock(
                    DockPlacement::Right,
                    DockLayout::tabs().panel_view(new_panel, cx),
                    window,
                    cx,
                );
                area.set_dock_size(DockPlacement::Right, width, window, cx);
                if !area.is_dock_open(DockPlacement::Right) {
                    area.toggle_dock(DockPlacement::Right, window, cx);
                }
            } else {
                let anchor_node = first_tabs_node_in(area, DockPlacement::Right);
                area.add_panel_view(new_panel, DockPlacement::Right, None, window, cx);
                if let Some(target_node) = anchor_node {
                    let (placement, size) = if panel_name == PANEL_DETAIL_CARD {
                        (Placement::Top, None)
                    } else {
                        (Placement::Bottom, Some(px(DEFAULT_SUMMARY_HEIGHT)))
                    };
                    area.move_panel(
                        new_panel_id,
                        InsertTarget::Split {
                            node: target_node,
                            placement,
                            size,
                        },
                        window,
                        cx,
                    );
                }
                if !area.is_dock_open(DockPlacement::Right) {
                    area.toggle_dock(DockPlacement::Right, window, cx);
                }
            }
        });
        cx.notify();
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
        let table_name = snap.schema.name.clone();
        if !table_name.is_empty() {
            self.ensure_table_has_default_view(&table_name, snap.schema.id, snap.schema.tree_enabled);
        }
        let active_view = self.active_view_for(&table_name).cloned();
        let (flat_mode, view_filter, view_sort, hidden_columns, column_order) =
            if let Some(view) = active_view {
                (
                    view.view_type == ViewType::Grid,
                    view.config.filter_query,
                    view.config.sort,
                    view.config.hidden_columns,
                    view.config.column_order,
                )
            } else {
                (false, String::new(), None, Vec::new(), Vec::new())
            };

        snap.set_flat_mode(flat_mode);
        if let Some(prev) = preserved {
            snap.filter_query = prev.filter_query;
            snap.sort = prev.sort;
            snap.tree.expanded = prev
                .expanded_ids
                .into_iter()
                .filter(|id| snap.rows.contains_key(id))
                .collect();
        } else {
            snap.filter_query = view_filter;
            snap.sort = view_sort;
        }
        snap.rebuild_index();

        let prev_selected = self.selection.read(cx).selected_for(&table_name);
        let next_selected = prev_selected
            .filter(|id| snap.rows.contains_key(id))
            .or_else(|| snap.visible_row(0).map(|v| v.row_id));

        let is_read_only = self.is_read_only();
        self.active_table_name = table_name.clone();
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.set_snapshot(snap, ref_index, ref_schemas);
            delegate.set_view_projection(&hidden_columns, &column_order, is_read_only);
            table.refresh(cx);
        });
        self.selection.update(cx, |ch, cx| {
            ch.set_selection(table_name, next_selected, cx);
            ch.notify_data_updated(cx);
        });
    }

    // -----------------------------------------------------------------------
    // Multi-View Management (TreeGrid / Flat Grid, Filter, Sort, Hidden Cols)
    // -----------------------------------------------------------------------

    fn ensure_table_has_default_view(
        &mut self,
        table_name: &str,
        table_id: i64,
        tree_enabled: bool,
    ) {
        let views = self.views_by_table.entry(table_name.to_string()).or_default();
        if views.is_empty() {
            let id = self.next_demo_view_id;
            self.next_demo_view_id += 1;
            views.push(ViewDef {
                id,
                table_id,
                name: "Default".to_string(),
                view_type: if tree_enabled {
                    ViewType::TreeGrid
                } else {
                    ViewType::Grid
                },
                config: ViewConfig::default(),
                position: 0,
            });
        }
        let current = self.active_view_id_by_table.get(table_name).copied();
        let valid = current.is_some_and(|cid| views.iter().any(|v| v.id == cid));
        if !valid && let Some(first) = views.first() {
            self.active_view_id_by_table
                .insert(table_name.to_string(), first.id);
        }
    }

    pub fn views_for_active_table(&self) -> &[ViewDef] {
        self.views_by_table
            .get(&self.active_table_name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn active_view_for(&self, table_name: &str) -> Option<&ViewDef> {
        let views = self.views_by_table.get(table_name)?;
        if let Some(&vid) = self.active_view_id_by_table.get(table_name)
            && let Some(v) = views.iter().find(|v| v.id == vid)
        {
            return Some(v);
        }
        views.first()
    }

    pub fn active_view(&self) -> Option<&ViewDef> {
        self.active_view_for(&self.active_table_name)
    }

    fn active_view_mut(&mut self) -> Option<&mut ViewDef> {
        let active_table = self.active_table_name.clone();
        let active_id = self.active_view_id_by_table.get(&active_table).copied();
        let views = self.views_by_table.get_mut(&active_table)?;
        if let Some(vid) = active_id
            && let Some(pos) = views.iter().position(|v| v.id == vid)
        {
            return views.get_mut(pos);
        }
        views.first_mut()
    }

    fn sync_filter_input_from_active_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let q = self
            .active_view()
            .map(|v| v.config.filter_query.clone())
            .unwrap_or_default();
        self.suppress_filter_sync = true;
        self.filter_input.update(cx, |input, cx| {
            input.set_value(&q, window, cx);
        });
        self.suppress_filter_sync = false;
    }

    fn apply_active_view_to_grid(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.active_view().cloned() else {
            return;
        };
        let flat = view.view_type == ViewType::Grid;
        let is_read_only = self.is_read_only();
        self.table_state.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.snapshot.set_flat_mode(flat);
            delegate.snapshot.set_filter(view.config.filter_query);
            delegate.snapshot.set_sort(view.config.sort);
            delegate.set_view_projection(
                &view.config.hidden_columns,
                &view.config.column_order,
                is_read_only,
            );
            table.refresh(cx);
        });
    }

    fn schedule_active_view_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let DbBackend::Connected { core, .. } = &self.db else {
            return;
        };
        let Some(view) = self.active_view().cloned() else {
            return;
        };
        let core = core.clone();
        self.view_save_seq = self.view_save_seq.wrapping_add(1);
        let seq = self.view_save_seq;
        let task = cx.spawn_in(window, async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(VIEW_SAVE_DEBOUNCE_MS))
                .await;
            let should_run = weak
                .read_with(cx, |this, _| this.view_save_seq == seq)
                .unwrap_or(false);
            if !should_run {
                return;
            }
            let _ = weak.update(cx, |this, _| {
                let core = core.clone();
                let name = view.name.clone();
                let vtype = view.view_type;
                let cfg = view.config.clone();
                let vid = view.id;
                drop(this.tokio.spawn(async move {
                    let _ = core
                        .update_view(vid, Some(&name), Some(vtype), Some(&cfg))
                        .await;
                }));
            });
        });
        self._view_save_task = Some(task);
    }

    fn load_views_for_table(
        &mut self,
        table_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let DbBackend::Connected { core, .. } = &self.db else {
            return;
        };
        if table_name.is_empty() {
            return;
        }
        let core = core.clone();
        let target = table_name.clone();
        let rx = self.tokio.spawn(async move { core.list_views(&target).await });
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Ok(views)) = rx.await {
                let _ = weak.update_in(cx, |this, window, cx| {
                    if views.is_empty() {
                        return;
                    }
                    let prev_id = this.active_view_id_by_table.get(&table_name).copied();
                    let next_id = prev_id
                        .filter(|id| views.iter().any(|v| v.id == *id))
                        .unwrap_or_else(|| views[0].id);
                    this.views_by_table.insert(table_name.clone(), views);
                    this.active_view_id_by_table
                        .insert(table_name.clone(), next_id);
                    if this.active_table_name == table_name {
                        this.sync_filter_input_from_active_view(window, cx);
                        this.apply_active_view_to_grid(cx);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn select_view(&mut self, view_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_table_name.is_empty() {
            return;
        }
        self.cancel_active_edit(window, cx);
        self.active_view_id_by_table
            .insert(self.active_table_name.clone(), view_id);
        self.sync_filter_input_from_active_view(window, cx);
        self.apply_active_view_to_grid(cx);
        cx.notify();
    }

    pub fn open_create_view_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        self.close_column_popovers(cx);
        let tree_enabled = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .tree_enabled;
        let default_type = if tree_enabled {
            ViewType::TreeGrid
        } else {
            ViewType::Grid
        };
        self.active_sheet = Some(ActiveSheet::ViewForm(ViewForm::new_create(
            default_type,
            window,
            cx,
        )));
        cx.notify();
    }

    pub fn open_rename_view_sheet(
        &mut self,
        view_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        self.close_column_popovers(cx);
        let Some(view) = self
            .views_for_active_table()
            .iter()
            .find(|v| v.id == view_id)
            .cloned()
        else {
            return;
        };
        self.active_sheet = Some(ActiveSheet::ViewForm(ViewForm::new_rename(
            view.id,
            &view.name,
            view.view_type,
            window,
            cx,
        )));
        cx.notify();
    }

    pub fn toggle_view_type(
        &mut self,
        view_id: i64,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        let tree_enabled = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .tree_enabled;
        if !tree_enabled {
            return;
        }
        let active_table = self.active_table_name.clone();
        let next_view = if let Some(views) = self.views_by_table.get_mut(&active_table)
            && let Some(v) = views.iter_mut().find(|v| v.id == view_id)
        {
            v.view_type = match v.view_type {
                ViewType::TreeGrid => ViewType::Grid,
                ViewType::Grid => ViewType::TreeGrid,
            };
            Some(v.clone())
        } else {
            None
        };
        let Some(updated) = next_view else {
            return;
        };
        if self.active_view().is_some_and(|v| v.id == view_id) {
            self.apply_active_view_to_grid(cx);
        }
        if let DbBackend::Connected { core, .. } = &self.db {
            let core = core.clone();
            drop(self.tokio.spawn(async move {
                let _ = core
                    .update_view(
                        updated.id,
                        Some(&updated.name),
                        Some(updated.view_type),
                        Some(&updated.config),
                    )
                    .await;
            }));
        }
        cx.notify();
    }

    fn submit_view_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let (mode, name, view_type) = match &self.active_sheet {
            Some(ActiveSheet::ViewForm(form)) => (
                form.mode,
                form.name_input.read(cx).value().trim().to_string(),
                form.view_type,
            ),
            _ => return,
        };
        if name.is_empty() {
            if let Some(ActiveSheet::ViewForm(form)) = &mut self.active_sheet {
                form.error = Some("Enter a view name.".to_string());
            }
            cx.notify();
            return;
        }

        let active_table = self.active_table_name.clone();
        let table_id = self.table_state.read(cx).delegate().snapshot.schema.id;

        match mode {
            ViewFormMode::Create => match &self.db {
                DbBackend::Connecting { .. } => {}
                DbBackend::DemoInMemory { .. } => {
                    let exists = self
                        .views_by_table
                        .get(&active_table)
                        .is_some_and(|vs| vs.iter().any(|v| v.name.eq_ignore_ascii_case(&name)));
                    if exists {
                        if let Some(ActiveSheet::ViewForm(form)) = &mut self.active_sheet {
                            form.error = Some(format!("A view named `{name}` already exists."));
                        }
                        cx.notify();
                        return;
                    }
                    let id = self.next_demo_view_id;
                    self.next_demo_view_id += 1;
                    let position = self
                        .views_by_table
                        .get(&active_table)
                        .map_or(0, |v| v.len() as i32);
                    let new_view = ViewDef {
                        id,
                        table_id,
                        name,
                        view_type,
                        config: ViewConfig::default(),
                        position,
                    };
                    self.views_by_table
                        .entry(active_table.clone())
                        .or_default()
                        .push(new_view);
                    self.active_sheet = None;
                    self.select_view(id, window, cx);
                }
                DbBackend::Connected { core, .. } => {
                    if let Some(ActiveSheet::ViewForm(form)) = &mut self.active_sheet {
                        form.submitting = true;
                        form.error = None;
                    }
                    cx.notify();
                    let core = core.clone();
                    let target = active_table.clone();
                    let name_c = name.clone();
                    let rx = self.tokio.spawn(async move {
                        let created = core
                            .create_view(&target, &name_c, view_type, &ViewConfig::default())
                            .await?;
                        let all = core.list_views(&target).await?;
                        Ok::<_, CoreError>((created, all))
                    });
                    cx.spawn_in(window, async move |weak, cx| {
                        let res = rx.await;
                        let _ = weak.update_in(cx, |this, window, cx| {
                            match res {
                                Ok(Ok((created, all))) => {
                                    this.views_by_table.insert(active_table.clone(), all);
                                    this.active_sheet = None;
                                    if this.active_table_name == active_table {
                                        this.select_view(created.id, window, cx);
                                    }
                                }
                                Ok(Err(err)) => {
                                    if let Some(ActiveSheet::ViewForm(form)) =
                                        &mut this.active_sheet
                                    {
                                        form.submitting = false;
                                        form.error = Some(err.to_string());
                                    }
                                }
                                Err(_) => {
                                    if let Some(ActiveSheet::ViewForm(form)) =
                                        &mut this.active_sheet
                                    {
                                        form.submitting = false;
                                        form.error = Some("Background task stopped.".to_string());
                                    }
                                }
                            }
                            cx.notify();
                        });
                    })
                    .detach();
                }
            },
            ViewFormMode::Rename { view_id } => match &self.db {
                DbBackend::Connecting { .. } => {}
                DbBackend::DemoInMemory { .. } => {
                    if let Some(views) = self.views_by_table.get_mut(&active_table)
                        && let Some(v) = views.iter_mut().find(|v| v.id == view_id)
                    {
                        v.name = name;
                        v.view_type = view_type;
                    }
                    self.active_sheet = None;
                    if self.active_view().is_some_and(|v| v.id == view_id) {
                        self.apply_active_view_to_grid(cx);
                    }
                    cx.notify();
                }
                DbBackend::Connected { core, .. } => {
                    if let Some(ActiveSheet::ViewForm(form)) = &mut self.active_sheet {
                        form.submitting = true;
                        form.error = None;
                    }
                    cx.notify();
                    let core = core.clone();
                    let target = active_table.clone();
                    let name_c = name.clone();
                    let rx = self.tokio.spawn(async move {
                        let _ = core
                            .update_view(view_id, Some(&name_c), Some(view_type), None)
                            .await?;
                        core.list_views(&target).await
                    });
                    cx.spawn_in(window, async move |weak, cx| {
                        let res = rx.await;
                        let _ = weak.update_in(cx, |this, window, cx| {
                            match res {
                                Ok(Ok(all)) => {
                                    this.views_by_table.insert(active_table.clone(), all);
                                    this.active_sheet = None;
                                    if this.active_table_name == active_table {
                                        this.sync_filter_input_from_active_view(window, cx);
                                        this.apply_active_view_to_grid(cx);
                                    }
                                }
                                Ok(Err(err)) => {
                                    if let Some(ActiveSheet::ViewForm(form)) =
                                        &mut this.active_sheet
                                    {
                                        form.submitting = false;
                                        form.error = Some(err.to_string());
                                    }
                                }
                                Err(_) => {
                                    if let Some(ActiveSheet::ViewForm(form)) =
                                        &mut this.active_sheet
                                    {
                                        form.submitting = false;
                                        form.error = Some("Background task stopped.".to_string());
                                    }
                                }
                            }
                            cx.notify();
                        });
                    })
                    .detach();
                }
            },
        }
    }

    pub fn delete_view(&mut self, view_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.active_table_name.is_empty() {
            return;
        }
        let active_table = self.active_table_name.clone();
        if self.views_for_active_table().len() <= 1 {
            self.set_warning_banner("A table must keep at least one view.".to_string(), cx);
            return;
        }
        match &self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { .. } => {
                if let Some(views) = self.views_by_table.get_mut(&active_table) {
                    views.retain(|v| v.id != view_id);
                    if let Some(first) = views.first() {
                        let next_id = first.id;
                        if self.active_view_id_by_table.get(&active_table).copied()
                            == Some(view_id)
                        {
                            self.active_view_id_by_table
                                .insert(active_table.clone(), next_id);
                        }
                    }
                }
                self.sync_filter_input_from_active_view(window, cx);
                self.apply_active_view_to_grid(cx);
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let target = active_table.clone();
                let rx = self.tokio.spawn(async move {
                    core.delete_view(view_id).await?;
                    core.list_views(&target).await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        match res {
                            Ok(Ok(views)) => {
                                if !views.is_empty() {
                                    let next_id = this
                                        .active_view_id_by_table
                                        .get(&active_table)
                                        .copied()
                                        .filter(|id| views.iter().any(|v| v.id == *id))
                                        .unwrap_or_else(|| views[0].id);
                                    this.views_by_table.insert(active_table.clone(), views);
                                    this.active_view_id_by_table
                                        .insert(active_table.clone(), next_id);
                                    if this.active_table_name == active_table {
                                        this.sync_filter_input_from_active_view(window, cx);
                                        this.apply_active_view_to_grid(cx);
                                    }
                                }
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to delete view: {err}"),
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

    pub fn set_view_sort(
        &mut self,
        spec: Option<SortSpec>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().snapshot.set_sort(spec.clone());
            table.refresh(cx);
        });
        if let Some(view) = self.active_view_mut() {
            view.config.sort = spec;
        }
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn on_grid_sort_changed(
        &mut self,
        spec: Option<SortSpec>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.active_view_mut() {
            view.config.sort = spec;
        }
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn toggle_column_visibility(
        &mut self,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let total_cols = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .columns
            .len();
        let Some(view) = self.active_view_mut() else {
            return;
        };
        if let Some(pos) = view.config.hidden_columns.iter().position(|n| n == &col_name) {
            view.config.hidden_columns.remove(pos);
        } else {
            if view.config.hidden_columns.len() + 1 >= total_cols {
                self.set_warning_banner(
                    "At least one column must remain visible in this view.".to_string(),
                    cx,
                );
                return;
            }
            view.config.hidden_columns.push(col_name);
        }
        self.apply_active_view_to_grid(cx);
        self.schedule_active_view_save(window, cx);
        cx.notify();
    }

    pub fn show_all_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(view) = self.active_view_mut() {
            view.config.hidden_columns.clear();
        }
        self.apply_active_view_to_grid(cx);
        self.schedule_active_view_save(window, cx);
        cx.notify();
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
                    locale: None,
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
            cache_key: cache_key.clone(),
            hydrated_from_cache,
            offline_error: None,
        };
        self.table_state.update(cx, |table, _| {
            table.delegate_mut().set_read_only(true);
        });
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

            // Eliminate serial RTTs: fetch the initial table (+ refs concurrently), saved Dock
            // layout, and table views in parallel.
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
            let views_fut = async {
                match &target_table {
                    Some(name) => core.list_views(name).await.unwrap_or_default(),
                    None => Vec::new(),
                }
            };
            let (first_loaded_res, saved_layout, first_views) =
                tokio::join!(snapshot_fut, layout_fut, views_fut);
            let first_loaded = first_loaded_res?;
            Ok::<_, CoreError>((core, tables, first_loaded, saved_layout, first_views))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.connect_seq != connect_seq {
                    return;
                }
                match res {
                    Ok(Ok((core, tables, first_loaded, saved_layout, first_views))) => {
                        let db_url = core.store().database_url().to_string();
                        let current_active = this.active_table_name.clone();
                        this.db = DbBackend::Connected {
                            core,
                            cache_key: cache_key.clone(),
                        };
                        this.table_state.update(cx, |table, _| {
                            table.delegate_mut().set_read_only(false);
                        });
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
                            if !first_views.is_empty() {
                                let next_vid = this
                                    .active_view_id_by_table
                                    .get(&loaded_name)
                                    .copied()
                                    .filter(|id| first_views.iter().any(|v| v.id == *id))
                                    .unwrap_or_else(|| first_views[0].id);
                                this.views_by_table.insert(loaded_name.clone(), first_views);
                                this.active_view_id_by_table
                                    .insert(loaded_name.clone(), next_vid);
                            }
                            let user_switched_elsewhere = !current_active.is_empty()
                                && current_active != loaded_name
                                && this.tables.iter().any(|t| t.name == current_active);

                            if user_switched_elsewhere {
                                // User navigated to another cached table while PG was connecting;
                                // keep their selection and immediately revalidate that table.
                                this.revalidate_active_table_from_pg(window, cx);
                                this.load_views_for_table(current_active, window, cx);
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
                                this.sync_filter_input_from_active_view(window, cx);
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
                        if this.layout_needs_save {
                            this.layout_needs_save = false;
                            this.schedule_layout_save(window, cx);
                        }
                        this.start_realtime_listener(db_url, window, cx);
                        this.banner = None;
                    }
                    Ok(Err(err)) => {
                        this.loading_phase = LoadingPhase::Idle;
                        this.live_sync_active = false;
                        let locale = current_locale(cx);
                        if hydrated_from_cache {
                            this.db = DbBackend::Connecting {
                                cache_key: cache_key.clone(),
                                hydrated_from_cache: true,
                                offline_error: Some(err.to_string()),
                            };
                            this.suppress_layout_save = true;
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::OfflineCached,
                                text: locale.banner_pg_unreachable_cached(&err.to_string()),
                            });
                        } else {
                            let banner = BannerMessage {
                                kind: BannerKind::Warning,
                                text: locale.banner_pg_failed_demo(&err.to_string()),
                            };
                            this.fallback_to_demo(err.to_string(), banner, cx);
                        }
                    }
                    Err(_) => {
                        this.loading_phase = LoadingPhase::Idle;
                        this.live_sync_active = false;
                        let locale = current_locale(cx);
                        if hydrated_from_cache {
                            this.db = DbBackend::Connecting {
                                cache_key: cache_key.clone(),
                                hydrated_from_cache: true,
                                offline_error: Some("Background worker stopped.".to_string()),
                            };
                            this.suppress_layout_save = true;
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::OfflineCached,
                                text: locale.banner_pg_worker_stopped_cached().to_string(),
                            });
                        } else {
                            let banner = BannerMessage {
                                kind: BannerKind::Error,
                                text: locale.banner_pg_worker_stopped_demo().to_string(),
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
            RealtimeEvent::ViewsChanged { table } => {
                self.load_views_for_table(table, window, cx);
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
                        let _ = weak.update_in(cx, |this, window, cx| {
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
                                    this.load_views_for_table(target.clone(), window, cx);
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
        self.close_column_popovers(cx);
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
                    self.sync_filter_input_from_active_view(window, cx);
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
                    self.sync_filter_input_from_active_view(window, cx);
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
                    self.sync_filter_input_from_active_view(window, cx);
                    if !self.views_by_table.contains_key(&table_name) {
                        self.load_views_for_table(table_name, window, cx);
                    }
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
                    let _ = weak.update_in(cx, |this, window, cx| {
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
                                    this.sync_filter_input_from_active_view(window, cx);
                                    this.load_views_for_table(table_name.clone(), window, cx);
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
                                if let Some(settings) = &mut this.settings_page {
                                    settings.notice = Some(
                                        current_locale(cx).settings_refresh_done().to_string(),
                                    );
                                }
                            }
                            Ok(Err(err)) if is_current => {
                                let msg = current_locale(cx)
                                    .settings_refresh_failed(&err.to_string());
                                if let Some(settings) = &mut this.settings_page {
                                    settings.notice = Some(msg);
                                } else {
                                    this.banner = Some(BannerMessage {
                                        kind: BannerKind::Error,
                                        text: msg,
                                    });
                                }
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
                        let locale = current_locale(cx);
                        let msg = if created.is_empty() {
                            locale.settings_seed_samples_verified().to_string()
                        } else {
                            locale.settings_seed_samples_created(&created.join(", "))
                        };
                        if let Some(settings) = &mut this.settings_page {
                            settings.notice = Some(msg);
                        } else {
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Info,
                                text: msg,
                            });
                        }
                    }
                    Ok(Err(err)) => {
                        let msg = current_locale(cx).settings_seed_failed(&err.to_string());
                        if let Some(settings) = &mut this.settings_page {
                            settings.notice = Some(msg);
                        } else {
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Error,
                                text: msg,
                            });
                        }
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
                            let locale = current_locale(cx);
                            let msg = if inserted == 0 {
                                locale.settings_seed_10k_loaded().to_string()
                            } else {
                                locale.settings_seed_10k_created(inserted)
                            };
                            if let Some(settings) = &mut this.settings_page {
                                settings.notice = Some(msg);
                            } else {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: msg,
                                });
                            }
                        }
                    }
                    Ok(Err(err)) if is_current => {
                        let msg = current_locale(cx).settings_seed_failed(&err.to_string());
                        if let Some(settings) = &mut this.settings_page {
                            settings.notice = Some(msg);
                        } else {
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Error,
                                text: msg,
                            });
                        }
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

        let sub = cx.subscribe_in(&input, window, |this, state, event, window, cx| {
            match event {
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
            }
        });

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

    fn commit_active_header_edit(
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

        self.rename_column_inline(col_name, original_display_name, next_display_name, window, cx);
    }

    fn rename_column_inline(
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
                let rx = self.tokio.spawn(async move {
                    core.update_column(&active_table, &col_c, &patch).await
                });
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
                                    let snap = this.table_state.read(cx).delegate().snapshot.clone();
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
            let parent_id = if snap.is_tree_view() && as_child_of_selected {
                self.selected_row_id(cx)
            } else if snap.is_tree_view() {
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
                let row_for_undo = row.clone();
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
                self.undo
                    .record(&schema.name, UndoEntry::RowCreated { row: row_for_undo });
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
                                this.undo
                                    .record(&target_table, UndoEntry::RowCreated { row: row.clone() });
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
        let (schema, parent_before_delete, undo_entry) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            (
                snap.schema.clone(),
                snap.row(row_id).and_then(|r| r.parent_id),
                capture_delete_undo(snap, row_id, policy),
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
                        if let Some(entry) = undo_entry {
                            self.undo.record(&schema.name, entry);
                        }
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
                                if let Some(entry) = undo_entry {
                                    this.undo.record(&target_table, entry);
                                }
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
                let table = self.table_state.read(cx);
                let delegate = table.delegate();
                let snap = &delegate.snapshot;
                let vis = snap.visible_row(row_ix).cloned();
                let col = delegate.visible_column(col_ix).cloned();
                let is_tree = snap.is_tree_view();
                vis.zip(col).map(|(v, c)| {
                    let val = snap.cell_value(v.row_id, &c).clone();
                    (v, c, val, is_tree)
                })
            };
            if let Some((vis, col, val, is_tree)) = cell_info {
                if col.col_type == ColType::Boolean && !col.is_formula {
                    let next = !matches!(val, CellValue::Boolean(true));
                    self.commit_cell_value(
                        vis.row_id,
                        col.name,
                        CellValue::Boolean(next),
                        window,
                        cx,
                    );
                } else if vis.has_children && is_tree {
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
            if !snap.is_tree_view() {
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
            if !snap.is_tree_view() {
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
            if !snap.is_tree_view() {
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
            let old_sort_order = snap.row(row_id).map(|r| r.sort_order).unwrap_or(0.0);
            snap.plan_move_row(row_id, new_parent_id, after_sibling)
                .map(|plan| (old_parent_id, old_sort_order, plan))
        };

        let (old_parent_id, old_sort_order, plan) = match plan_res {
            Ok(triple) => triple,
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
        let new_sort_order = match &plan {
            SortOrderPlan::Single(order) => *order,
            SortOrderPlan::Rebalance { new_order, .. } => *new_order,
        };
        let move_undo = UndoEntry::RowMoved {
            row_id,
            old_parent_id,
            old_sort_order,
            new_parent_id,
            new_sort_order,
        };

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
                self.undo.record(&active_table, move_undo);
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
                                this.undo.record(&active_table, move_undo);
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
    // Per-Table Undo / Redo Execution
    // -----------------------------------------------------------------------

    pub fn perform_undo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.is_grid_editing(cx) || self.active_table_name.is_empty()
        {
            return;
        }
        let table = self.active_table_name.clone();
        let Some(entry) = self.undo.pop_undo(&table) else {
            return;
        };
        self.undo.push_redo(&table, entry.clone());
        self.apply_undo_or_redo(table, entry, true, window, cx);
    }

    pub fn perform_redo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) || self.is_grid_editing(cx) || self.active_table_name.is_empty()
        {
            return;
        }
        let table = self.active_table_name.clone();
        let Some(entry) = self.undo.pop_redo(&table) else {
            return;
        };
        self.undo.push_undo_only(&table, entry.clone());
        self.apply_undo_or_redo(table, entry, false, window, cx);
    }

    fn apply_undo_or_redo(
        &mut self,
        target_table: String,
        entry: UndoEntry,
        is_undo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let verb = if is_undo { "Undid" } else { "Redid" };
        let label = entry.label();
        let schema = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .clone();

        match entry {
            UndoEntry::CellEdit {
                row_id,
                col_name,
                old_value,
                new_value,
            } => {
                let target_val = if is_undo { old_value } else { new_value };
                match &mut self.db {
                    DbBackend::Connecting { .. } => {}
                    DbBackend::DemoInMemory { tables, .. } => {
                        let updated = self.table_state.update(cx, |table, cx| {
                            let snap = &mut table.delegate_mut().snapshot;
                            let Some(mut row) = snap.row(row_id).cloned() else {
                                return false;
                            };
                            row.values.insert(col_name.clone(), target_val.clone());
                            row.row_version += 1;
                            row.updated_at = Utc::now();
                            snap.upsert_row(row);
                            table.refresh(cx);
                            true
                        });
                        if updated {
                            recompute_table_formulas(
                                &self.formula,
                                &self.table_state,
                                &self.selection,
                                &[row_id],
                                cx,
                            );
                            let snap = self.table_state.read(cx).delegate().snapshot.clone();
                            tables.insert(target_table, snap);
                            self.banner = Some(BannerMessage {
                                kind: BannerKind::Info,
                                text: format!("{verb} {label}."),
                            });
                        }
                        cx.notify();
                    }
                    DbBackend::Connected { core, .. } => {
                        let expected_version = self
                            .table_state
                            .read(cx)
                            .delegate()
                            .snapshot
                            .row(row_id)
                            .map(|r| r.row_version)
                            .unwrap_or(1);
                        let store = core.store().clone();
                        let mut patch = BTreeMap::new();
                        patch.insert(col_name, target_val);
                        let rx = self.tokio.spawn(async move {
                            store
                                .update_row(&schema, row_id, &patch, expected_version)
                                .await
                        });
                        cx.spawn_in(window, async move |weak, cx| {
                            let res = rx.await;
                            let _ = weak.update(cx, |this, cx| {
                                match res {
                                    Ok(Ok(committed_row)) => {
                                        let rid = committed_row.id;
                                        if this.active_table_name == target_table {
                                            this.table_state.update(cx, |table, cx| {
                                                table
                                                    .delegate_mut()
                                                    .snapshot
                                                    .upsert_row(committed_row);
                                                table.refresh(cx);
                                            });
                                            this.recompute_active_formulas_for(&[rid], cx);
                                            this.mirror_active_snapshot_to_cache(false, cx);
                                        }
                                        this.banner = Some(BannerMessage {
                                            kind: BannerKind::Info,
                                            text: format!("{verb} {label}."),
                                        });
                                    }
                                    Ok(Err(err)) => {
                                        this.banner = Some(BannerMessage {
                                            kind: BannerKind::Warning,
                                            text: format!("{verb} {label} failed: {err}"),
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
            UndoEntry::RowCreated { row } => {
                if is_undo {
                    // Undo create -> delete the created row.
                    let row_id = row.id;
                    let parent_id = row.parent_id;
                    match &mut self.db {
                        DbBackend::Connecting { .. } => {}
                        DbBackend::DemoInMemory { tables, .. } => {
                            let _ = self.table_state.update(cx, |table, cx| {
                                let r = table
                                    .delegate_mut()
                                    .snapshot
                                    .remove_row_local(row_id, ChildDeletePolicy::Cascade);
                                table.refresh(cx);
                                r
                            });
                            if let Some(pid) = parent_id {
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
                            tables.insert(target_table.clone(), snap);
                            self.tables = summarize_demo_tables(tables);
                            self.selection.update(cx, |ch, cx| {
                                ch.set_selection(target_table, next_sel, cx);
                            });
                            self.banner = Some(BannerMessage {
                                kind: BannerKind::Info,
                                text: format!("{verb} {label}."),
                            });
                            cx.notify();
                        }
                        DbBackend::Connected { core, .. } => {
                            let store = core.store().clone();
                            let rx = self.tokio.spawn(async move {
                                store
                                    .delete_row(&schema, row_id, ChildDeletePolicy::Cascade)
                                    .await
                            });
                            cx.spawn_in(window, async move |weak, cx| {
                                let res = rx.await;
                                let _ = weak.update(cx, |this, cx| {
                                    match res {
                                        Ok(Ok(deleted)) => {
                                            if let Some(sum) = this
                                                .tables
                                                .iter_mut()
                                                .find(|t| t.name == target_table)
                                            {
                                                sum.row_count =
                                                    (sum.row_count - deleted as i64).max(0);
                                            }
                                            if this.active_table_name == target_table {
                                                this.table_state.update(cx, |table, cx| {
                                                    let _ = table
                                                        .delegate_mut()
                                                        .snapshot
                                                        .remove_row_local(
                                                            row_id,
                                                            ChildDeletePolicy::Cascade,
                                                        );
                                                    table.refresh(cx);
                                                });
                                                if let Some(pid) = parent_id {
                                                    this.recompute_active_formulas_for(&[pid], cx);
                                                }
                                                this.mirror_active_snapshot_to_cache(true, cx);
                                            }
                                            this.banner = Some(BannerMessage {
                                                kind: BannerKind::Info,
                                                text: format!("{verb} {label}."),
                                            });
                                        }
                                        Ok(Err(err)) => {
                                            this.banner = Some(BannerMessage {
                                                kind: BannerKind::Warning,
                                                text: format!("{verb} {label} failed: {err}"),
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
                } else {
                    // Redo create -> restore the created row with original ID.
                    self.apply_restore_rows_for_undo(
                        target_table,
                        vec![row],
                        Vec::new(),
                        verb,
                        label,
                        window,
                        cx,
                    );
                }
            }
            UndoEntry::RowsDeleted {
                policy,
                deleted_rows,
                reparented_children,
            } => {
                if is_undo {
                    self.apply_restore_rows_for_undo(
                        target_table,
                        deleted_rows,
                        reparented_children,
                        verb,
                        label,
                        window,
                        cx,
                    );
                } else if let Some(root) = deleted_rows.first() {
                    let row_id = root.id;
                    let parent_id = root.parent_id;
                    match &mut self.db {
                        DbBackend::Connecting { .. } => {}
                        DbBackend::DemoInMemory { tables, .. } => {
                            let _ = self.table_state.update(cx, |table, cx| {
                                let r = table
                                    .delegate_mut()
                                    .snapshot
                                    .remove_row_local(row_id, policy);
                                table.refresh(cx);
                                r
                            });
                            if let Some(pid) = parent_id {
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
                            tables.insert(target_table.clone(), snap);
                            self.tables = summarize_demo_tables(tables);
                            self.selection.update(cx, |ch, cx| {
                                ch.set_selection(target_table, next_sel, cx);
                            });
                            self.banner = Some(BannerMessage {
                                kind: BannerKind::Info,
                                text: format!("{verb} {label}."),
                            });
                            cx.notify();
                        }
                        DbBackend::Connected { core, .. } => {
                            let store = core.store().clone();
                            let rx = self.tokio.spawn(async move {
                                store.delete_row(&schema, row_id, policy).await
                            });
                            cx.spawn_in(window, async move |weak, cx| {
                                let res = rx.await;
                                let _ = weak.update(cx, |this, cx| {
                                    match res {
                                        Ok(Ok(deleted)) => {
                                            if let Some(sum) = this
                                                .tables
                                                .iter_mut()
                                                .find(|t| t.name == target_table)
                                            {
                                                sum.row_count =
                                                    (sum.row_count - deleted as i64).max(0);
                                            }
                                            if this.active_table_name == target_table {
                                                this.table_state.update(cx, |table, cx| {
                                                    let _ = table
                                                        .delegate_mut()
                                                        .snapshot
                                                        .remove_row_local(row_id, policy);
                                                    table.refresh(cx);
                                                });
                                                if let Some(pid) = parent_id {
                                                    this.recompute_active_formulas_for(&[pid], cx);
                                                }
                                                this.mirror_active_snapshot_to_cache(true, cx);
                                            }
                                            this.banner = Some(BannerMessage {
                                                kind: BannerKind::Info,
                                                text: format!("{verb} {label}."),
                                            });
                                        }
                                        Ok(Err(err)) => {
                                            this.banner = Some(BannerMessage {
                                                kind: BannerKind::Warning,
                                                text: format!("{verb} {label} failed: {err}"),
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
            UndoEntry::RowMoved {
                row_id,
                old_parent_id,
                old_sort_order,
                new_parent_id,
                new_sort_order,
            } => {
                let (dest_parent, dest_sort) = if is_undo {
                    (old_parent_id, old_sort_order)
                } else {
                    (new_parent_id, new_sort_order)
                };
                let mut recompute_ids = vec![row_id];
                if let Some(pid) = old_parent_id {
                    recompute_ids.push(pid);
                }
                if let Some(pid) = new_parent_id {
                    recompute_ids.push(pid);
                }
                match &mut self.db {
                    DbBackend::Connecting { .. } => {}
                    DbBackend::DemoInMemory { tables, .. } => {
                        self.table_state.update(cx, |table, cx| {
                            let snap = &mut table.delegate_mut().snapshot;
                            if let Some(row) = snap.rows.get_mut(&row_id) {
                                row.parent_id = dest_parent;
                                row.sort_order = dest_sort;
                                row.row_version += 1;
                                row.updated_at = Utc::now();
                            }
                            if let Some(pid) = dest_parent {
                                snap.tree.expanded.insert(pid);
                            }
                            snap.rebuild_index();
                            table.refresh(cx);
                        });
                        recompute_table_formulas(
                            &self.formula,
                            &self.table_state,
                            &self.selection,
                            &recompute_ids,
                            cx,
                        );
                        let snap = self.table_state.read(cx).delegate().snapshot.clone();
                        tables.insert(target_table, snap);
                        self.select_row_by_id(row_id, cx);
                        self.banner = Some(BannerMessage {
                            kind: BannerKind::Info,
                            text: format!("{verb} {label}."),
                        });
                        cx.notify();
                    }
                    DbBackend::Connected { core, .. } => {
                        let store = core.store().clone();
                        let rx = self.tokio.spawn(async move {
                            store
                                .move_node(&schema, row_id, dest_parent, dest_sort)
                                .await
                        });
                        cx.spawn_in(window, async move |weak, cx| {
                            let res = rx.await;
                            let _ = weak.update(cx, |this, cx| {
                                match res {
                                    Ok(Ok(updated_row)) => {
                                        if this.active_table_name == target_table {
                                            this.table_state.update(cx, |table, cx| {
                                                let snap = &mut table.delegate_mut().snapshot;
                                                if let Some(pid) = dest_parent {
                                                    snap.tree.expanded.insert(pid);
                                                }
                                                snap.upsert_row(updated_row);
                                                table.refresh(cx);
                                            });
                                            this.recompute_active_formulas_for(&recompute_ids, cx);
                                            this.mirror_active_snapshot_to_cache(false, cx);
                                            this.select_row_by_id(row_id, cx);
                                        }
                                        this.banner = Some(BannerMessage {
                                            kind: BannerKind::Info,
                                            text: format!("{verb} {label}."),
                                        });
                                    }
                                    Ok(Err(err)) => {
                                        this.banner = Some(BannerMessage {
                                            kind: BannerKind::Warning,
                                            text: format!("{verb} {label} failed: {err}"),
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
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_restore_rows_for_undo(
        &mut self,
        target_table: String,
        rows: Vec<RowData>,
        reparented_children: Vec<(RowId, Option<RowId>, Option<RowId>)>,
        verb: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if rows.is_empty() {
            return;
        }
        let first_id = rows[0].id;
        let mut recompute_ids: Vec<RowId> = rows.iter().map(|r| r.id).collect();
        if let Some(pid) = rows[0].parent_id {
            recompute_ids.push(pid);
        }
        match &mut self.db {
            DbBackend::Connecting { .. } => {}
            DbBackend::DemoInMemory { tables, .. } => {
                self.table_state.update(cx, |table, cx| {
                    table
                        .delegate_mut()
                        .snapshot
                        .restore_rows_local(&rows, &reparented_children);
                    table.refresh(cx);
                });
                recompute_table_formulas(
                    &self.formula,
                    &self.table_state,
                    &self.selection,
                    &recompute_ids,
                    cx,
                );
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(target_table, snap);
                self.tables = summarize_demo_tables(tables);
                self.select_row_by_id(first_id, cx);
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("{verb} {label}."),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
                let core = core.clone();
                let target_c = target_table.clone();
                let rows_c = rows.clone();
                let reparent_c = reparented_children.clone();
                let rx = self.tokio.spawn(async move {
                    core.restore_rows(&target_c, &rows_c, &reparent_c).await
                });
                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update(cx, |this, cx| {
                        match res {
                            Ok(Ok(restored)) => {
                                let count = restored.len() as i64;
                                if let Some(sum) = this
                                    .tables
                                    .iter_mut()
                                    .find(|t| t.name == target_table)
                                {
                                    sum.row_count += count;
                                }
                                if this.active_table_name == target_table {
                                    this.table_state.update(cx, |table, cx| {
                                        table
                                            .delegate_mut()
                                            .snapshot
                                            .restore_rows_local(&restored, &reparented_children);
                                        table.refresh(cx);
                                    });
                                    this.recompute_active_formulas_for(&recompute_ids, cx);
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                    this.select_row_by_id(first_id, cx);
                                }
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: format!("{verb} {label}."),
                                });
                            }
                            Ok(Err(err)) => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Warning,
                                    text: format!("{verb} {label} failed: {err}"),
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
        let had = self.quick_add_col_popover.take().is_some()
            | self.edit_col_popover.take().is_some();
        if had {
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
        }
    }

    pub fn set_quick_add_col_type(&mut self, ty: ColType, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.quick_add_col_popover {
            form.col_type = ty;
            form.error = None;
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

    pub fn set_edit_col_type(&mut self, ty: ColType, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.col_type = ty;
            form.error = None;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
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

    pub fn set_edit_col_confirm_delete(&mut self, confirm: bool, cx: &mut Context<Self>) {
        if let Some(form) = &mut self.edit_col_popover {
            form.confirm_delete = confirm;
            self.table_state.update(cx, |_, cx| cx.notify());
            cx.notify();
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
        for input in [
            &form.display_name_input,
            &form.choices_input,
            &form.unit_input,
        ] {
            let sub = cx.subscribe_in(input, window, |this, state, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let is_composing =
                        state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                    if !is_composing {
                        this.submit_quick_add_column(window, cx);
                    }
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
        let mut form = EditColumnForm::from_schema(&col, default_ref, window, cx);
        for input in [
            &form.display_name_input,
            &form.choices_input,
            &form.unit_input,
        ] {
            let sub = cx.subscribe_in(input, window, |this, state, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let is_composing =
                        state.update(cx, |s, cx| s.marked_text_range(window, cx).is_some());
                    if !is_composing {
                        this.submit_edit_column(window, cx);
                    }
                }
            });
            form._subscriptions.push(sub);
        }
        // Ensure PopoverState records the grid as previous_focus_handle before
        // syncing open(true) and moving focus into display_name_input via track_focus.
        let table_handle = self.table_state.read(cx).focus_handle(cx);
        window.focus(&table_handle, cx);
        self.edit_col_popover = Some(form);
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

    pub fn open_settings_page(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing) = &mut self.settings_page {
            existing.section = section;
            existing.notice = None;
            cx.notify();
            return;
        }
        let current_url = match &self.db {
            DbBackend::Connected { core, .. } => Some(core.store().database_url().to_string()),
            _ => self.url_override.clone(),
        };
        self.active_sheet = None;
        self.close_column_popovers(cx);
        self.settings_page = Some(SettingsForm::new(
            section,
            current_url.as_deref(),
            window,
            cx,
        ));
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn toggle_settings_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_page.is_some() {
            self.close_settings_page(window, cx);
        } else {
            self.open_settings_page(SettingsSection::General, window, cx);
        }
    }

    pub fn close_settings_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_page = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub fn clear_local_disk_cache(&mut self, cx: &mut Context<Self>) {
        let locale = current_locale(cx);
        let msg = if let (Some(disk_cache), Some(cache_key)) =
            (&self.disk_cache, self.cache_key().map(str::to_string))
        {
            match disk_cache.clear_namespace(&cache_key) {
                Ok(()) => {
                    self.table_cache.clear();
                    locale.settings_cache_cleared_disk().to_string()
                }
                Err(err) => locale.settings_cache_clear_failed(&err.to_string()),
            }
        } else {
            self.table_cache.clear();
            locale.settings_cache_cleared_mem().to_string()
        };
        if let Some(form) = &mut self.settings_page {
            form.notice = Some(msg);
        }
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

    fn submit_rename_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            DbBackend::DemoInMemory { tables, .. } => {
                if let Some(snap) = tables.get_mut(&table_name) {
                    snap.schema.display_name = display_name.clone();
                    snap.schema.tree_enabled = tree_enabled;
                    snap.rebuild_index();
                }
                if self.active_table_name == table_name {
                    self.table_state.update(cx, |table, cx| {
                        let snap = &mut table.delegate_mut().snapshot;
                        snap.schema.display_name = display_name.clone();
                        snap.schema.tree_enabled = tree_enabled;
                        snap.rebuild_index();
                        table.refresh(cx);
                    });
                }
                self.tables = summarize_demo_tables(tables);
                self.active_sheet = None;
                self.banner = Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: format!("Updated table `{display_name}` (Demo mode)."),
                });
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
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
            DbBackend::DemoInMemory { tables, .. } => {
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
                    delegate.rebuild_visible_columns();
                    delegate.snapshot.schema.clone()
                });
                let (ref_index, ref_schemas) = build_demo_refs_for(&new_schema_for_refs, tables);
                self.quick_add_col_popover = None;
                self.table_state.update(cx, |table, cx| {
                    let delegate = table.delegate_mut();
                    delegate.ref_index = ref_index;
                    delegate.ref_schemas = ref_schemas;
                    table.refresh(cx);
                });
                let handle = self.table_state.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
                let snap = self.table_state.read(cx).delegate().snapshot.clone();
                tables.insert(active_table, snap);
                self.selection
                    .update(cx, |ch, cx| ch.notify_data_updated(cx));
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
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
            DbBackend::DemoInMemory { tables, .. } => {
                let formula = self.formula.clone();
                let res = self.table_state.update(cx, |table, cx| {
                    let delegate = table.delegate_mut();
                    delegate.active_edit = None;
                    let r = delegate.snapshot.update_column_local(&col_name, &patch);
                    if r.is_ok() {
                        delegate.rebuild_visible_columns();
                        if delegate.snapshot.schema.has_formula_columns() {
                            let _ = formula
                                .evaluate_snapshot(&mut delegate.snapshot, &delegate.ref_index);
                        }
                        table.refresh(cx);
                    }
                    r
                });
                match res {
                    Ok(_updated_col) => {
                        let new_schema = self
                            .table_state
                            .read(cx)
                            .delegate()
                            .snapshot
                            .schema
                            .clone();
                        let (ref_index, ref_schemas) = build_demo_refs_for(&new_schema, tables);
                        self.edit_col_popover = None;
                        self.table_state.update(cx, |table, cx| {
                            let delegate = table.delegate_mut();
                            delegate.ref_index = ref_index;
                            delegate.ref_schemas = ref_schemas;
                            table.refresh(cx);
                        });
                        let handle = self.table_state.read(cx).focus_handle(cx);
                        window.focus(&handle, cx);
                        let snap = self.table_state.read(cx).delegate().snapshot.clone();
                        tables.insert(active_table.clone(), snap);
                        if type_changed {
                            self.undo.clear_table(&active_table);
                        }
                        self.selection
                            .update(cx, |ch, cx| ch.notify_data_updated(cx));
                    }
                    Err(err) => {
                        if let Some(form) = &mut self.edit_col_popover {
                            form.error = Some(err.to_string());
                        }
                        self.table_state.update(cx, |_, cx| cx.notify());
                    }
                }
                cx.notify();
            }
            DbBackend::Connected { core, .. } => {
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
                    delegate.active_header_edit = None;
                    let r = delegate.snapshot.drop_column_local(&col_name);
                    if r.is_ok() {
                        delegate.rebuild_visible_columns();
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
                tables.insert(active_table.clone(), snap);
                self.undo.clear_table(&active_table);
                if let Some(views) = self.views_by_table.get_mut(&active_table) {
                    for v in views.iter_mut() {
                        v.config.hidden_columns.retain(|n| n != &col_name);
                        v.config.column_order.retain(|n| n != &col_name);
                    }
                }
                self.selection
                    .update(cx, |ch, cx| ch.notify_data_updated(cx));
                let was_open = self.edit_col_popover.take().is_some();
                self.table_state.update(cx, |_, cx| cx.notify());
                if was_open {
                    let handle = self.table_state.read(cx).focus_handle(cx);
                    window.focus(&handle, cx);
                }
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
                    let _ = weak.update_in(cx, |this, window, cx| {
                        match res {
                            Ok(Ok(loaded)) => {
                                this.record_loaded_into_cache(&loaded, false, cx);
                                this.undo.clear_table(&target);
                                if let Some(views) = this.views_by_table.get_mut(&target) {
                                    for v in views.iter_mut() {
                                        v.config.hidden_columns.retain(|n| n != &col_name);
                                        v.config.column_order.retain(|n| n != &col_name);
                                    }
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
                                    form.error = Some(err.to_string());
                                    form.confirm_delete = false;
                                }
                                this.table_state.update(cx, |_, cx| cx.notify());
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
                self.undo.clear_table(&table_name);
                self.views_by_table.remove(&table_name);
                self.active_view_id_by_table.remove(&table_name);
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
                                this.undo.clear_table(&table_name);
                                this.views_by_table.remove(&table_name);
                                this.active_view_id_by_table.remove(&table_name);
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

    fn set_locale_preference(
        &mut self,
        pref: LocalePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = I18n::with_preference(pref);
        let locale = next.locale;
        cx.set_global(next);

        let config_val = match pref {
            LocalePreference::System => None,
            _ => Some(pref.as_config_str()),
        };
        if let Err(err) = TeabloomConfig::save_locale_preference(config_val) {
            tracing::warn!("Failed to persist locale preference: {err}");
        }

        self.filter_input.update(cx, |input, cx| {
            input.set_placeholder(locale.filter_placeholder(), window, cx);
        });
        self.table_state.update(cx, |table, cx| {
            table.refresh(cx);
        });
        self.dock_area.update(cx, |_, cx| {
            cx.notify();
        });
        cx.set_menus(build_app_menus(locale));
        window.refresh();
        cx.notify();
    }

    fn submit_connection_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_url = match &self.settings_page {
            Some(settings) => settings
                .connection
                .url_input
                .read(cx)
                .value()
                .trim()
                .to_string(),
            None => return,
        };
        let cfg = TeabloomConfig {
            database_url: raw_url,
            locale: None,
        };
        let validated_url = match cfg.validate() {
            Ok(u) => u,
            Err(err) => {
                if let Some(settings) = &mut self.settings_page {
                    settings.connection.error = Some(err.to_string());
                    settings.connection.status = None;
                }
                cx.notify();
                return;
            }
        };

        let locale = current_locale(cx);
        if let Some(settings) = &mut self.settings_page {
            settings.connection.testing = true;
            settings.connection.error = None;
            settings.connection.status = Some(locale.status_connecting().to_string());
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
                let locale = current_locale(cx);
                match res {
                    Ok(Ok(())) => {
                        let save_cfg = TeabloomConfig {
                            database_url: validated_url.clone(),
                            locale: None,
                        };
                        match save_cfg.save_to_default_path() {
                            Ok(_saved_path) => {
                                this.url_override = Some(validated_url);
                                this.table_cache.clear();
                                this.settings_page = None;
                                this.banner = None;
                                this.focus_handle.focus(window, cx);
                                this.connect_postgres(window, cx);
                            }
                            Err(err) => {
                                if let Some(settings) = &mut this.settings_page {
                                    settings.connection.testing = false;
                                    settings.connection.status = None;
                                    settings.connection.error = Some(
                                        locale.settings_conn_save_failed(&err.to_string()),
                                    );
                                }
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        if let Some(settings) = &mut this.settings_page {
                            settings.connection.testing = false;
                            settings.connection.status = None;
                            settings.connection.error =
                                Some(locale.settings_conn_failed(&err.to_string()));
                        }
                    }
                    Err(_) => {
                        if let Some(settings) = &mut this.settings_page {
                            settings.connection.testing = false;
                            settings.connection.status = None;
                            settings.connection.error =
                                Some(locale.settings_conn_worker_stopped().to_string());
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
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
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
            theme::live_accent(is_dark)
        } else if is_offline_cached {
            theme::error_color(is_dark)
        } else {
            theme::warning_color(is_dark)
        };
        let status_label = match (&self.db, &self.loading_phase) {
            (_, LoadingPhase::ConnectingInitial { .. }) => locale.status_connecting(),
            (_, LoadingPhase::RevalidatingCache { .. }) => locale.status_syncing(),
            (
                DbBackend::Connecting {
                    offline_error: Some(_),
                    ..
                },
                _,
            ) => locale.status_offline_ro(),
            (DbBackend::Connecting { .. }, _) => locale.status_connecting(),
            (DbBackend::Connected { .. }, LoadingPhase::Seeding { .. }) => locale.status_seeding(),
            (DbBackend::Connected { .. }, _) => {
                if self.live_sync_active {
                    locale.status_live()
                } else {
                    locale.status_connected()
                }
            }
            (DbBackend::DemoInMemory { .. }, _) => locale.status_demo(),
        };

        v_flex()
            .w(px(240.0))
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
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::Leaf)
                                            .size(px(14.0))
                                            .text_color(theme::live_accent(is_dark)),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child("Teabloom"),
                                    ),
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
                                    .w(px(6.0))
                                    .h(px(6.0))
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
                                    .child(locale.sidebar_tables()),
                            )
                            .child(
                                Button::new("btn-new-table")
                                    .xsmall()
                                    .ghost()
                                    .disabled(self.is_read_only() || is_connecting)
                                    .icon(IconName::Plus)
                                    .label(locale.btn_new())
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
                                _ => px(132.0),
                            };
                            h_flex()
                                .w_full()
                                .px_2()
                                .py_2()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Skeleton::new()
                                                .w(px(14.0))
                                                .h(px(14.0))
                                                .rounded(px(4.0)),
                                        )
                                        .child(
                                            Skeleton::new().w(width).h(px(12.0)).rounded(px(4.0)),
                                        ),
                                )
                                .child(
                                    Skeleton::new()
                                        .secondary()
                                        .w(px(24.0))
                                        .h(px(10.0))
                                        .rounded(px(4.0)),
                                )
                        }))
                    })
                    .when(!show_sidebar_skeleton, |el| {
                        let is_read_only = self.is_read_only();
                        let ws_weak = cx.entity().downgrade();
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
                            let tbl_name_menu = tbl.name.clone();
                            let ws_menu = ws_weak.clone();
                            let menu_disabled = is_read_only || is_connecting;
                            h_flex()
                                .id(("sidebar-table", tbl.id as usize))
                                .w_full()
                                .px_2()
                                .py_1()
                                .gap_1()
                                .rounded(px(6.0))
                                .items_center()
                                .justify_between()
                                .bg(if is_active {
                                    theme.secondary
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .hover(|s| s.bg(theme.secondary.opacity(0.7)))
                                .child(
                                    h_flex()
                                        .id(("sidebar-table-select", tbl.id as usize))
                                        .flex_1()
                                        .min_w_0()
                                        .py(px(2.0))
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .cursor_pointer()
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
                                                        IconName::ListTree
                                                    } else {
                                                        IconName::Table2
                                                    })
                                                    .size(px(14.0))
                                                    .text_color(if is_active {
                                                        theme::live_accent(is_dark)
                                                    } else {
                                                        theme.muted_foreground
                                                    }),
                                                )
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(if is_active {
                                                            gpui_kit::FontWeight::MEDIUM
                                                        } else {
                                                            gpui_kit::FontWeight::NORMAL
                                                        })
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
                                                .flex_shrink_0()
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
                                                        .child(format_i64(tbl.row_count)),
                                                ),
                                        ),
                                )
                                .child(
                                    Button::new(("sidebar-tbl-menu", tbl.id as usize))
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .disabled(menu_disabled)
                                        .icon(IconName::Ellipsis)
                                        .dropdown_menu(move |menu, _window, _cx| {
                                            let ws_r = ws_menu.clone();
                                            let tn_r = tbl_name_menu.clone();
                                            let ws_d = ws_menu.clone();
                                            let tn_d = tbl_name_menu.clone();
                                            menu.item(
                                                PopupMenuItem::new(locale.menu_rename_table())
                                                    .icon(IconName::Settings2)
                                                    .on_click(move |_, window, cx| {
                                                        let _ = ws_r.update(cx, |ws, cx| {
                                                            ws.open_rename_table_sheet(
                                                                tn_r.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    }),
                                            )
                                            .separator()
                                            .item(
                                                PopupMenuItem::new(locale.menu_delete_table())
                                                    .icon(IconName::Trash)
                                                    .on_click(move |_, _window, cx| {
                                                        let _ = ws_d.update(cx, |ws, cx| {
                                                            ws.request_drop_table(tn_d.clone(), cx);
                                                        });
                                                    }),
                                            )
                                        }),
                                )
                        }))
                    }),
            )
            .child(
                h_flex()
                    .px_2()
                    .py_2()
                    .gap_1()
                    .items_center()
                    .justify_between()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("btn-open-settings")
                            .small()
                            .ghost()
                            .icon(IconName::Settings)
                            .label(locale.btn_settings())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_settings_page(SettingsSection::General, window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-refresh-footer")
                            .small()
                            .ghost()
                            .loading(is_refreshing)
                            .icon(IconName::RefreshCw)
                            .tooltip(locale.btn_refresh_tables())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_current_table(window, cx);
                            })),
                    ),
            )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let (title, is_tree_view, visible, total, all_cols) = {
            let snap = &self.table_state.read(cx).delegate().snapshot;
            (
                snap.schema.display_name.clone(),
                snap.is_tree_view(),
                snap.visible_count(),
                snap.total_rows(),
                snap.schema
                    .columns
                    .iter()
                    .map(|c| (c.name.clone(), c.display_name.clone()))
                    .collect::<Vec<_>>(),
            )
        };
        let hidden_cols: HashSet<String> = self
            .active_view()
            .map(|v| v.config.hidden_columns.iter().cloned().collect())
            .unwrap_or_default();
        let hidden_count = hidden_cols.len();
        let is_read_only = self.is_read_only();
        let is_blocking = self.loading_phase.is_blocking_grid();
        let write_disabled = is_read_only || is_blocking;
        let can_undo = self.undo.can_undo(&self.active_table_name);
        let can_redo = self.undo.can_redo(&self.active_table_name);
        let phase_badge = self.loading_phase.short_label(locale);
        let ws_weak = cx.entity().downgrade();

        h_flex()
            .w_full()
            .min_w_0()
            .h(px(44.0))
            .px_3()
            .gap_3()
            .items_center()
            .justify_between()
            .overflow_hidden()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .overflow_hidden()
                    .child(
                        div()
                            .min_w_0()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title),
                    )
                    .when(!is_blocking, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(locale.row_count_compact(visible, total)),
                        )
                    })
                    .when(is_read_only && !is_blocking, |el| {
                        let warn = theme::warning_color(is_dark);
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(warn.opacity(0.12))
                                .text_xs()
                                .text_color(warn)
                                .child(locale.read_only_badge()),
                        )
                    })
                    .when_some(phase_badge, |el, label| {
                        el.child(
                            h_flex()
                                .flex_shrink_0()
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
                    .min_w_0()
                    .flex_shrink(1.0)
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(168.0))
                            .min_w(px(88.0))
                            .flex_shrink(1.0)
                            .child(Input::new(&self.filter_input).small().disabled(is_blocking)),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .when(!all_cols.is_empty() && !is_blocking, |el| {
                        let fields_label = locale.fields_label(hidden_count);
                        let cols_for_menu = all_cols.clone();
                        let hidden_for_menu = hidden_cols.clone();
                        let ws_fields = ws_weak.clone();
                        el.child(
                            Button::new("btn-fields-visibility")
                                .small()
                                .ghost()
                                .icon(if hidden_count > 0 {
                                    IconName::EyeOff
                                } else {
                                    IconName::Eye
                                })
                                .label(fields_label)
                                .dropdown_menu(move |mut menu, _window, _cx| {
                                    for (col_name, col_title) in &cols_for_menu {
                                        let is_vis = !hidden_for_menu.contains(col_name);
                                        let ws_t = ws_fields.clone();
                                        let cn = col_name.clone();
                                        menu = menu.item(
                                            PopupMenuItem::new(col_title.clone())
                                                .checked(is_vis)
                                                .on_click(move |_, window, cx| {
                                                    let _ = ws_t.update(cx, |ws, cx| {
                                                        ws.toggle_column_visibility(
                                                            cn.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }),
                                        );
                                    }
                                    if !hidden_for_menu.is_empty() {
                                        let ws_all = ws_fields.clone();
                                        menu = menu.separator().item(
                                            PopupMenuItem::new(locale.show_all_columns()).on_click(
                                                move |_, window, cx| {
                                                    let _ = ws_all.update(cx, |ws, cx| {
                                                        ws.show_all_columns(window, cx);
                                                    });
                                                },
                                            ),
                                        );
                                    }
                                    menu
                                }),
                        )
                    })
                    .when(is_tree_view && !is_blocking, |el| {
                        let ws_fold = ws_weak.clone();
                        el.child(
                            Button::new("btn-tree-fold")
                                .small()
                                .ghost()
                                .icon(IconName::ChevronsUpDown)
                                .tooltip(format!(
                                    "{} / {}",
                                    locale.expand_all(),
                                    locale.collapse_all()
                                ))
                                .dropdown_menu(move |menu, _window, _cx| {
                                    let ws_e = ws_fold.clone();
                                    let ws_c = ws_fold.clone();
                                    menu.item(
                                        PopupMenuItem::new(locale.expand_all())
                                            .icon(IconName::UnfoldVertical)
                                            .on_click(move |_, _window, cx| {
                                                let _ = ws_e.update(cx, |ws, cx| {
                                                    ws.table_state.update(cx, |table, cx| {
                                                        table.delegate_mut().snapshot.expand_all();
                                                        table.refresh(cx);
                                                    });
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new(locale.collapse_all())
                                            .icon(IconName::FoldVertical)
                                            .on_click(move |_, _window, cx| {
                                                let _ = ws_c.update(cx, |ws, cx| {
                                                    ws.table_state.update(cx, |table, cx| {
                                                        table
                                                            .delegate_mut()
                                                            .snapshot
                                                            .collapse_all();
                                                        table.refresh(cx);
                                                    });
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                }),
                        )
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(2.0))
                            .child(
                                Button::new("btn-undo")
                                    .small()
                                    .ghost()
                                    .disabled(write_disabled || !can_undo)
                                    .icon(IconName::Undo2)
                                    .tooltip(format!("{} (Cmd+Z)", locale.menu_undo()))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.perform_undo(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-redo")
                                    .small()
                                    .ghost()
                                    .disabled(write_disabled || !can_redo)
                                    .icon(IconName::Redo2)
                                    .tooltip(format!("{} (Shift+Cmd+Z)", locale.menu_redo()))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.perform_redo(window, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(2.0))
                            .child(
                                Button::new("btn-add-row")
                                    .small()
                                    .primary()
                                    .disabled(write_disabled)
                                    .icon(IconName::Plus)
                                    .label(locale.btn_new_row())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_row(false, window, cx);
                                    })),
                            )
                            .when(is_tree_view, |el| {
                                let ws_add = ws_weak.clone();
                                el.child(
                                    Button::new("btn-add-row-menu")
                                        .small()
                                        .ghost()
                                        .compact()
                                        .disabled(write_disabled)
                                        .icon(IconName::ChevronDown)
                                        .tooltip(locale.menu_new_child_row())
                                        .dropdown_menu(move |menu, _window, _cx| {
                                            let ws_s = ws_add.clone();
                                            let ws_c = ws_add.clone();
                                            menu.item(
                                                PopupMenuItem::new(locale.menu_new_sibling_row())
                                                    .icon(IconName::Plus)
                                                    .on_click(move |_, window, cx| {
                                                        let _ = ws_s.update(cx, |ws, cx| {
                                                            ws.add_row(false, window, cx);
                                                        });
                                                    }),
                                            )
                                            .item(
                                                PopupMenuItem::new(locale.menu_new_child_row())
                                                    .icon(IconName::CornerDownRight)
                                                    .on_click(move |_, window, cx| {
                                                        let _ = ws_c.update(cx, |ws, cx| {
                                                            ws.add_row(true, window, cx);
                                                        });
                                                    }),
                                            )
                                        }),
                                )
                            }),
                    ),
                ),
            )
    }

    fn render_view_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.active_table_name.is_empty() || self.loading_phase.is_blocking_grid() {
            return None;
        }
        let views = self.views_for_active_table();
        if views.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let locale = current_locale(cx);
        let active_vid = self.active_view().map(|v| v.id);
        let tree_enabled = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .schema
            .tree_enabled;
        let can_delete = views.len() > 1;
        let write_disabled = self.is_read_only();
        let ws_weak = cx.entity().downgrade();

        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .px_3()
                .py_1()
                .gap_1()
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.sidebar)
                .children(views.iter().map(|v| {
                    let vid = v.id;
                    let is_active = active_vid == Some(vid);
                    let vtype = v.view_type;
                    let icon = match vtype {
                        ViewType::TreeGrid => IconName::ListTree,
                        ViewType::Grid => IconName::Table2,
                    };
                    let view_label = if v.name == "Default" {
                        locale.view_default_name().to_string()
                    } else {
                        v.name.clone()
                    };
                    let ws_m = ws_weak.clone();
                    h_flex()
                        .id(("view-pill", vid as usize))
                        .px_2()
                        .py(px(3.0))
                        .gap_1()
                        .items_center()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(if is_active {
                            theme.border
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .bg(if is_active {
                            theme.background
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .hover(|s| {
                            if is_active {
                                s
                            } else {
                                s.bg(theme.secondary.opacity(0.6))
                            }
                        })
                        .child(
                            h_flex()
                                .id(("view-pill-select", vid as usize))
                                .items_center()
                                .gap_1()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_view(vid, window, cx);
                                }))
                                .child(Icon::new(icon).size(px(12.0)).text_color(if is_active {
                                    theme.foreground
                                } else {
                                    theme.muted_foreground
                                }))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(if is_active {
                                            gpui_kit::FontWeight::MEDIUM
                                        } else {
                                            gpui_kit::FontWeight::NORMAL
                                        })
                                        .text_color(if is_active {
                                            theme.foreground
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .child(view_label),
                                ),
                        )
                        .when(is_active, |el| {
                            el.child(
                                Button::new(("view-pill-menu", vid as usize))
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .disabled(write_disabled)
                                    .icon(IconName::Ellipsis)
                                    .dropdown_menu(move |mut menu, _window, _cx| {
                                        let ws_r = ws_m.clone();
                                        menu = menu.item(
                                            PopupMenuItem::new(locale.menu_rename_view())
                                                .icon(IconName::Settings2)
                                                .on_click(move |_, window, cx| {
                                                    let _ = ws_r.update(cx, |ws, cx| {
                                                        ws.open_rename_view_sheet(vid, window, cx);
                                                    });
                                                }),
                                        );
                                        if tree_enabled {
                                            let ws_t = ws_m.clone();
                                            let toggle_label = match vtype {
                                                ViewType::TreeGrid => locale.menu_switch_flat(),
                                                ViewType::Grid => locale.menu_switch_tree(),
                                            };
                                            menu = menu.item(
                                                PopupMenuItem::new(toggle_label).on_click(
                                                    move |_, window, cx| {
                                                        let _ = ws_t.update(cx, |ws, cx| {
                                                            ws.toggle_view_type(vid, window, cx);
                                                        });
                                                    },
                                                ),
                                            );
                                        }
                                        let ws_d = ws_m.clone();
                                        menu = menu.separator().item(
                                            PopupMenuItem::new(locale.menu_delete_view())
                                                .icon(IconName::Trash)
                                                .disabled(!can_delete)
                                                .on_click(move |_, window, cx| {
                                                    let _ = ws_d.update(cx, |ws, cx| {
                                                        ws.delete_view(vid, window, cx);
                                                    });
                                                }),
                                        );
                                        menu
                                    }),
                            )
                        })
                }))
                .child(
                    Button::new("btn-add-view")
                        .xsmall()
                        .ghost()
                        .disabled(write_disabled)
                        .icon(IconName::Plus)
                        .label(locale.btn_add_view())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_create_view_sheet(window, cx);
                        })),
                ),
        )
    }

    fn render_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let banner = self.banner.as_ref()?;
        let theme = cx.theme();
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let (bg, border, text_col) = match &banner.kind {
            BannerKind::Info => (theme.muted, theme.border, theme.foreground),
            BannerKind::Warning
            | BannerKind::OfflineCached
            | BannerKind::VersionConflict
            | BannerKind::ConfirmDeleteChildren { .. } => {
                let warn = theme::warning_color(is_dark);
                (warn.opacity(0.10), warn.opacity(0.28), theme.foreground)
            }
            BannerKind::Error | BannerKind::ConfirmDeleteTable { .. } => {
                let err = theme::error_color(is_dark);
                (err.opacity(0.10), err.opacity(0.28), theme.foreground)
            }
        };

        let kind = banner.kind.clone();
        let text = banner.text.clone();

        Some(
            h_flex()
                .w_full()
                .px_3()
                .py_2()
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
                                        .label(locale.btn_reparent_children())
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
                                        .label(locale.btn_delete_subtree())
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
                                    .label(locale.btn_reload_table())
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
                                        .label(locale.btn_confirm_delete_table())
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
                                    .label(locale.btn_retry_connect())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.connect_postgres(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-config-pg-offline")
                                    .small()
                                    .ghost()
                                    .label(locale.btn_configure_pg())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_settings_page(
                                            SettingsSection::Database,
                                            window,
                                            cx,
                                        );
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
                                        .label(locale.btn_connect_pg())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_settings_page(
                                                SettingsSection::Database,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            },
                        )
                        .child(
                            Button::new("btn-dismiss-banner")
                                .small()
                                .ghost()
                                .label(locale.btn_dismiss())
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
        let locale = current_locale(cx);
        let is_dark = theme.is_dark();
        let err_color = theme::error_color(is_dark);
        let available_tables: Vec<String> = self.tables.iter().map(|t| t.name.clone()).collect();

        match sheet {
            ActiveSheet::CreateTable(form) => {
                let tree_enabled = form.tree_enabled;
                let show_advanced = form.show_advanced;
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
                                .px_2()
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(if selected {
                                    theme.primary
                                } else {
                                    theme.border
                                })
                                .bg(if selected {
                                    theme.primary.opacity(0.12)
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
                                .child(col_type_label(ty, locale)),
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
                                            .label(locale.btn_delete())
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
                                .child(locale.field_reference_target()),
                        );
                        for (t_idx, tname) in available_tables.iter().enumerate() {
                            let selected = cur_ref.as_deref() == Some(tname.as_str());
                            let t_c = tname.clone();
                            ref_pills = ref_pills.child(
                                div()
                                    .id(("ct-ref", idx * 64 + t_idx))
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(if selected {
                                        theme.primary
                                    } else {
                                        theme.border
                                    })
                                    .bg(if selected {
                                        theme.primary.opacity(0.12)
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
                                        .child(locale.field_stepper()),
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
                                        .child(locale.sheet_create_table_title()),
                                )
                                .child(
                                    Button::new("btn-close-create-table")
                                        .xsmall()
                                        .ghost()
                                        .label(locale.btn_close())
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
                                                .child(locale.field_display_name()),
                                        )
                                        .child(Input::new(&form.display_name_input).small()),
                                )
                                .when(show_advanced, |el| {
                                    el.child(
                                        v_flex()
                                            .flex_1()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .child(locale.field_table_id()),
                                            )
                                            .child(Input::new(&form.table_id_input).small()),
                                    )
                                })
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
                                                .child(locale.field_tree_hierarchy()),
                                        ),
                                ),
                        )
                        .child(
                            h_flex().items_center().justify_between().child(
                                Button::new("btn-ct-toggle-advanced")
                                    .xsmall()
                                    .ghost()
                                    .icon(if show_advanced {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .label(if show_advanced {
                                        locale.toggle_advanced_open()
                                    } else {
                                        locale.toggle_advanced_closed()
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(ActiveSheet::CreateTable(f)) =
                                            &mut this.active_sheet
                                        {
                                            f.show_advanced = !f.show_advanced;
                                            cx.notify();
                                        }
                                    })),
                            ),
                        )
                        .when(show_advanced, |el| {
                            el.child(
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
                                                    .child(locale.initial_columns_heading()),
                                            )
                                            .child(
                                                Button::new("btn-ct-add-col")
                                                    .xsmall()
                                                    .outline()
                                                    .icon(IconName::Plus)
                                                    .label(locale.btn_add_field())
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
                        })
                        .when_some(error_text, |el, msg| {
                            el.child(div().text_xs().text_color(err_color).child(msg))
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
                                        .label(locale.btn_create_table())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_create_table(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("btn-cancel-create-table")
                                        .small()
                                        .ghost()
                                        .label(locale.btn_cancel())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_sheet(cx);
                                        })),
                                ),
                        )
                        .into_any_element(),
                )
            }
            ActiveSheet::RenameTable(form) => {
                let table_name = form.table_name.clone();
                let tree_enabled = form.tree_enabled;
                let submitting = form.submitting;
                let error_text = form.error.clone();
                let can_delete_table = self.tables.len() > 1;
                let drop_name = table_name.clone();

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
                                        .child(locale.sheet_table_settings_title(&table_name)),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .when(can_delete_table, |el| {
                                            el.child(
                                                Button::new("btn-rename-sheet-delete-table")
                                                    .xsmall()
                                                    .danger()
                                                    .label(locale.menu_delete_table())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.request_drop_table(
                                                            drop_name.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("btn-close-rename-table")
                                                .xsmall()
                                                .ghost()
                                                .label(locale.btn_close())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.close_sheet(cx);
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_1()
                                        .child(Input::new(&form.display_name_input).small()),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Checkbox::new("rt-tree-enabled")
                                                .checked(tree_enabled)
                                                .on_click(cx.listener(|this, next, _, cx| {
                                                    if let Some(ActiveSheet::RenameTable(f)) =
                                                        &mut this.active_sheet
                                                    {
                                                        f.tree_enabled = *next;
                                                        cx.notify();
                                                    }
                                                })),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.foreground)
                                                .child(locale.field_tree_hierarchy()),
                                        ),
                                )
                                .child(
                                    Button::new("btn-submit-rename-table")
                                        .small()
                                        .primary()
                                        .loading(submitting)
                                        .disabled(submitting)
                                        .label(locale.btn_save())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_rename_table(window, cx);
                                        })),
                                ),
                        )
                        .when_some(error_text, |el, msg| {
                            el.child(div().text_xs().text_color(err_color).child(msg))
                        })
                        .into_any_element(),
                )
            }
            ActiveSheet::ViewForm(form) => {
                let is_create = matches!(form.mode, ViewFormMode::Create);
                let cur_type = form.view_type;
                let submitting = form.submitting;
                let error_text = form.error.clone();
                let tree_enabled = self
                    .table_state
                    .read(cx)
                    .delegate()
                    .snapshot
                    .schema
                    .tree_enabled;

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
                                        .child(if is_create {
                                            locale.sheet_new_view_title()
                                        } else {
                                            locale.sheet_rename_view_title()
                                        }),
                                )
                                .child(
                                    Button::new("btn-close-view-form")
                                        .xsmall()
                                        .ghost()
                                        .label(locale.btn_close())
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
                                    div()
                                        .flex_1()
                                        .child(Input::new(&form.name_input).small()),
                                )
                                .when(tree_enabled, |el| {
                                    el.child(
                                        h_flex()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .id("vf-type-tree")
                                                    .px_2()
                                                    .py_1()
                                                    .rounded(px(4.0))
                                                    .border_1()
                                                    .border_color(if cur_type == ViewType::TreeGrid {
                                                        theme.primary
                                                    } else {
                                                        theme.border
                                                    })
                                                    .bg(if cur_type == ViewType::TreeGrid {
                                                        theme.primary.opacity(0.12)
                                                    } else {
                                                        theme.background
                                                    })
                                                    .text_xs()
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(ActiveSheet::ViewForm(f)) =
                                                            &mut this.active_sheet
                                                        {
                                                            f.view_type = ViewType::TreeGrid;
                                                            cx.notify();
                                                        }
                                                    }))
                                                    .child(locale.view_type_tree()),
                                            )
                                            .child(
                                                div()
                                                    .id("vf-type-flat")
                                                    .px_2()
                                                    .py_1()
                                                    .rounded(px(4.0))
                                                    .border_1()
                                                    .border_color(if cur_type == ViewType::Grid {
                                                        theme.primary
                                                    } else {
                                                        theme.border
                                                    })
                                                    .bg(if cur_type == ViewType::Grid {
                                                        theme.primary.opacity(0.12)
                                                    } else {
                                                        theme.background
                                                    })
                                                    .text_xs()
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(ActiveSheet::ViewForm(f)) =
                                                            &mut this.active_sheet
                                                        {
                                                            f.view_type = ViewType::Grid;
                                                            cx.notify();
                                                        }
                                                    }))
                                                    .child(locale.view_type_flat()),
                                            ),
                                    )
                                })
                                .child(
                                    Button::new("btn-submit-view-form")
                                        .small()
                                        .primary()
                                        .loading(submitting)
                                        .disabled(submitting)
                                        .label(if is_create {
                                            locale.btn_create_view()
                                        } else {
                                            locale.btn_save()
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_view_form(window, cx);
                                        })),
                                ),
                        )
                        .when_some(error_text, |el, msg| {
                            el.child(div().text_xs().text_color(err_color).child(msg))
                        })
                        .into_any_element(),
                )
            }
        }
    }

    fn render_settings_page(
        &self,
        settings: &SettingsForm,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = current_locale(cx);
        let pref = current_preference(cx);
        let is_dark = theme.is_dark();
        let err_color = theme::error_color(is_dark);
        let warn_color = theme::warning_color(is_dark);
        let live_color = theme::live_accent(is_dark);

        let section = settings.section;
        let conn = &settings.connection;
        let testing = conn.testing;
        let error_text = conn.error.clone();
        let status_text = conn.status.clone();
        let env_override = conn.env_override_active;
        let notice = settings.notice.clone();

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
        let is_refreshing = matches!(
            self.loading_phase,
            LoadingPhase::ConnectingInitial { .. }
                | LoadingPhase::RevalidatingCache { .. }
                | LoadingPhase::RefreshingTable { .. }
        );
        let is_seeding = matches!(self.loading_phase, LoadingPhase::Seeding { .. });
        let cached_count = self.table_cache.len();

        let db_dot_color = if is_pg {
            live_color
        } else if is_offline_cached || is_connecting {
            warn_color
        } else {
            theme.muted_foreground.opacity(0.45)
        };

        let db_status_label = if is_pg {
            locale.settings_pg_status_connected(self.live_sync_active)
        } else if is_offline_cached {
            locale.settings_pg_status_offline()
        } else if is_connecting {
            locale.settings_pg_status_connecting()
        } else {
            locale.settings_pg_status_demo()
        };

        let cfg_path = TeabloomConfig::default_config_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/.config/teabloom/config.toml".to_string());

        let nav_items: [(SettingsSection, IconName, &str); 4] = [
            (
                SettingsSection::General,
                IconName::SlidersHorizontal,
                locale.settings_nav_general(),
            ),
            (
                SettingsSection::Database,
                IconName::Database,
                locale.settings_nav_database(),
            ),
            (
                SettingsSection::Workspace,
                IconName::HardDrive,
                locale.settings_nav_workspace(),
            ),
            (
                SettingsSection::Developer,
                IconName::Terminal,
                locale.settings_nav_developer(),
            ),
        ];

        let card_bg = theme.sidebar.opacity(0.42);
        let border_color = theme.border;
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let mono_font = theme.mono_font_family.clone();

        let (page_title, page_subtitle) = match section {
            SettingsSection::General => (
                locale.settings_nav_general(),
                locale.settings_general_subtitle(),
            ),
            SettingsSection::Database => (
                locale.settings_nav_database(),
                locale.settings_database_subtitle(),
            ),
            SettingsSection::Workspace => (
                locale.settings_nav_workspace(),
                locale.settings_workspace_subtitle(),
            ),
            SettingsSection::Developer => (
                locale.settings_nav_developer(),
                locale.settings_developer_subtitle(),
            ),
        };

        let section_body: gpui_kit::AnyElement = match section {
            SettingsSection::General => {
                let lang_options = [
                    (LocalePreference::System, locale.lang_follow_system()),
                    (LocalePreference::En, "English"),
                    (LocalePreference::ZhCn, "简体中文"),
                ];
                let shortcuts: [(&str, &str); 11] = if cfg!(target_os = "macos") {
                    [
                        (locale.shortcut_new_row(), "⌘N"),
                        (locale.shortcut_new_child(), "⇧⌘N"),
                        (locale.shortcut_edit_cell(), "Enter"),
                        (locale.shortcut_toggle_expand(), "Space"),
                        (locale.shortcut_undo_redo(), "⌘Z / ⇧⌘Z"),
                        (locale.shortcut_indent_outdent(), "⌘] / ⌘["),
                        (locale.shortcut_move_row(), "⌥↑ / ⌥↓"),
                        (locale.shortcut_delete_row(), "⌘⌫"),
                        (locale.shortcut_toggle_left_sidebar(), "⌘B"),
                        (locale.shortcut_toggle_right_dock(), "⌥⌘B"),
                        (locale.shortcut_open_settings(), "⌘,"),
                    ]
                } else {
                    [
                        (locale.shortcut_new_row(), "Ctrl+N"),
                        (locale.shortcut_new_child(), "Ctrl+Shift+N"),
                        (locale.shortcut_edit_cell(), "Enter"),
                        (locale.shortcut_toggle_expand(), "Space"),
                        (locale.shortcut_undo_redo(), "Ctrl+Z / Ctrl+Y"),
                        (locale.shortcut_indent_outdent(), "Ctrl+] / Ctrl+["),
                        (locale.shortcut_move_row(), "Alt+↑ / Alt+↓"),
                        (locale.shortcut_delete_row(), "Ctrl+Backspace"),
                        (locale.shortcut_toggle_left_sidebar(), "Ctrl+B"),
                        (locale.shortcut_toggle_right_dock(), "Ctrl+Alt+B"),
                        (locale.shortcut_open_settings(), "Ctrl+,"),
                    ]
                };

                v_flex()
                    .w_full()
                    .gap_6()
                    .child(
                        v_flex()
                            .w_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(border_color)
                            .bg(card_bg)
                            .child(
                                h_flex()
                                    .w_full()
                                    .px_4()
                                    .py_3()
                                    .gap_4()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(2.0))
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        Icon::new(IconName::Languages)
                                                            .size(px(14.0))
                                                            .text_color(muted),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::MEDIUM,
                                                            )
                                                            .text_color(fg)
                                                            .child(
                                                                locale.settings_language_heading(),
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(locale.settings_language_desc()),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .p(px(2.0))
                                            .gap(px(2.0))
                                            .rounded(px(8.0))
                                            .bg(theme.secondary)
                                            .border_1()
                                            .border_color(border_color)
                                            .children(lang_options.into_iter().enumerate().map(
                                                |(i, (opt, lbl))| {
                                                    let selected = pref == opt;
                                                    div()
                                                        .id(("settings-lang", i))
                                                        .px(px(10.0))
                                                        .py(px(4.0))
                                                        .rounded(px(6.0))
                                                        .border_1()
                                                        .border_color(if selected {
                                                            border_color
                                                        } else {
                                                            gpui_kit::transparent_black()
                                                        })
                                                        .bg(if selected {
                                                            theme.background
                                                        } else {
                                                            gpui_kit::transparent_black()
                                                        })
                                                        .text_xs()
                                                        .font_weight(if selected {
                                                            gpui_kit::FontWeight::MEDIUM
                                                        } else {
                                                            gpui_kit::FontWeight::NORMAL
                                                        })
                                                        .text_color(if selected { fg } else { muted })
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.set_locale_preference(
                                                                    opt, window, cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(lbl)
                                                },
                                            )),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .gap_2()
                            .child(
                                v_flex()
                                    .w_full()
                                    .px_1()
                                    .gap(px(2.0))
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Icon::new(IconName::Keyboard)
                                                    .size(px(14.0))
                                                    .text_color(muted),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(fg)
                                                    .child(locale.settings_shortcuts_heading()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(locale.settings_shortcuts_desc()),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .w_full()
                                    .rounded(px(10.0))
                                    .border_1()
                                    .border_color(border_color)
                                    .bg(card_bg)
                                    .children(shortcuts.into_iter().enumerate().map(
                                        |(idx, (label, keys))| {
                                            h_flex()
                                                .w_full()
                                                .px_4()
                                                .py(px(9.0))
                                                .items_center()
                                                .justify_between()
                                                .when(idx > 0, |el| {
                                                    el.border_t_1().border_color(border_color)
                                                })
                                                .child(div().text_xs().text_color(fg).child(label))
                                                .child(
                                                    div()
                                                        .px(px(7.0))
                                                        .py(px(2.0))
                                                        .rounded(px(4.0))
                                                        .border_1()
                                                        .border_color(border_color)
                                                        .bg(theme.background)
                                                        .text_xs()
                                                        .font_family(mono_font.clone())
                                                        .text_color(muted)
                                                        .child(keys),
                                                )
                                        },
                                    )),
                            ),
                    )
                    .into_any_element()
            }
            SettingsSection::Database => v_flex()
                .w_full()
                .gap_4()
                .child(
                    v_flex()
                        .w_full()
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(border_color)
                        .bg(card_bg)
                        .child(
                            h_flex()
                                .w_full()
                                .px_4()
                                .py_3()
                                .items_center()
                                .justify_between()
                                .border_b_1()
                                .border_color(border_color)
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .w(px(8.0))
                                                .h(px(8.0))
                                                .rounded(px(4.0))
                                                .bg(db_dot_color),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(fg)
                                                .child(db_status_label),
                                        ),
                                )
                                .when(env_override, |el| {
                                    el.child(
                                        div()
                                            .px_2()
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .bg(warn_color.opacity(0.12))
                                            .text_xs()
                                            .font_family(mono_font.clone())
                                            .text_color(warn_color)
                                            .child("DATABASE_URL"),
                                    )
                                }),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .p_4()
                                .gap_3()
                                .child(
                                    v_flex()
                                        .w_full()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(fg)
                                                .child(locale.settings_pg_uri_label()),
                                        )
                                        .child(
                                            div().w_full().child(
                                                Input::new(&conn.url_input).small().mask_toggle(),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(locale.settings_pg_hint(&cfg_path)),
                                        ),
                                )
                                .when(env_override, |el| {
                                    el.child(
                                        div()
                                            .px_3()
                                            .py_2()
                                            .rounded(px(6.0))
                                            .bg(warn_color.opacity(0.10))
                                            .border_1()
                                            .border_color(warn_color.opacity(0.28))
                                            .text_xs()
                                            .text_color(warn_color)
                                            .child(locale.settings_env_override_note()),
                                    )
                                })
                                .when_some(status_text, |el, msg| {
                                    el.child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(Spinner::new().xsmall().color(theme.primary))
                                            .child(div().text_xs().text_color(muted).child(msg)),
                                    )
                                })
                                .when_some(error_text, |el, msg| {
                                    el.child(
                                        div()
                                            .px_3()
                                            .py_2()
                                            .rounded(px(6.0))
                                            .bg(err_color.opacity(0.10))
                                            .border_1()
                                            .border_color(err_color.opacity(0.28))
                                            .text_xs()
                                            .text_color(err_color)
                                            .child(msg),
                                    )
                                })
                                .child(
                                    h_flex().w_full().justify_end().child(
                                        Button::new("btn-submit-db-connect")
                                            .small()
                                            .primary()
                                            .loading(testing)
                                            .disabled(testing)
                                            .label(locale.btn_test_connect())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_connection_settings(window, cx);
                                            })),
                                    ),
                                ),
                        ),
                )
                .into_any_element(),
            SettingsSection::Workspace => v_flex()
                .w_full()
                .gap_4()
                .child(
                    v_flex()
                        .w_full()
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(border_color)
                        .bg(card_bg)
                        .child(
                            h_flex()
                                .w_full()
                                .px_4()
                                .py_3()
                                .gap_4()
                                .items_center()
                                .justify_between()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(fg)
                                                .child(locale.settings_reset_layout_title()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(locale.settings_reset_layout_desc()),
                                        ),
                                )
                                .child(
                                    h_flex().flex_shrink_0().child(
                                        Button::new("btn-settings-reset-layout")
                                            .small()
                                            .outline()
                                            .label(locale.btn_reset_layout())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.reset_dock_layout(window, cx);
                                            })),
                                    ),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .px_4()
                                .py_3()
                                .gap_4()
                                .items_center()
                                .justify_between()
                                .border_t_1()
                                .border_color(border_color)
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(fg)
                                                .child(locale.settings_refresh_title()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(locale.settings_refresh_desc()),
                                        ),
                                )
                                .child(
                                    h_flex().flex_shrink_0().child(
                                        Button::new("btn-settings-refresh")
                                            .small()
                                            .outline()
                                            .loading(is_refreshing)
                                            .disabled(is_refreshing)
                                            .label(locale.btn_refresh_tables())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                let msg = current_locale(cx)
                                                    .settings_refresh_triggered()
                                                    .to_string();
                                                if let Some(s) = &mut this.settings_page {
                                                    s.notice = Some(msg);
                                                }
                                                this.refresh_current_table(window, cx);
                                            })),
                                    ),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .px_4()
                                .py_3()
                                .gap_4()
                                .items_center()
                                .justify_between()
                                .border_t_1()
                                .border_color(border_color)
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(fg)
                                                .child(locale.settings_clear_cache_title()),
                                        )
                                        .child(
                                            div().text_xs().text_color(muted).child(
                                                locale.settings_clear_cache_desc(cached_count),
                                            ),
                                        ),
                                )
                                .child(
                                    h_flex().flex_shrink_0().child(
                                        Button::new("btn-settings-clear-cache")
                                            .small()
                                            .outline()
                                            .label(locale.btn_clear_cache())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.clear_local_disk_cache(cx);
                                            })),
                                    ),
                                ),
                        ),
                )
                .when_some(notice, |el, msg| {
                    el.child(
                        div()
                            .px_3()
                            .py_2()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(border_color)
                            .bg(theme.secondary.opacity(0.6))
                            .text_xs()
                            .text_color(fg)
                            .child(msg),
                    )
                })
                .into_any_element(),
            SettingsSection::Developer => v_flex()
                .w_full()
                .gap_4()
                .when(!is_pg, |el| {
                    el.child(
                        h_flex()
                            .w_full()
                            .p_4()
                            .gap_4()
                            .items_center()
                            .justify_between()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(border_color)
                            .bg(card_bg)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(locale.settings_dev_requires_pg()),
                            )
                            .child(
                                h_flex().flex_shrink_0().child(
                                    Button::new("btn-settings-dev-go-db")
                                        .small()
                                        .outline()
                                        .label(locale.settings_go_to_database())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(s) = &mut this.settings_page {
                                                s.section = SettingsSection::Database;
                                                s.notice = None;
                                                cx.notify();
                                            }
                                        })),
                                ),
                            ),
                    )
                })
                .when(is_pg, |el| {
                    el.child(
                        v_flex()
                            .w_full()
                            .rounded(px(10.0))
                            .border_1()
                            .border_color(border_color)
                            .bg(card_bg)
                            .child(
                                h_flex()
                                    .w_full()
                                    .px_4()
                                    .py_3()
                                    .gap_4()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(fg)
                                                    .child(locale.btn_seed_samples()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(locale.settings_seed_samples_desc()),
                                            ),
                                    )
                                    .child(
                                        h_flex().flex_shrink_0().child(
                                            Button::new("btn-settings-seed-samples")
                                                .small()
                                                .outline()
                                                .disabled(is_seeding)
                                                .loading(is_seeding)
                                                .label(locale.btn_seed_samples())
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.seed_pg_samples(window, cx);
                                                })),
                                        ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .px_4()
                                    .py_3()
                                    .gap_4()
                                    .items_center()
                                    .justify_between()
                                    .border_t_1()
                                    .border_color(border_color)
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(2.0))
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(fg)
                                                    .child(locale.btn_seed_10k()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(locale.settings_seed_10k_desc()),
                                            ),
                                    )
                                    .child(
                                        h_flex().flex_shrink_0().child(
                                            Button::new("btn-settings-seed-10k")
                                                .small()
                                                .outline()
                                                .disabled(is_seeding)
                                                .loading(is_seeding)
                                                .label(locale.btn_seed_10k())
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.seed_pg_stress_10k(window, cx);
                                                })),
                                        ),
                                    ),
                            ),
                    )
                })
                .when_some(
                    self.loading_phase.status_text(locale).filter(|_| is_seeding),
                    |el, msg| {
                        el.child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(Spinner::new().xsmall().color(theme.primary))
                                .child(div().text_xs().text_color(muted).child(msg)),
                        )
                    },
                )
                .when_some(notice, |el, msg| {
                    el.child(
                        div()
                            .px_3()
                            .py_2()
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(border_color)
                            .bg(theme.secondary.opacity(0.6))
                            .text_xs()
                            .text_color(fg)
                            .child(msg),
                    )
                })
                .into_any_element(),
        };

        h_flex()
            .key_context("TeabloomSettings")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.close_settings_page(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseSettings, window, cx| {
                this.close_settings_page(window, cx);
            }))
            .size_full()
            .bg(theme.background)
            .text_color(fg)
            .child(
                v_flex()
                    .w(px(240.0))
                    .flex_shrink_0()
                    .h_full()
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(border_color)
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(44.0))
                            .px_2()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(border_color)
                            .child(
                                Button::new("btn-settings-back")
                                    .small()
                                    .ghost()
                                    .icon(IconName::ArrowLeft)
                                    .label(locale.settings_back_to_workspace())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_settings_page(window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(border_color)
                                    .text_xs()
                                    .font_family(mono_font)
                                    .text_color(muted)
                                    .child("Esc"),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .p_2()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .px_2()
                                    .pt_2()
                                    .pb_1()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(muted)
                                    .child(locale.sheet_settings_title()),
                            )
                            .children(nav_items.into_iter().enumerate().map(
                                |(idx, (item_section, icon, label))| {
                                    let active = section == item_section;
                                    h_flex()
                                        .id(("settings-nav", idx))
                                        .w_full()
                                        .h(px(34.0))
                                        .px_2()
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .bg(if active {
                                            theme.secondary
                                        } else {
                                            gpui_kit::transparent_black()
                                        })
                                        .hover(|s| {
                                            if active {
                                                s
                                            } else {
                                                s.bg(theme.secondary.opacity(0.6))
                                            }
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if let Some(s) = &mut this.settings_page {
                                                s.section = item_section;
                                                s.notice = None;
                                                this.focus_handle.focus(window, cx);
                                                cx.notify();
                                            }
                                        }))
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .gap_2()
                                                .child(Icon::new(icon).size(px(14.0)).text_color(
                                                    if active { fg } else { muted },
                                                ))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(if active {
                                                            gpui_kit::FontWeight::MEDIUM
                                                        } else {
                                                            gpui_kit::FontWeight::NORMAL
                                                        })
                                                        .text_color(if active { fg } else { muted })
                                                        .child(label),
                                                ),
                                        )
                                        .when(item_section == SettingsSection::Database, |el| {
                                            el.child(
                                                div()
                                                    .w(px(6.0))
                                                    .h(px(6.0))
                                                    .rounded(px(3.0))
                                                    .bg(db_dot_color),
                                            )
                                        })
                                },
                            )),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .border_t_1()
                            .border_color(border_color)
                            .child(
                                Icon::new(IconName::Leaf)
                                    .size(px(12.0))
                                    .text_color(theme.primary),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!("Teabloom v{}", env!("CARGO_PKG_VERSION"))),
                            ),
                    ),
            )
            .child(
                div()
                    .id("settings-scroll-body")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scroll()
                    .bg(theme.background)
                    .child(
                        v_flex().w_full().items_center().child(
                            v_flex()
                                .w_full()
                                .max_w(px(640.0))
                                .px_8()
                                .py_8()
                                .gap_6()
                                .child(
                                    v_flex()
                                        .w_full()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_lg()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(fg)
                                                .child(page_title),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(page_subtitle),
                                        ),
                                )
                                .child(section_body),
                        ),
                    ),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let locale = current_locale(cx);
        let selected_info: SharedString = {
            let table = self.table_state.read(cx);
            let delegate = table.delegate();
            let snap = &delegate.snapshot;
            if let Some((r, c)) = table.selected_cell() {
                if let Some(vis) = snap.visible_row(r) {
                    let ver = snap.row(vis.row_id).map(|row| row.row_version).unwrap_or(0);
                    let col_name = if delegate.is_add_column_slot(c) {
                        "+"
                    } else {
                        delegate
                            .visible_column(c)
                            .map(|col| col.display_name.as_str())
                            .unwrap_or("?")
                    };
                    locale
                        .status_cell_info(r + 1, col_name, vis.row_id, ver, vis.depth)
                        .into()
                } else {
                    locale.status_ready().into()
                }
            } else if let Some(rid) = self.selection.read(cx).active_row_id() {
                locale.status_row_selected(rid).into()
            } else {
                locale.status_select_cell().into()
            }
        };

        let cached_count = self.table_cache.len();
        let right_hint: SharedString = match &self.db {
            DbBackend::Connecting {
                hydrated_from_cache,
                offline_error,
                ..
            } => {
                if offline_error.is_some() {
                    locale.status_pg_offline().into()
                } else if *hydrated_from_cache {
                    locale.status_pg_revalidating().into()
                } else {
                    locale.phase_connecting().into()
                }
            }
            DbBackend::Connected { .. } => locale
                .status_pg_connected(self.live_sync_active, cached_count)
                .into(),
            DbBackend::DemoInMemory { .. } => locale.status_demo_hint().into(),
        };

        let phase_status = self.loading_phase.status_text(locale);
        let left_open = self.sidebar_open;
        let detail_visible = self.is_panel_visible(PANEL_DETAIL_CARD, cx);
        let summary_visible = self.is_panel_visible(PANEL_SUMMARY_BAR, cx);
        let right_dock_open = self.is_right_dock_open(cx);
        let active_icon_color = theme.primary;
        let inactive_icon_color = theme.muted_foreground;

        h_flex()
            .w_full()
            .h(px(28.0))
            .px_2()
            .gap_1()
            .items_center()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .child(
                        Button::new("status-toggle-left-sidebar")
                            .xsmall()
                            .ghost()
                            .compact()
                            .selected(left_open)
                            .toggled(left_open)
                            .icon(
                                Icon::new(IconName::PanelLeft)
                                    .size(px(14.0))
                                    .text_color(if left_open {
                                        active_icon_color
                                    } else {
                                        inactive_icon_color
                                    }),
                            )
                            .tooltip_with_action(
                                locale.status_toggle_left_sidebar(),
                                &ToggleLeftSidebar,
                                Some("TeabloomWorkspace"),
                            )
                            .tooltip_placement(Placement::Top)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_left_sidebar(window, cx);
                            })),
                    )
                    .child(div().h(px(14.0)).w(px(1.0)).mx(px(6.0)).bg(theme.border)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .items_center()
                            .gap_2()
                            .when_some(phase_status, |el, status| {
                                el.child(Spinner::new().xsmall().color(theme.primary))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_color(theme.foreground)
                                            .child(status),
                                    )
                                    .child(div().flex_shrink_0().child("·"))
                            })
                            .child(div().min_w_0().truncate().child(selected_info)),
                    )
                    .child(div().flex_shrink_0().child(right_hint)),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(2.0))
                    .child(div().h(px(14.0)).w(px(1.0)).mx(px(6.0)).bg(theme.border))
                    .child(
                        Button::new("status-toggle-detail-panel")
                            .xsmall()
                            .ghost()
                            .compact()
                            .selected(detail_visible)
                            .toggled(detail_visible)
                            .icon(
                                Icon::new(IconName::FileText)
                                    .size(px(14.0))
                                    .text_color(if detail_visible {
                                        active_icon_color
                                    } else {
                                        inactive_icon_color
                                    }),
                            )
                            .tooltip(locale.status_toggle_detail_panel())
                            .tooltip_placement(Placement::Top)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_right_panel(PANEL_DETAIL_CARD, window, cx);
                            })),
                    )
                    .child(
                        Button::new("status-toggle-summary-panel")
                            .xsmall()
                            .ghost()
                            .compact()
                            .selected(summary_visible)
                            .toggled(summary_visible)
                            .icon(
                                Icon::new(IconName::ChartPie)
                                    .size(px(14.0))
                                    .text_color(if summary_visible {
                                        active_icon_color
                                    } else {
                                        inactive_icon_color
                                    }),
                            )
                            .tooltip(locale.status_toggle_summary_panel())
                            .tooltip_placement(Placement::Top)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_right_panel(PANEL_SUMMARY_BAR, window, cx);
                            })),
                    )
                    .child(
                        Button::new("status-toggle-right-dock")
                            .xsmall()
                            .ghost()
                            .compact()
                            .selected(right_dock_open)
                            .toggled(right_dock_open)
                            .icon(
                                Icon::new(IconName::PanelRight)
                                    .size(px(14.0))
                                    .text_color(if right_dock_open {
                                        active_icon_color
                                    } else {
                                        inactive_icon_color
                                    }),
                            )
                            .tooltip_with_action(
                                locale.status_toggle_right_dock(),
                                &ToggleRightDock,
                                Some("TeabloomWorkspace"),
                            )
                            .tooltip_placement(Placement::Top)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_right_dock(window, cx);
                            })),
                    ),
            )
    }
}

impl Focusable for WorkspaceView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(settings) = &self.settings_page {
            return self.render_settings_page(settings, cx).into_any_element();
        }

        let theme = cx.theme();

        v_flex()
            .key_context("TeabloomWorkspace")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.toggle_settings_page(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleLeftSidebar, window, cx| {
                this.toggle_left_sidebar(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleRightDock, window, cx| {
                this.toggle_right_dock(window, cx);
            }))
            .on_action(cx.listener(|this, _: &UndoAction, window, cx| {
                this.perform_undo(window, cx);
            }))
            .on_action(cx.listener(|this, _: &RedoAction, window, cx| {
                this.perform_redo(window, cx);
            }))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .when(self.sidebar_open, |el| el.child(self.render_sidebar(cx)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .child(self.render_toolbar(cx))
                            .children(self.render_view_bar(cx))
                            .children(self.render_banner(cx))
                            .children(self.render_active_sheet(cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .child(self.dock_area.clone()),
                            ),
                    ),
            )
            .child(self.render_status_bar(cx))
            .into_any_element()
    }
}

struct PanelLocation {
    placement: DockPlacement,
    panel_id: PanelId,
    is_visible: bool,
}

fn find_panel_by_name(area: &DockArea, target_name: &str, cx: &App) -> Option<PanelLocation> {
    for placement in [
        DockPlacement::Right,
        DockPlacement::Center,
        DockPlacement::Left,
        DockPlacement::Bottom,
    ] {
        let Some(tree) = area.layout(placement) else {
            continue;
        };
        let region_open = placement == DockPlacement::Center || area.is_dock_open(placement);
        let mut found: Option<PanelLocation> = None;
        tree.root().walk(&mut |node: &PaneNode| {
            if found.is_some() {
                return;
            }
            if let PaneRef::Tabs { panels, active_ix } = node.kind() {
                for (ix, &panel_id) in panels.iter().enumerate() {
                    if area
                        .panel(panel_id)
                        .is_some_and(|view| view.panel_name(cx) == target_name)
                    {
                        found = Some(PanelLocation {
                            placement,
                            panel_id,
                            is_visible: region_open && ix == active_ix,
                        });
                        return;
                    }
                }
            }
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

fn first_tabs_node_in(area: &DockArea, placement: DockPlacement) -> Option<NodeId> {
    let tree = area.layout(placement)?;
    let mut found = None;
    tree.root().walk(&mut |node: &PaneNode| {
        if found.is_none() && matches!(node.kind(), PaneRef::Tabs { .. }) {
            found = Some(node.id());
        }
    });
    found
}

fn right_dock_contains_focus(area: &DockArea, window: &Window, cx: &App) -> bool {
    let Some(tree) = area.layout(DockPlacement::Right) else {
        return false;
    };
    let mut focused = false;
    tree.root().walk(&mut |node: &PaneNode| {
        if focused {
            return;
        }
        if let PaneRef::Tabs { panels, .. } = node.kind() {
            for &panel_id in panels {
                if area
                    .panel(panel_id)
                    .is_some_and(|view| view.focus_handle(cx).contains_focused(window, cx))
                {
                    focused = true;
                    return;
                }
            }
        }
    });
    focused
}

/// Capture a reversible [`UndoEntry::RowsDeleted`] snapshot BEFORE deleting `row_id`.
fn capture_delete_undo(
    snap: &TableSnapshot,
    row_id: RowId,
    policy: ChildDeletePolicy,
) -> Option<UndoEntry> {
    let target = snap.row(row_id)?.clone();
    match policy {
        ChildDeletePolicy::Reject => Some(UndoEntry::RowsDeleted {
            policy,
            deleted_rows: vec![target],
            reparented_children: Vec::new(),
        }),
        ChildDeletePolicy::Reparent => {
            let grandparent = target.parent_id;
            let reparented_children: Vec<(RowId, Option<RowId>, Option<RowId>)> = snap
                .rows
                .values()
                .filter(|r| r.parent_id == Some(row_id))
                .map(|child| (child.id, Some(row_id), grandparent))
                .collect();
            Some(UndoEntry::RowsDeleted {
                policy,
                deleted_rows: vec![target],
                reparented_children,
            })
        }
        ChildDeletePolicy::Cascade => {
            // BFS guarantees parent-before-child ordering so restore never violates parent FK.
            let mut deleted_rows = Vec::new();
            let mut queue = std::collections::VecDeque::new();
            queue.push_back(row_id);
            while let Some(cur) = queue.pop_front() {
                if let Some(row) = snap.row(cur) {
                    deleted_rows.push(row.clone());
                }
                let mut children: Vec<&RowData> = snap
                    .rows
                    .values()
                    .filter(|r| r.parent_id == Some(cur))
                    .collect();
                children.sort_by(|a, b| {
                    a.sort_order
                        .total_cmp(&b.sort_order)
                        .then_with(|| a.id.cmp(&b.id))
                });
                for ch in children {
                    queue.push_back(ch.id);
                }
            }
            Some(UndoEntry::RowsDeleted {
                policy,
                deleted_rows,
                reparented_children: Vec::new(),
            })
        }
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
