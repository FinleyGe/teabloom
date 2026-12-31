mod attachments;
mod cache;
mod changelog;
mod chrome;
mod command_palette;
mod connection;
mod dock;
mod editing;
mod fill_handle;
mod filter_group;
mod import_export;
mod modals;
mod multi_select;
mod paste;
#[cfg(not(target_family = "wasm"))]
mod plugins;
mod row_drag;
mod rows;
mod schema_ops;
#[cfg(not(target_family = "wasm"))]
mod settings;
#[cfg(target_family = "wasm")]
#[path = "web_settings.rs"]
mod settings;
mod tables;
mod undo_ops;
#[cfg(not(target_family = "wasm"))]
mod updater;
mod views;
#[cfg(target_family = "wasm")]
mod web_auth;
mod welcome;
mod write_queue;

use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(not(target_family = "wasm"))]
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _,
    dock::{DockArea, DockEvent, DockPlacement, DockSkin, DockToggleEvent},
    h_flex,
    input::{InputEvent, InputState},
    table::{TableEvent, TableState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Render, Styled as _, Subscription, Task, Window, div,
    px,
};
#[cfg(not(target_family = "wasm"))]
use teabloom_core::{DiskCache, TeabloomConfig, WorkspaceProfile, cache_key_for_database_url};
use teabloom_core::{
    ChartWidgetConfig, CoreService, DisplayRow, FilterGroup, FormulaEngine, GroupByConfig,
    RefTableIndex, RowId, SortSpec, TableSchema, TableSnapshot, TableSummary, ViewConfig, ViewDef,
    ViewType, WORKSPACE_WIDGETS_LAYOUT_NAME, WorkspaceWidgetsConfig,
};

use crate::delegate::TreeGridDelegate;
use crate::i18n::{Locale, current_locale};
use crate::runtime::TokioBridge;
use crate::sheets::{ActiveSheet, BatchEditForm, EditColumnForm, QuickAddColumnForm, SettingsForm};
use crate::undo::UndoManager;
use crate::widgets::{
    DockHostRegistry, SelectionChannel, SharedCoreHandle, WidgetHostContext, dock_area_entity_id,
};
use self::command_palette::CommandPaletteState;
pub use self::fill_handle::FillDragState;
pub use self::row_drag::{
    RowDragPayload, RowDropAnchor, RowDropBlockReason, RowDropPosition, RowDropPreview,
    RowDropTarget, count_batch_descendants, dedupe_drag_roots, is_pull_left_to_root,
};
#[cfg(not(target_family = "wasm"))]
use self::updater::{UpdaterPhase, UpdaterState, download_percentage};
use self::welcome::{OnboardingState, WelcomeState};
use self::write_queue::RowWriteCoordinator;

#[cfg(not(target_family = "wasm"))]
use self::cache::{build_demo_core_state, config_source_label, hydrate_refs_from_disk_cache};
use self::cache::{
    PostDropTableAction, connecting_placeholder_snapshot, empty_placeholder_snapshot,
    resolve_post_drop_table_action,
};
use self::dock::right_dock_contains_focus;

gpui_kit::actions!(
    teabloom,
    [
        QuitApp,
        OpenMainWindow,
        OpenSettings,
        CloseSettings,
        OpenWelcome,
        StartOnboarding,
        ToggleCommandPalette,
        CheckForUpdates,
        OpenChangelog,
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
        OutdentRow,
        SelectAllRows,
        ExtendSelectionUp,
        ExtendSelectionDown,
        ToggleRowSelection,
        CopySelection,
        PasteSelection,
        DuplicateSelectedRows,
        FocusFilter,
        RefreshTable,
        ExpandAllRows,
        CollapseAllRows,
        ToggleRowNumbers,
        ToggleFreezeFirstColumn,
        ToggleLockView,
        ToggleDarkMode
    ]
);

const DEFAULT_LAYOUT_NAME: &str = "default";
const DOCK_LAYOUT_VERSION: usize = 2;
const DEFAULT_RIGHT_DOCK_WIDTH: f32 = 370.0;
const DEFAULT_SUMMARY_HEIGHT: f32 = 340.0;
const LAYOUT_SAVE_DEBOUNCE_MS: u64 = 400;
#[cfg(not(target_family = "wasm"))]
const DISK_CACHE_DEBOUNCE_MS: u64 = 500;
const VIEW_SAVE_DEBOUNCE_MS: u64 = 350;

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub enum LoadingPhase {
    Idle,
    /// First-time connection to PostgreSQL with no warm disk cache yet (blocking skeleton).
    ConnectingInitial {
        source_label: String,
    },
    /// UI already hydrated from local disk cache; connecting & revalidating PG in background.
    RevalidatingCache {
        source_label: String,
    },
    /// Switched to a table not yet present in memory or disk cache (blocking grid skeleton).
    LoadingTable {
        table_name: String,
    },
    /// Non-blocking refresh/revalidation of the currently displayed table.
    RefreshingTable {
        table_name: String,
    },
    /// Seeding sample or 10k stress-test tables into PostgreSQL.
    Seeding {
        message: String,
    },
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

#[derive(Clone)]
#[allow(dead_code)]
pub(super) enum BackendKind {
    Postgres,
    Sqlite { display_name: String },
    Remote,
    Demo { reason: String },
}

enum DbBackend {
    /// PostgreSQL is configured; either actively connecting/revalidating or offline with cached data.
    Connecting {
        cache_key: String,
        hydrated_from_cache: bool,
        offline_error: Option<String>,
    },
    /// Active storage backend (`Postgres` or `Demo` backed by `InMemoryStore`) unified behind `CoreService`.
    Ready {
        core: Arc<CoreService>,
        kind: BackendKind,
        cache_key: Option<String>,
    },
}

#[derive(Clone)]
enum BannerKind {
    Info,
    Warning,
    Error,
    OfflineCached,
    ConfirmDeleteChildren { row_id: RowId },
    ConfirmBatchDeleteChildren { row_ids: Vec<RowId> },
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
    structured_filters: Option<FilterGroup>,
    formula_matched_row_ids: Option<HashSet<RowId>>,
    group_by: Option<GroupByConfig>,
    collapsed_groups: HashSet<Option<String>>,
    sorts: Vec<SortSpec>,
    expanded_ids: HashSet<RowId>,
}

impl PreservedViewState {
    fn prune_dropped_column(&mut self, col_name: &str) {
        self.sorts.retain(|s| s.column_name != col_name);
        if let Some(group) = &mut self.structured_filters {
            group.rules.retain(|r| r.column != col_name);
            if group.rules.is_empty() {
                self.structured_filters = None;
            }
        }
        if let Some(gb) = &mut self.group_by {
            if gb.column == col_name {
                self.group_by = None;
                self.collapsed_groups.clear();
            } else {
                gb.aggregations.remove(col_name);
            }
        }
    }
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
    #[cfg(not(target_family = "wasm"))]
    disk_cache: Option<DiskCache>,
    table_cache: HashMap<String, CachedTable>,
    cached_layout: Option<serde_json::Value>,
    #[cfg(not(target_family = "wasm"))]
    disk_flush_seq: u64,
    #[cfg(not(target_family = "wasm"))]
    pending_disk_tables: HashSet<String>,
    #[cfg(not(target_family = "wasm"))]
    pending_disk_manifest: bool,
    #[cfg(not(target_family = "wasm"))]
    _disk_flush_task: Option<Task<()>>,
    _layout_save_task: Option<Task<()>>,
    widgets_config: WorkspaceWidgetsConfig,
    widgets_save_seq: u64,
    _widgets_save_task: Option<Task<()>>,
    _realtime_task: Option<Task<()>>,
    active_sheet: Option<ActiveSheet>,
    quick_add_col_popover: Option<QuickAddColumnForm>,
    edit_col_popover: Option<EditColumnForm>,
    batch_edit_popover: Option<BatchEditForm>,
    filter_panel: Option<filter_group::FilterPanelState>,
    filter_eval_tracker: filter_group::FilterFormulaEvalTracker,
    sort_panel_open: bool,
    group_by_panel_open: bool,
    settings_page: Option<SettingsForm>,
    command_palette: Option<CommandPaletteState>,
    changelog_modal: Option<changelog::ChangelogModalState>,
    welcome_state: Option<WelcomeState>,
    onboarding_state: Option<OnboardingState>,
    #[allow(dead_code)]
    welcome_dismissed: bool,
    #[allow(dead_code)]
    onboarding_completed: bool,
    undo: UndoManager,
    views_by_table: HashMap<String, Vec<ViewDef>>,
    active_view_id_by_table: HashMap<String, i64>,
    view_list_seq_by_table: HashMap<String, u64>,
    view_tab_drop_target: Option<views::ViewTabDropTarget>,
    suppress_filter_sync: bool,
    view_save_seq: u64,
    _view_save_task: Option<Task<()>>,
    #[cfg(not(target_family = "wasm"))]
    url_override: Option<String>,
    #[cfg(not(target_family = "wasm"))]
    workspaces: Vec<WorkspaceProfile>,
    #[cfg(not(target_family = "wasm"))]
    active_workspace_id: Option<String>,
    #[cfg(not(target_family = "wasm"))]
    global_actor_name: Option<String>,
    #[cfg(not(target_family = "wasm"))]
    env_url_override_active: bool,
    #[cfg(not(target_family = "wasm"))]
    bypass_env_url: bool,
    rolling_back_audit_id: Option<i64>,
    quick_add_child_in_flight: bool,
    row_writes: RowWriteCoordinator,
    #[cfg(not(target_family = "wasm"))]
    updater: UpdaterState,
    #[cfg(not(target_family = "wasm"))]
    storage_config: Option<teabloom_core::StorageConfig>,
    #[cfg(not(target_family = "wasm"))]
    attachment_cache: Option<teabloom_core::AttachmentCache>,
    #[cfg(not(target_family = "wasm"))]
    attachment_thumb_paths: HashMap<String, PathBuf>,
    #[cfg(not(target_family = "wasm"))]
    attachment_inflight_thumbs: HashSet<String>,
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    attachment_uploading: bool,
    #[cfg(not(target_family = "wasm"))]
    attachment_lightbox: Option<attachments::AttachmentLightboxState>,
    #[cfg(not(target_family = "wasm"))]
    plugin_host: Entity<crate::plugins::ShellPluginHost>,
    #[cfg(target_family = "wasm")]
    web_login: Option<web_auth::WebLoginState>,
    shared_core: SharedCoreHandle,
    suppress_table_select_sync: bool,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

#[cfg(not(target_family = "wasm"))]
struct ColdStartState {
    db: DbBackend,
    summaries: Vec<TableSummary>,
    active_name: String,
    snapshot: TableSnapshot,
    refs: RefTableIndex,
    ref_schemas: HashMap<String, TableSchema>,
    saved_layout: Option<serde_json::Value>,
    loading_phase: LoadingPhase,
    banner: Option<BannerMessage>,
    should_connect_pg: bool,
}

#[cfg(not(target_family = "wasm"))]
fn hydrate_cold_start(
    tokio: &TokioBridge,
    formula: &FormulaEngine,
    disk_cache: Option<&DiskCache>,
    table_cache: &mut HashMap<String, CachedTable>,
    locale: Locale,
) -> ColdStartState {
    match TeabloomConfig::load() {
        Ok((cfg, source)) => {
            let source_label = config_source_label(&source);
            let is_sqlite = TeabloomConfig::is_sqlite_url(&cfg.database_url);
            let cache_key = if is_sqlite {
                String::new()
            } else {
                cache_key_for_database_url(&cfg.database_url)
            };
            let manifest = if is_sqlite {
                None
            } else {
                disk_cache.and_then(|c| c.load_manifest(&cache_key))
            };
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
                    .and_then(|c| c.load_table(&cache_key, target))
                    .map(|raw| (target.to_string(), raw.into_snapshot()))
            });

            if let Some((active_name, mut snap)) = hydrated_cached {
                let (ref_index, ref_schemas) =
                    hydrate_refs_from_disk_cache(&snap.schema, disk_cache, &cache_key, table_cache);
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
                ColdStartState {
                    db: DbBackend::Connecting {
                        cache_key,
                        hydrated_from_cache: true,
                        offline_error: None,
                    },
                    summaries: cached_tables_list,
                    active_name,
                    snapshot: snap,
                    refs: ref_index,
                    ref_schemas,
                    saved_layout,
                    loading_phase: LoadingPhase::RevalidatingCache { source_label },
                    banner: None,
                    should_connect_pg: true,
                }
            } else {
                let placeholder = connecting_placeholder_snapshot(locale, false);
                ColdStartState {
                    db: DbBackend::Connecting {
                        cache_key,
                        hydrated_from_cache: false,
                        offline_error: None,
                    },
                    summaries: cached_tables_list,
                    active_name: String::new(),
                    snapshot: placeholder,
                    refs: RefTableIndex::default(),
                    ref_schemas: HashMap::new(),
                    saved_layout,
                    loading_phase: LoadingPhase::ConnectingInitial { source_label },
                    banner: None,
                    should_connect_pg: true,
                }
            }
        }
        Err(err) => {
            let registry = TeabloomConfig::load_workspace_registry();
            let demo_actor = registry.effective_actor_name(None);
            let demo = build_demo_core_state(tokio, formula, demo_actor.as_deref());
            ColdStartState {
                db: DbBackend::Ready {
                    core: demo.core,
                    kind: BackendKind::Demo {
                        reason: err.to_string(),
                    },
                    cache_key: None,
                },
                summaries: demo.summaries,
                active_name: "todos".to_string(),
                snapshot: demo.snapshot,
                refs: demo.refs,
                ref_schemas: demo.ref_schemas,
                saved_layout: None,
                loading_phase: LoadingPhase::Idle,
                banner: Some(BannerMessage {
                    kind: BannerKind::Info,
                    text: locale.banner_demo_mode(&err.to_string()),
                }),
                should_connect_pg: false,
            }
        }
    }
}

fn build_initial_views(
    summaries: &[TableSummary],
) -> (HashMap<String, Vec<ViewDef>>, HashMap<String, i64>) {
    let mut views_by_table = HashMap::new();
    let mut active_view_id_by_table = HashMap::new();
    for (idx, summary) in summaries.iter().enumerate() {
        let vid = (idx as i64) + 1;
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
    (views_by_table, active_view_id_by_table)
}

impl WorkspaceView {
    pub fn new(tokio: TokioBridge, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let formula = FormulaEngine::new();
        #[cfg(not(target_family = "wasm"))]
        let disk_cache = DiskCache::default_location();
        #[cfg(not(target_family = "wasm"))]
        let mut table_cache: HashMap<String, CachedTable> = HashMap::new();
        #[cfg(target_family = "wasm")]
        let table_cache: HashMap<String, CachedTable> = HashMap::new();

        #[cfg(not(target_family = "wasm"))]
        let ColdStartState {
            db,
            summaries: initial_summaries,
            active_name: initial_active_name,
            snapshot: initial_snapshot,
            refs: initial_refs,
            ref_schemas: initial_ref_schemas,
            saved_layout: initial_layout,
            loading_phase: initial_loading_phase,
            banner: initial_banner,
            should_connect_pg,
        } = hydrate_cold_start(
            &tokio,
            &formula,
            disk_cache.as_ref(),
            &mut table_cache,
            current_locale(cx),
        );

        #[cfg(target_family = "wasm")]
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
        ) = {
            let locale = current_locale(cx);
            let placeholder = connecting_placeholder_snapshot(locale, true);
            (
                DbBackend::Connecting {
                    cache_key: String::new(),
                    hydrated_from_cache: false,
                    offline_error: None,
                },
                Vec::<TableSummary>::new(),
                String::new(),
                placeholder,
                RefTableIndex::default(),
                HashMap::<String, TableSchema>::new(),
                None::<serde_json::Value>,
                LoadingPhase::ConnectingInitial {
                    source_label: locale.status_web_remote().to_string(),
                },
                None::<BannerMessage>,
                true,
            )
        };

        let initial_selected = initial_snapshot.visible_row(0).map(|v| v.row_id);

        let weak_self = cx.entity().downgrade();
        let table_state = cx.new(|cx| {
            let mut delegate = TreeGridDelegate::new(
                initial_snapshot,
                initial_refs,
                initial_ref_schemas,
                weak_self.clone(),
            );
            delegate.set_focused_row_id(initial_selected);
            TableState::new(delegate, window, cx)
                .cell_selectable(true)
                .row_selectable(true)
                .row_header(false)
                .select_on_modifier_click(false)
                .col_resizable(true)
                .col_movable(true)
                .sortable(false)
        });

        let selection = cx.new(|cx| {
            let mut ch = SelectionChannel::new(&initial_active_name);
            ch.set_selection(initial_active_name.clone(), initial_selected, cx);
            ch
        });

        #[cfg(not(target_family = "wasm"))]
        let plugin_host = cx.new(|_| {
            crate::plugins::ShellPluginHost::new(
                TeabloomConfig::default_plugins_dir(),
                TeabloomConfig::load_enabled_plugins(),
            )
        });
        let initial_core = match &db {
            DbBackend::Ready { core, .. } => Some(core.clone()),
            DbBackend::Connecting { .. } => None,
        };
        let shared_core = SharedCoreHandle::new(initial_core, tokio.clone());

        let (dock_area, dock_skin) =
            DockSkin::dock_area("teabloom-main-dock", Some(DOCK_LAYOUT_VERSION), window, cx);
        dock_skin.set_toggle_button_visible(false, cx);
        let dock_area_id = dock_area_entity_id(&dock_area);
        let host_ctx = WidgetHostContext {
            workspace: weak_self,
            table_state: table_state.clone(),
            selection: selection.clone(),
            #[cfg(not(target_family = "wasm"))]
            plugin_host: plugin_host.clone(),
            shared_core: shared_core.clone(),
        };
        DockHostRegistry::register_host(dock_area_id, host_ctx.clone(), cx);

        let filter_placeholder = current_locale(cx).filter_placeholder();
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder(filter_placeholder));

        let mut subscriptions = Vec::new();
        #[cfg(not(target_family = "wasm"))]
        subscriptions.push(cx.observe(&plugin_host, |_, _, cx| {
            cx.notify();
        }));
        subscriptions.push(cx.observe(&selection, |this, _sel, cx| {
            this.sync_delegate_multi_selection(cx);
        }));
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
                    if this.is_active_view_locked() {
                        this.sync_filter_input_from_active_view(window, cx);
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
            |this, table, event, window, cx| match event {
                TableEvent::DoubleClickedCell(row_ix, col_ix) => {
                    let (is_gutter, is_qa, group_key) = {
                        let d = table.read(cx).delegate();
                        let gk = match d.snapshot.display_row(*row_ix) {
                            Some(DisplayRow::GroupHeader(h)) => Some(h.key.clone()),
                            _ => None,
                        };
                        (d.is_gutter_col(*col_ix), d.is_quick_add_row(*row_ix), gk)
                    };
                    if let Some(key) = group_key {
                        this.toggle_group_collapsed(key, cx);
                        return;
                    }
                    if is_gutter {
                        return;
                    }
                    if !is_qa {
                        this.sync_selection_from_row_ix(Some(*row_ix), cx);
                    }
                    this.begin_edit_at(*row_ix, *col_ix, window, cx);
                }
                TableEvent::SelectCell(row_ix, col_ix) => {
                    if this.suppress_table_select_sync {
                        return;
                    }
                    this.close_picker_if_open(window, cx);
                    let (is_gutter, is_qa, is_group_hdr, cell_key) = {
                        let d = table.read(cx).delegate();
                        let is_gh = matches!(
                            d.snapshot.display_row(*row_ix),
                            Some(DisplayRow::GroupHeader(_))
                        );
                        let key = d.snapshot.data_row_at(*row_ix).and_then(|v| {
                            d.visible_column(*col_ix).map(|c| (v.row_id, c.name.clone()))
                        });
                        (
                            d.is_gutter_col(*col_ix),
                            d.is_quick_add_row(*row_ix),
                            is_gh,
                            key,
                        )
                    };
                    table.update(cx, |tbl, _| {
                        tbl.delegate_mut().active_cell = cell_key;
                    });
                    if is_gutter || is_qa || is_group_hdr {
                        return;
                    }
                    let mods = window.modifiers();
                    let is_secondary = if cfg!(target_os = "macos") {
                        mods.platform
                    } else {
                        mods.control
                    };
                    if mods.shift {
                        this.select_row_range_to(*row_ix, cx);
                    } else if is_secondary {
                        this.toggle_row_selection_at(*row_ix, true, cx);
                    } else {
                        this.sync_selection_from_row_ix(Some(*row_ix), cx);
                    }
                    cx.notify();
                }
                TableEvent::SelectRow(row_ix) => {
                    if this.suppress_table_select_sync {
                        return;
                    }
                    this.close_picker_if_open(window, cx);
                    table.update(cx, |tbl, _| {
                        tbl.delegate_mut().active_cell = None;
                    });
                    {
                        let d = table.read(cx).delegate();
                        if d.is_quick_add_row(*row_ix) || d.snapshot.data_row_at(*row_ix).is_none()
                        {
                            return;
                        }
                    }
                    let mods = window.modifiers();
                    let is_secondary = if cfg!(target_os = "macos") {
                        mods.platform
                    } else {
                        mods.control
                    };
                    if mods.shift {
                        this.select_row_range_to(*row_ix, cx);
                    } else if is_secondary {
                        this.toggle_row_selection_at(*row_ix, true, cx);
                    } else {
                        this.sync_selection_from_row_ix(Some(*row_ix), cx);
                    }
                    cx.notify();
                }
                TableEvent::ClearSelection => {
                    if this.suppress_table_select_sync {
                        return;
                    }
                    this.close_picker_if_open(window, cx);
                    table.update(cx, |tbl, _| {
                        tbl.delegate_mut().active_cell = None;
                    });
                    this.sync_selection_from_row_ix(None, cx);
                    cx.notify();
                }
                TableEvent::ColumnWidthsChanged(widths) => {
                    this.handle_column_widths_changed(widths, window, cx);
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

        #[cfg(not(target_family = "wasm"))]
        let (views_by_table, active_view_id_by_table) = match &db {
            DbBackend::Ready { core, .. } => {
                let mut vmap = HashMap::new();
                let mut amap = HashMap::new();
                for summary in &initial_summaries {
                    if let Ok(views) = tokio.block_on(core.list_views(&summary.name))
                        && let Some(first) = views.first()
                    {
                        amap.insert(summary.name.clone(), first.id);
                        vmap.insert(summary.name.clone(), views);
                    }
                }
                (vmap, amap)
            }
            DbBackend::Connecting { .. } => build_initial_views(&initial_summaries),
        };
        #[cfg(target_family = "wasm")]
        let (views_by_table, active_view_id_by_table) = build_initial_views(&initial_summaries);

        table_state.update(cx, |table, cx| {
            table.delegate_mut().set_read_only(should_connect_pg);
            table.refresh(cx);
        });

        #[cfg(not(target_family = "wasm"))]
        let (
            initial_workspaces,
            initial_active_ws_id,
            initial_global_actor,
            initial_env_override,
        ) = {
            let registry = TeabloomConfig::load_workspace_registry();
            (
                registry.effective_workspaces(),
                registry.active_workspace().map(|w| w.id),
                registry.actor_name.clone(),
                TeabloomConfig::env_database_url().is_some(),
            )
        };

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
            #[cfg(not(target_family = "wasm"))]
            disk_cache,
            table_cache,
            cached_layout: initial_layout.clone(),
            #[cfg(not(target_family = "wasm"))]
            disk_flush_seq: 0,
            #[cfg(not(target_family = "wasm"))]
            pending_disk_tables: HashSet::new(),
            #[cfg(not(target_family = "wasm"))]
            pending_disk_manifest: false,
            #[cfg(not(target_family = "wasm"))]
            _disk_flush_task: None,
            _layout_save_task: None,
            widgets_config: WorkspaceWidgetsConfig::default(),
            widgets_save_seq: 0,
            _widgets_save_task: None,
            _realtime_task: None,
            active_sheet: None,
            quick_add_col_popover: None,
            edit_col_popover: None,
            batch_edit_popover: None,
            filter_panel: None,
            filter_eval_tracker: filter_group::FilterFormulaEvalTracker::default(),
            sort_panel_open: false,
            group_by_panel_open: false,
            settings_page: None,
            command_palette: None,
            changelog_modal: None,
            welcome_state: None,
            onboarding_state: None,
            #[cfg(not(target_family = "wasm"))]
            welcome_dismissed: TeabloomConfig::load_welcome_dismissed(),
            #[cfg(target_family = "wasm")]
            welcome_dismissed: true,
            #[cfg(not(target_family = "wasm"))]
            onboarding_completed: TeabloomConfig::load_onboarding_completed(),
            #[cfg(target_family = "wasm")]
            onboarding_completed: true,
            undo: UndoManager::new(),
            views_by_table,
            active_view_id_by_table,
            view_list_seq_by_table: HashMap::new(),
            view_tab_drop_target: None,
            suppress_filter_sync: false,
            view_save_seq: 0,
            _view_save_task: None,
            #[cfg(not(target_family = "wasm"))]
            url_override: None,
            #[cfg(not(target_family = "wasm"))]
            workspaces: initial_workspaces,
            #[cfg(not(target_family = "wasm"))]
            active_workspace_id: initial_active_ws_id,
            #[cfg(not(target_family = "wasm"))]
            global_actor_name: initial_global_actor,
            #[cfg(not(target_family = "wasm"))]
            env_url_override_active: initial_env_override,
            #[cfg(not(target_family = "wasm"))]
            bypass_env_url: false,
            rolling_back_audit_id: None,
            quick_add_child_in_flight: false,
            row_writes: RowWriteCoordinator::new(),
            #[cfg(not(target_family = "wasm"))]
            updater: UpdaterState::from_config(),
            #[cfg(not(target_family = "wasm"))]
            storage_config: TeabloomConfig::load_storage_config()
                .ok()
                .flatten()
                .map(|(cfg, _)| cfg),
            #[cfg(not(target_family = "wasm"))]
            attachment_cache: teabloom_core::AttachmentCache::default_location(),
            #[cfg(not(target_family = "wasm"))]
            attachment_thumb_paths: HashMap::new(),
            #[cfg(not(target_family = "wasm"))]
            attachment_inflight_thumbs: HashSet::new(),
            attachment_uploading: false,
            #[cfg(not(target_family = "wasm"))]
            attachment_lightbox: None,
            #[cfg(not(target_family = "wasm"))]
            plugin_host,
            #[cfg(target_family = "wasm")]
            web_login: None,
            shared_core,
            suppress_table_select_sync: false,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };

        #[cfg(not(target_family = "wasm"))]
        view.register_enabled_plugin_panels(cx);
        view.install_default_layout(window, cx);
        if let Some(layout_json) = initial_layout {
            view.restore_saved_layout(layout_json, window, cx);
        }
        // Keep layout saves suppressed until live backend connects (or immediately enabled in Demo mode).
        view.suppress_layout_save = should_connect_pg;
        if !should_connect_pg && view.layout_needs_save {
            view.layout_needs_save = false;
            view.schedule_layout_save(window, cx);
        }

        #[cfg(target_family = "wasm")]
        {
            cx.spawn_in(window, async move |weak, cx| {
                let _ = weak.update_in(cx, |this, window, cx| {
                    this.start_web_remote_boot(window, cx);
                });
            })
            .detach();
        }

        #[cfg(not(target_family = "wasm"))]
        {
            if should_connect_pg {
                cx.spawn_in(window, async move |weak, cx| {
                    let _ = weak.update_in(cx, |this, window, cx| {
                        this.connect_postgres(window, cx);
                    });
                })
                .detach();
            } else if !view.welcome_dismissed {
                view.open_welcome_screen(window, cx);
            } else if !view.onboarding_completed {
                view.start_onboarding(window, cx);
            }

            view.init_updater_background_tasks(window, cx);
        }

        view
    }

    fn set_db(&mut self, db: DbBackend) {
        let next_core = match &db {
            DbBackend::Ready { core, .. } => Some(core.clone()),
            DbBackend::Connecting { .. } => None,
        };
        self.shared_core.set_core(next_core);
        self.db = db;
    }

    pub fn loading_phase(&self) -> &LoadingPhase {
        &self.loading_phase
    }

    pub fn is_read_only(&self) -> bool {
        matches!(self.db, DbBackend::Connecting { .. })
    }

    pub fn active_table_name(&self) -> &str {
        &self.active_table_name
    }

    pub fn has_no_tables(&self) -> bool {
        self.tables.is_empty()
    }

    /// True when any modal sheet, full-window settings page, command palette,
    /// or floating popover is open — used to suppress background context menus.
    pub fn has_blocking_overlay(&self) -> bool {
        self.active_sheet.is_some()
            || self.settings_page.is_some()
            || self.welcome_state.is_some()
            || self.command_palette.is_some()
            || self.quick_add_col_popover.is_some()
            || self.edit_col_popover.is_some()
            || self.batch_edit_popover.is_some()
            || self.filter_panel.is_some()
            || self.sort_panel_open
            || self.group_by_panel_open
    }

    pub(super) fn active_core(&self) -> Option<Arc<CoreService>> {
        match &self.db {
            DbBackend::Ready { core, .. } => Some(core.clone()),
            DbBackend::Connecting { .. } => None,
        }
    }

    pub(super) fn is_postgres_connected(&self) -> bool {
        matches!(
            self.db,
            DbBackend::Ready {
                kind: BackendKind::Postgres,
                ..
            }
        )
    }

    pub(super) fn is_sqlite_connected(&self) -> bool {
        matches!(
            self.db,
            DbBackend::Ready {
                kind: BackendKind::Sqlite { .. },
                ..
            }
        )
    }

    pub(super) fn is_persistent_backend(&self) -> bool {
        matches!(
            self.db,
            DbBackend::Ready {
                kind: BackendKind::Postgres | BackendKind::Sqlite { .. } | BackendKind::Remote,
                ..
            }
        )
    }

    #[allow(dead_code)]
    pub(super) fn is_remote_connected(&self) -> bool {
        matches!(
            self.db,
            DbBackend::Ready {
                kind: BackendKind::Remote,
                ..
            }
        )
    }

    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub(super) fn sqlite_display_name(&self) -> Option<&str> {
        match &self.db {
            DbBackend::Ready {
                kind: BackendKind::Sqlite { display_name },
                ..
            } => Some(display_name.as_str()),
            _ => None,
        }
    }

    pub(super) fn is_demo_mode(&self) -> bool {
        matches!(
            self.db,
            DbBackend::Ready {
                kind: BackendKind::Demo { .. },
                ..
            }
        )
    }

    fn cache_key(&self) -> Option<&str> {
        match &self.db {
            DbBackend::Connecting { cache_key, .. } => Some(cache_key.as_str()),
            DbBackend::Ready { cache_key, .. } => cache_key.as_deref(),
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
            #[cfg(not(target_family = "wasm"))]
            plugin_host: self.plugin_host.clone(),
            shared_core: self.shared_core.clone(),
        }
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

    fn has_attachment_lightbox(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        {
            self.attachment_lightbox.is_some()
        }
        #[cfg(target_family = "wasm")]
        {
            false
        }
    }
}

impl Focusable for WorkspaceView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(target_family = "wasm")]
        {
            if let Some(overlay) = self.render_web_login_overlay(window, cx) {
                return overlay;
            }
            self.sync_web_ime_cursor(window, cx);
        }
        let _ = window;

        if let Some(settings) = &self.settings_page {
            return div()
                .relative()
                .size_full()
                .child(self.render_settings_page(settings, cx))
                .children(self.render_command_palette(cx))
                .children(self.render_changelog_modal(cx))
                .into_any_element();
        }

        let theme = cx.theme();

        v_flex()
            .relative()
            .key_context("TeabloomWorkspace")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ToggleCommandPalette, window, cx| {
                this.toggle_command_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.toggle_settings_page(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenWelcome, window, cx| {
                this.open_welcome_screen(window, cx);
            }))
            .on_action(cx.listener(|this, _: &StartOnboarding, window, cx| {
                this.start_onboarding(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CheckForUpdates, window, cx| {
                #[cfg(not(target_family = "wasm"))]
                this.open_updater_and_check(window, cx);
                #[cfg(target_family = "wasm")]
                let _ = (this, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenChangelog, window, cx| {
                this.open_changelog_modal(window, cx);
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
            .on_action(cx.listener(|this, _: &FocusFilter, window, cx| {
                this.focus_filter_input(window, cx);
            }))
            .on_action(cx.listener(|this, _: &RefreshTable, window, cx| {
                this.refresh_current_table(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleRowNumbers, window, cx| {
                this.toggle_row_numbers(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleFreezeFirstColumn, window, cx| {
                this.toggle_freeze_first_column(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleLockView, window, cx| {
                this.toggle_active_view_lock(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleDarkMode, window, cx| {
                this.toggle_dark_mode(window, cx);
            }))
            .on_key_down(cx.listener(|this, ev: &gpui_kit::KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    if this.cancel_view_tab_drag(window, cx) {
                        cx.stop_propagation();
                    } else if matches!(this.active_sheet, Some(ActiveSheet::MarkdownFocus(_))) {
                        this.close_markdown_focus_modal(window, cx);
                        cx.stop_propagation();
                    } else if this.has_attachment_lightbox() {
                        this.close_attachment_lightbox(cx);
                        cx.stop_propagation();
                    } else if this.sort_panel_open {
                        this.close_sort_panel(cx);
                        cx.stop_propagation();
                    } else if this.filter_panel.is_some() {
                        this.close_filter_panel(cx);
                        cx.stop_propagation();
                    } else if this.group_by_panel_open {
                        this.close_group_by_panel(cx);
                        cx.stop_propagation();
                    }
                }
            }))
            .on_mouse_up(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, event: &gpui_kit::MouseUpEvent, window, cx| {
                    if this.has_active_fill_drag(cx) {
                        this.finish_fill_drag(event.modifiers.alt, window, cx);
                    }
                    if !cx.has_active_drag() {
                        this.clear_view_tab_drag_target(cx);
                        this.clear_row_drag_target(cx);
                    } else {
                        let weak = cx.entity().downgrade();
                        window.defer(cx, move |_window, cx| {
                            if !cx.has_active_drag() {
                                let _ = weak.update(cx, |ws, cx| {
                                    ws.clear_view_tab_drag_target(cx);
                                    ws.clear_row_drag_target(cx);
                                });
                            }
                        });
                    }
                }),
            )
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
                            .children(self.render_filter_panel(cx))
                            .children(self.render_sort_panel(cx))
                            .children(self.render_group_by_panel(cx))
                            .children(self.render_banner(cx))
                            .children(self.render_active_sheet(cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .child(self.dock_area.clone()),
                            )
                            .children(self.render_multi_select_bar(cx)),
                    ),
            )
            .child(self.render_status_bar(cx))
            .children(self.render_onboarding_card(cx))
            .children(self.render_attachment_lightbox(cx))
            .children(self.render_view_form_modal(cx))
            .children(self.render_markdown_focus_modal(cx))
            .children(self.render_welcome_overlay(cx))
            .children(self.render_command_palette(cx))
            .children(self.render_changelog_modal(cx))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use teabloom_core::{
        FilterCombinator, FilterGroup, FilterOp, FilterRule, GroupAggOp, GroupByConfig,
        SortDirection, SortSpec,
    };

    #[test]
    fn preserved_view_state_prunes_dropped_column_references() {
        let mut state = PreservedViewState {
            filter_query: "alpha".to_string(),
            structured_filters: Some(FilterGroup {
                combinator: FilterCombinator::And,
                rules: vec![
                    FilterRule {
                        column: "status".to_string(),
                        op: FilterOp::Eq,
                        value: Some(serde_json::json!("Todo")),
                        value_end: None,
                    },
                    FilterRule {
                        column: "title".to_string(),
                        op: FilterOp::Contains,
                        value: Some(serde_json::json!("Task")),
                        value_end: None,
                    },
                ],
            }),
            formula_matched_row_ids: None,
            group_by: Some(GroupByConfig {
                column: "status".to_string(),
                aggregations: BTreeMap::from([("hours".to_string(), GroupAggOp::Sum)]),
            }),
            collapsed_groups: HashSet::from([Some("Todo".to_string())]),
            sorts: vec![SortSpec {
                column_name: "status".to_string(),
                direction: SortDirection::Descending,
            }],
            expanded_ids: HashSet::from([1, 2]),
        };

        state.prune_dropped_column("status");
        assert!(state.sorts.is_empty());
        assert!(state.group_by.is_none());
        assert!(state.collapsed_groups.is_empty());
        let rules = &state.structured_filters.as_ref().unwrap().rules;
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].column, "title");

        // Pruning the last remaining filter column clears structured_filters completely.
        state.prune_dropped_column("title");
        assert!(state.structured_filters.is_none());
        assert_eq!(state.expanded_ids.len(), 2);
    }

    #[test]
    fn drop_column_error_messages_are_bilingual() {
        for locale in [Locale::En, Locale::ZhCn] {
            assert!(!locale.btn_deleting().is_empty());
            assert!(!locale.err_drop_column_read_only().is_empty());
            assert!(locale.err_drop_last_column("title").contains("title"));
            let failed = locale.err_drop_column_failed("status", "boom");
            assert!(failed.contains("status"));
            assert!(failed.contains("boom"));
            assert!(!locale.err_worker_stopped().is_empty());
        }
    }

    fn summary(id: i64, name: &str) -> TableSummary {
        TableSummary {
            id,
            name: name.to_string(),
            display_name: name.to_string(),
            tree_enabled: true,
            primary_col_id: None,
            row_count: 0,
        }
    }

    #[test]
    fn wasm_connecting_placeholder_avoids_hardcoded_postgresql() {
        for locale in [Locale::En, Locale::ZhCn] {
            let web_snap = connecting_placeholder_snapshot(locale, true);
            assert!(web_snap.schema.name.is_empty());
            assert_eq!(
                web_snap.schema.display_name,
                locale.connecting_server_placeholder_title()
            );
            assert!(
                !web_snap
                    .schema
                    .display_name
                    .to_ascii_lowercase()
                    .contains("postgres"),
                "WASM connecting placeholder must stay backend-agnostic"
            );

            let desktop_snap = connecting_placeholder_snapshot(locale, false);
            assert_eq!(
                desktop_snap.schema.display_name,
                locale.connecting_placeholder_title()
            );
        }
    }

    #[test]
    fn empty_tables_placeholder_replaces_connecting_title_bilingually() {
        for locale in [Locale::En, Locale::ZhCn] {
            let empty_snap = super::cache::empty_tables_placeholder_snapshot(locale);
            assert!(empty_snap.schema.name.is_empty());
            assert_eq!(empty_snap.schema.display_name, locale.empty_tables_title());
            assert_ne!(
                empty_snap.schema.display_name,
                locale.connecting_placeholder_title()
            );
            assert_ne!(
                empty_snap.schema.display_name,
                locale.connecting_server_placeholder_title()
            );
            assert!(empty_snap.rows.is_empty());
            assert!(empty_snap.schema.columns.is_empty());

            assert!(!locale.empty_tables_desc().is_empty());
            assert!(!locale.empty_tables_btn_new().is_empty());
            assert!(!locale.empty_tables_btn_templates().is_empty());
            assert!(locale.banner_table_created("tasks").contains("tasks"));
            assert!(locale.banner_table_deleted("tasks").contains("tasks"));
        }
    }

    #[test]
    fn post_drop_table_action_handles_last_table_one_to_zero_and_fallback() {
        // 1 -> 0: dropping the last remaining table enters the clean empty state.
        assert_eq!(
            resolve_post_drop_table_action(&[], "todos", "todos"),
            PostDropTableAction::EnterEmptyState
        );
        // External drop leaving 0 tables also enters the clean empty state.
        assert_eq!(
            resolve_post_drop_table_action(&[], "todos", "other"),
            PostDropTableAction::EnterEmptyState
        );

        // 2 -> 1: dropping the active table selects the next available table.
        let remaining = vec![summary(2, "projects")];
        assert_eq!(
            resolve_post_drop_table_action(&remaining, "todos", "todos"),
            PostDropTableAction::SelectTable("projects".to_string())
        );

        // 2 -> 1: dropping a non-active table keeps the current active table.
        assert_eq!(
            resolve_post_drop_table_action(&remaining, "projects", "todos"),
            PostDropTableAction::KeepActive
        );

        // Active table missing from remaining list selects the first remaining table.
        assert_eq!(
            resolve_post_drop_table_action(&remaining, "deleted_elsewhere", "other"),
            PostDropTableAction::SelectTable("projects".to_string())
        );
    }
}
