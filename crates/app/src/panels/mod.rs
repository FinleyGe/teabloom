mod chart_widget;
mod detail_card;
mod gantt;
mod inventory_alert;
mod kanban;
mod markdown_notes;
mod summary_bar;
mod tree_grid;

use std::sync::Arc;

use gpui_kit::App;
use gpui_kit::component::dock::register_panel;

use crate::widgets::{DockHostRegistry, WidgetFactory};

pub use chart_widget::{ChartWidgetFactory, ChartWidgetPanel};
pub use detail_card::{DetailCardPanel, DetailCardWidgetFactory};
pub use inventory_alert::{InventoryAlertPanel, InventoryAlertWidgetFactory};
pub use markdown_notes::{MarkdownNotesPanel, MarkdownNotesWidgetFactory};
pub use summary_bar::{SummaryBarPanel, SummaryBarWidgetFactory};
pub use tree_grid::TreeGridWidgetFactory;

pub const PANEL_TREE_GRID: &str = "TreeGridPanel";
pub const PANEL_DETAIL_CARD: &str = "DetailCardPanel";
pub const PANEL_SUMMARY_BAR: &str = "SummaryBarPanel";
pub const PANEL_CHART_WIDGET: &str = "ChartWidgetPanel";
pub const PANEL_MARKDOWN_NOTES: &str = "MarkdownNotesPanel";
pub const PANEL_INVENTORY_ALERT: &str = "InventoryAlertPanel";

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
        Arc::new(MarkdownNotesWidgetFactory),
        Arc::new(InventoryAlertWidgetFactory),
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
