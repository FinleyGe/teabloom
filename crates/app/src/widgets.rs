use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::component::dock::{BasePanelView, DockArea};
use gpui_kit::component::table::TableState;
use gpui_kit::{App, Context, Entity, EntityId, EventEmitter, Global, WeakEntity, Window};
use teabloom_core::RowId;

use crate::delegate::TreeGridDelegate;
use crate::workspace::WorkspaceView;

/// Event emitted by [`SelectionChannel`] whenever the active table or a table's selected row changes.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SelectionChanged {
    pub table: String,
    pub row_id: Option<RowId>,
}

/// Shared reactive selection state connecting `TreeGridPanel`, `DetailCardPanel`,
/// `SummaryBarPanel`, and future V0.3 `gpui-shell` custom widgets.
pub struct SelectionChannel {
    active_table: String,
    selected_by_table: HashMap<String, Option<RowId>>,
}

impl EventEmitter<SelectionChanged> for SelectionChannel {}

impl SelectionChannel {
    pub fn new(initial_table: impl Into<String>) -> Self {
        Self {
            active_table: initial_table.into(),
            selected_by_table: HashMap::new(),
        }
    }

    #[allow(dead_code)]
    pub fn active_table(&self) -> &str {
        &self.active_table
    }

    pub fn active_row_id(&self) -> Option<RowId> {
        self.selected_for(&self.active_table)
    }

    pub fn selected_for(&self, table: &str) -> Option<RowId> {
        self.selected_by_table.get(table).copied().flatten()
    }

    pub fn set_selection(
        &mut self,
        table: String,
        row_id: Option<RowId>,
        cx: &mut Context<Self>,
    ) {
        let prev = self.selected_by_table.get(&table).copied().flatten();
        let active_changed = self.active_table != table;
        if prev != row_id || active_changed {
            self.active_table = table.clone();
            self.selected_by_table.insert(table.clone(), row_id);
            cx.emit(SelectionChanged { table, row_id });
            cx.notify();
        }
    }

    /// Force-notify subscribers when the selected row's underlying data or formula values changed.
    pub fn notify_data_updated(&mut self, cx: &mut Context<Self>) {
        let table = self.active_table.clone();
        let row_id = self.selected_for(&table);
        cx.emit(SelectionChanged { table, row_id });
        cx.notify();
    }
}

/// Host handles injected into built-in panels and future V0.3 `gpui-shell` widgets.
#[derive(Clone)]
pub struct WidgetHostContext {
    pub workspace: WeakEntity<WorkspaceView>,
    pub table_state: Entity<TableState<TreeGridDelegate>>,
    pub selection: Entity<SelectionChannel>,
}

/// Shared registration boundary for built-in panels and future V0.3 `gpui-shell` plugins
/// (`docs/design.md` §6.3).
pub trait WidgetFactory: Send + Sync {
    fn kind(&self) -> &'static str;

    fn create_panel(
        &self,
        widget_id: String,
        config: serde_json::Value,
        ctx: WidgetHostContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Arc<dyn BasePanelView>;
}

/// Global lookup table mapping each window's [`DockArea`] `EntityId` to its [`WidgetHostContext`],
/// allowing `gpui-component::dock::register_panel` deserialization callbacks to reconstruct panels
/// cleanly even across multiple windows.
#[derive(Default)]
pub struct DockHostRegistry {
    by_dock_area: HashMap<EntityId, WidgetHostContext>,
    latest: Option<WidgetHostContext>,
}

impl Global for DockHostRegistry {}

impl DockHostRegistry {
    pub fn register_host(dock_area_id: EntityId, host: WidgetHostContext, cx: &mut App) {
        if cx.try_global::<Self>().is_none() {
            cx.set_global(Self::default());
        }
        let reg = cx.global_mut::<Self>();
        reg.by_dock_area.insert(dock_area_id, host.clone());
        reg.latest = Some(host);
    }

    pub fn lookup(dock_area_id: EntityId, cx: &App) -> Option<WidgetHostContext> {
        let reg = cx.try_global::<Self>()?;
        reg.by_dock_area
            .get(&dock_area_id)
            .cloned()
            .or_else(|| reg.latest.clone())
    }

    pub fn unregister_host(dock_area_id: EntityId, cx: &mut App) {
        if cx.try_global::<Self>().is_some() {
            let reg = cx.global_mut::<Self>();
            reg.by_dock_area.remove(&dock_area_id);
            reg.latest = reg.by_dock_area.values().next().cloned();
        }
    }
}

pub fn dock_area_entity_id(area: &Entity<DockArea>) -> EntityId {
    area.entity_id()
}
