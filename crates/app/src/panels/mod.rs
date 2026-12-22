mod chart_widget;
mod detail_card;
mod gantt;
mod kanban;
mod summary_bar;
mod tree_grid;

use std::sync::Arc;

use gpui_kit::App;
use gpui_kit::component::dock::register_panel;

use crate::widgets::{DockHostRegistry, WidgetFactory};

pub use chart_widget::{ChartWidgetFactory, ChartWidgetPanel};
pub use detail_card::{DetailCardPanel, DetailCardWidgetFactory};
pub use summary_bar::{SummaryBarPanel, SummaryBarWidgetFactory};
pub use tree_grid::TreeGridWidgetFactory;

pub const PANEL_TREE_GRID: &str = "TreeGridPanel";
pub const PANEL_DETAIL_CARD: &str = "DetailCardPanel";
pub const PANEL_SUMMARY_BAR: &str = "SummaryBarPanel";
pub const PANEL_CHART_WIDGET: &str = "ChartWidgetPanel";

/// Retired built-in panel names kept solely so persisted legacy Dock layouts can
/// silently prune them on load without panicking or resetting the user's layout.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub const RETIRED_BUILTIN_PANELS: &[&str] = &["InventoryAlertPanel", "MarkdownNotesPanel"];

// ---------------------------------------------------------------------------
// Global Panel Registration for DockArea::load deserialization
// ---------------------------------------------------------------------------

/// Register all built-in Teabloom dockable panels once at startup (`main.rs`).
pub fn register_builtin_panels(cx: &mut App) {
    let factories: Vec<Arc<dyn WidgetFactory>> = vec![
        Arc::new(TreeGridWidgetFactory),
        Arc::new(DetailCardWidgetFactory),
        Arc::new(SummaryBarWidgetFactory),
        Arc::new(ChartWidgetFactory),
    ];

    for factory in factories {
        let kind = factory.kind();
        let factory_ref = factory.clone();
        register_panel(cx, kind, move |build_ctx, window, cx| {
            let dock_id = build_ctx.dock_area().entity_id();
            let host = DockHostRegistry::lookup(dock_id, cx)
                .expect("DockHostRegistry must contain WidgetHostContext before DockArea::load");
            factory_ref.create_panel(kind.to_string(), serde_json::Value::Null, host, window, cx)
        });
    }
}
