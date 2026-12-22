use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use gpui_kit::component::dock::{BasePanelView, DockArea};
use gpui_kit::component::table::TableState;
use gpui_kit::{App, Context, Entity, EntityId, EventEmitter, Global, WeakEntity, Window};
use teabloom_core::{CoreService, RowId};

use crate::delegate::TreeGridDelegate;
#[cfg(not(target_family = "wasm"))]
use crate::plugins::ShellPluginHost;
use crate::runtime::TokioBridge;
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
    multi_by_table: HashMap<String, HashSet<RowId>>,
    anchor_by_table: HashMap<String, RowId>,
}

impl EventEmitter<SelectionChanged> for SelectionChannel {}

impl SelectionChannel {
    pub fn new(initial_table: impl Into<String>) -> Self {
        Self {
            active_table: initial_table.into(),
            selected_by_table: HashMap::new(),
            multi_by_table: HashMap::new(),
            anchor_by_table: HashMap::new(),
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

    pub fn multi_selected_for(&self, table: &str) -> HashSet<RowId> {
        self.multi_by_table.get(table).cloned().unwrap_or_default()
    }

    pub fn active_multi_selected(&self) -> HashSet<RowId> {
        self.multi_selected_for(&self.active_table)
    }

    pub fn active_multi_count(&self) -> usize {
        self.multi_by_table
            .get(&self.active_table)
            .map_or(0, HashSet::len)
    }

    /// Single-row cursor selection (also clears explicit multi-selection on `table` and sets anchor).
    pub fn set_selection(
        &mut self,
        table: String,
        row_id: Option<RowId>,
        cx: &mut Context<Self>,
    ) {
        let prev = self.selected_by_table.get(&table).copied().flatten();
        let had_multi = self
            .multi_by_table
            .get(&table)
            .is_some_and(|s| !s.is_empty());
        let active_changed = self.active_table != table;
        if prev != row_id || had_multi || active_changed {
            self.active_table = table.clone();
            self.selected_by_table.insert(table.clone(), row_id);
            if let Some(id) = row_id {
                self.anchor_by_table.insert(table.clone(), id);
            } else {
                self.anchor_by_table.remove(&table);
            }
            if had_multi {
                self.multi_by_table.remove(&table);
            }
            cx.emit(SelectionChanged { table, row_id });
            cx.notify();
        }
    }

    /// Toggle `row_id` in the multi-selection set.
    /// When `seed_from_active` is true (e.g. `Cmd/Ctrl+Click`) and no multi-selection exists yet,
    /// the previously focused row is included before toggling `row_id`.
    pub fn toggle_multi_row(
        &mut self,
        table: String,
        row_id: RowId,
        seed_from_active: bool,
        cx: &mut Context<Self>,
    ) {
        self.active_table = table.clone();
        let prev_active = self.selected_by_table.get(&table).copied().flatten();
        let set = self.multi_by_table.entry(table.clone()).or_default();
        if set.is_empty()
            && seed_from_active
            && let Some(prev) = prev_active
            && prev != row_id
        {
            set.insert(prev);
        }
        if !set.remove(&row_id) {
            set.insert(row_id);
        }
        self.selected_by_table.insert(table.clone(), Some(row_id));
        self.anchor_by_table.insert(table.clone(), row_id);
        cx.emit(SelectionChanged {
            table,
            row_id: Some(row_id),
        });
        cx.notify();
    }

    /// Select all rows in `visible_ids` between the current anchor (or active row) and `target_row_id`.
    pub fn select_range(
        &mut self,
        table: String,
        visible_ids: &[RowId],
        target_row_id: RowId,
        cx: &mut Context<Self>,
    ) {
        self.active_table = table.clone();
        let anchor = self
            .anchor_by_table
            .get(&table)
            .copied()
            .or_else(|| self.selected_by_table.get(&table).copied().flatten())
            .filter(|id| visible_ids.contains(id))
            .unwrap_or(target_row_id);
        self.anchor_by_table.insert(table.clone(), anchor);

        let range = compute_range_selection(visible_ids, anchor, target_row_id);
        self.multi_by_table.insert(table.clone(), range);
        self.selected_by_table
            .insert(table.clone(), Some(target_row_id));
        cx.emit(SelectionChanged {
            table,
            row_id: Some(target_row_id),
        });
        cx.notify();
    }

    /// Replace the multi-selection set on `table` (e.g. Select All Visible).
    pub fn set_multi_selection(
        &mut self,
        table: String,
        row_ids: HashSet<RowId>,
        active_row: Option<RowId>,
        cx: &mut Context<Self>,
    ) {
        self.active_table = table.clone();
        if row_ids.is_empty() {
            self.multi_by_table.remove(&table);
        } else {
            self.multi_by_table.insert(table.clone(), row_ids);
        }
        if let Some(id) = active_row {
            self.selected_by_table.insert(table.clone(), Some(id));
            self.anchor_by_table.entry(table.clone()).or_insert(id);
        }
        let row_id = self.selected_for(&table);
        cx.emit(SelectionChanged { table, row_id });
        cx.notify();
    }

    /// Clear explicit multi-selection while keeping the active cursor row intact.
    pub fn clear_multi_selection(&mut self, table: &str, cx: &mut Context<Self>) -> bool {
        let removed = self
            .multi_by_table
            .remove(table)
            .is_some_and(|s| !s.is_empty());
        if removed {
            let row_id = self.selected_for(table);
            cx.emit(SelectionChanged {
                table: table.to_string(),
                row_id,
            });
            cx.notify();
        }
        removed
    }

    /// Remove any multi-selected or anchored IDs that no longer exist in `existing_ids`.
    pub fn prune_missing(&mut self, table: &str, existing_ids: &HashSet<RowId>, cx: &mut Context<Self>) {
        let mut changed = false;
        if let Some(set) = self.multi_by_table.get_mut(table) {
            let before = set.len();
            set.retain(|id| existing_ids.contains(id));
            if set.len() != before {
                changed = true;
            }
            if set.is_empty() {
                self.multi_by_table.remove(table);
            }
        }
        if self
            .anchor_by_table
            .get(table)
            .is_some_and(|id| !existing_ids.contains(id))
        {
            self.anchor_by_table.remove(table);
            changed = true;
        }
        if changed {
            let row_id = self.selected_for(table);
            cx.emit(SelectionChanged {
                table: table.to_string(),
                row_id,
            });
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

/// Compute the contiguous inclusive set of row IDs between `anchor` and `target` in `visible_ids`.
pub fn compute_range_selection(
    visible_ids: &[RowId],
    anchor: RowId,
    target: RowId,
) -> HashSet<RowId> {
    let Some(target_pos) = visible_ids.iter().position(|&id| id == target) else {
        return HashSet::from([target]);
    };
    let anchor_pos = visible_ids
        .iter()
        .position(|&id| id == anchor)
        .unwrap_or(target_pos);
    let (start, end) = if anchor_pos <= target_pos {
        (anchor_pos, target_pos)
    } else {
        (target_pos, anchor_pos)
    };
    visible_ids[start..=end].iter().copied().collect()
}

/// Thread-safe handle to the active `CoreService` and `TokioBridge` so `gpui-shell` host modules
/// can execute read-only queries without borrowing `WorkspaceView` (preventing GPUI entity
/// reentrancy panics during layout restore, panel creation, or settings reload).
#[derive(Clone)]
pub struct SharedCoreHandle {
    core: Arc<RwLock<Option<Arc<CoreService>>>>,
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    tokio: TokioBridge,
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
impl SharedCoreHandle {
    pub fn new(initial_core: Option<Arc<CoreService>>, tokio: TokioBridge) -> Self {
        Self {
            core: Arc::new(RwLock::new(initial_core)),
            tokio,
        }
    }

    pub fn set_core(&self, core: Option<Arc<CoreService>>) {
        if let Ok(mut guard) = self.core.write() {
            *guard = core;
        }
    }

    pub fn core(&self) -> Option<Arc<CoreService>> {
        self.core.read().ok().and_then(|g| g.clone())
    }

    pub fn tokio(&self) -> TokioBridge {
        self.tokio.clone()
    }
}

/// Host handles injected into built-in panels and `gpui-shell` plugin widgets.
#[derive(Clone)]
pub struct WidgetHostContext {
    pub workspace: WeakEntity<WorkspaceView>,
    pub table_state: Entity<TableState<TreeGridDelegate>>,
    pub selection: Entity<SelectionChannel>,
    #[cfg(not(target_family = "wasm"))]
    pub plugin_host: Entity<ShellPluginHost>,
    #[allow(dead_code)]
    pub shared_core: SharedCoreHandle,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_range_selection_forward_and_backward() {
        let visible = vec![10, 20, 30, 40, 50];
        assert_eq!(
            compute_range_selection(&visible, 20, 40),
            HashSet::from([20, 30, 40])
        );
        assert_eq!(
            compute_range_selection(&visible, 40, 20),
            HashSet::from([20, 30, 40])
        );
        assert_eq!(
            compute_range_selection(&visible, 30, 30),
            HashSet::from([30])
        );
        // Missing anchor falls back to target alone.
        assert_eq!(
            compute_range_selection(&visible, 999, 40),
            HashSet::from([40])
        );
    }

    #[test]
    fn shared_core_handle_updates_without_workspace_borrow() {
        let tokio = TokioBridge::new();
        let handle = SharedCoreHandle::new(None, tokio);
        assert!(handle.core().is_none());

        let store = Arc::new(teabloom_core::InMemoryStore::new());
        let core = Arc::new(CoreService::new(store, teabloom_core::FormulaEngine::new()));
        handle.set_core(Some(core.clone()));
        assert!(handle.core().is_some());

        handle.set_core(None);
        assert!(handle.core().is_none());
    }
}
