pub mod cache;
pub mod config;
pub mod error;
pub mod filter;
pub mod formula;
pub mod gantt;
pub mod ident;
pub mod import_export;
pub mod kanban;
pub mod model;
pub mod pg;
pub mod realtime;
pub mod seed;
pub mod service;
pub mod tree;
pub mod updater;
pub mod widgets;

pub use cache::{
    CACHE_SCHEMA_VERSION, CachedManifest, CachedTableSnapshot, DiskCache,
    cache_key_for_database_url,
};
pub use config::{ConfigSource, TeabloomConfig, UpdatePreferences};
pub use error::{CoreError, Result};
pub use filter::{
    FilterRuleStatus, allowed_filter_ops, check_filter_rule_status, count_active_filter_rules,
    default_filter_op, evaluate_filter_group, evaluate_filter_rule, has_formula_filter_rule,
    is_cell_empty,
};
pub use formula::{
    DEFAULT_BATCH_TIMEOUT_MS, DEFAULT_CELL_TIMEOUT_MS, FormulaColPlan, FormulaDeps, FormulaEngine,
    FormulaPlan, MAX_DESCENDANT_DEPTH, MAX_DESCENDANTS_PER_ROW, RefTableIndex,
    analyze_formula_deps,
};
pub use gantt::{
    GANTT_HEADER_HEIGHT_PX, GANTT_RESIZE_HANDLE_PX, GANTT_ROW_HEIGHT_PX, GanttBoardState,
    GanttDragMode, GanttDragOutcome, GanttHeaderGroup, GanttRow, GanttRowBar, GanttTick,
    available_gantt_color_columns, available_gantt_date_columns, bar_span_px, build_gantt_board,
    build_header_groups, build_timeline_ticks, compute_gantt_drag_outcome,
    compute_timeline_bounds, date_to_x, day_width_px, default_gantt_config, delta_px_to_days,
    parse_cell_date, timeline_total_width_px,
};
pub use ident::{qualified_data_table, quote_ident, validate_column_name, validate_table_name};
pub use import_export::{
    DataFileFormat, ExportOptions, ExportOutput, ExportScope, IMPORT_MAX_COLLECTED_ERRORS,
    IMPORT_MAX_DISPLAY_ERRORS, IMPORT_PREVIEW_SAMPLE_ROWS, ImportColumnMapping, ImportColumnTarget,
    ImportCommitPlan, ImportCommitResult, ImportErrorKind, ImportMappingConfig, ImportRawCell,
    ImportRowError, ImportValidationReport, MAX_IMPORT_BYTES, MAX_IMPORT_ROWS, MAX_PASTE_BYTES,
    MAX_PASTE_CELLS, MAX_PASTE_ROWS, ParsedImportRow, ParsedImportTable, ParsedTsvGrid,
    ParsedTsvRow, PasteCommitPlan, PasteCommitResult, PasteTargetMode, PasteUndoRedoResult,
    PasteValidationReport, PlannedImportRow, PlannedPasteInsert, PlannedPasteUpdate, UTF8_BOM,
    apply_import_plan_local, apply_paste_plan_local, auto_map_columns, export_snapshot_to_bytes,
    parse_import_bytes, parse_tsv_clipboard, validate_and_plan_import, validate_and_plan_tsv_paste,
};
pub use kanban::{
    DEFAULT_KANBAN_CARD_FIELD_LIMIT, KanbanBoardState, KanbanLane, KanbanLaneKey,
    available_kanban_group_columns, build_kanban_board, default_kanban_card_columns,
    resolve_kanban_card_columns,
};
pub use model::{
    ActorSource, AuditContext, BatchOpResult, BatchRowOp, BatchWriteResult, CellValue,
    ChildDeletePolicy, ColId, ColType, ColumnOptions, ColumnSchema, ColumnUpdatePatch,
    ConditionalStyleRule, FilterCombinator, FilterGroup, FilterOp, FilterRule, FormulaError,
    GanttScale, GanttViewConfig, GetTreeOptions, GroupAggOp, GroupByConfig, KanbanViewConfig,
    MAX_BATCH_ROW_OPS, MAX_COLUMN_WIDTH_PX, MIN_COLUMN_WIDTH_PX, NewColumnDef, NewTableDef,
    PageLayout, QueryRowsOptions, RollbackResult, RowAuditEntry, RowData, RowId, SelectOption,
    SortDirection, SortSpec, StyleConditionOp, StyleTarget, TableSchema, TableSummary, ViewConfig,
    ViewDef, ViewType, WidgetLink, WidgetLinkKind, build_default_row_values, clamp_column_width,
    sanitize_column_widths,
};
pub use pg::{PgStore, validate_batch_ops_structure};
pub use realtime::{
    COALESCE_WINDOW_MS, ChangeCoalescer, NOTIFY_CHANNEL, RawChangeNotification, RealtimeEvent,
    spawn_change_listener,
};
pub use seed::{
    build_sample_inventory_snapshot, build_sample_suppliers_snapshot, build_sample_todos_snapshot,
    build_stress_test_snapshot, inventory_table_def, stress_inventory_table_def,
    suppliers_table_def, todos_table_def,
};
pub use service::{
    CommandHandler, CoreService, EvaluatedRow, LoadedSnapshotWithRefs, QueryRowsResult,
    TreeNodeResult, UpsertFormulaResult,
};
pub use tree::{
    DisplayRow, GroupAggValue, GroupHeaderRow, SortOrderPlan, TableSnapshot, TreeIndex, VisibleRow,
};
pub use updater::{
    ALLOWED_UPDATE_HOSTS, AUTO_CHECK_INTERVAL_SECS, DEFAULT_STARTUP_CHECK_DELAY_SECS,
    DownloadProgress, MANIFEST_SCHEMA_VERSION, REPO_NAME, REPO_OWNER, ReleaseAsset, ReleaseAssets,
    ReleaseManifest, RuntimeInstallCapability, StagedUpdate, SwapScriptConfig, UpdateAvailability,
    UpdateChannel, UpdateError, UpdateErrorKind, UpdaterClient, UrlPolicy,
    cleanup_stale_update_artifacts, compute_file_sha256, current_app_version,
    default_updates_cache_dir, detect_current_install_capability, detect_install_capability,
    extract_plist_string, format_bytes, generate_swap_script, is_remote_newer,
    is_valid_sha256_hex, launch_detached_swap_helper, parse_version, resolve_app_bundle_from_exe,
    shell_single_quote, should_auto_check, validate_manifest, validate_staged_app_bundle,
    validate_update_url, verify_file_sha256,
};
pub use widgets::{
    AlertSeverity, CHART_MAX_BARS, ChartAggregation, ChartBar, ChartMetric, ChartOrientation,
    ChartWidgetConfig, DEFAULT_INVENTORY_FIXED_THRESHOLD, InventoryAlertConfig,
    InventoryAlertItem, InventoryAlertSummary, MAX_MARKDOWN_NOTE_BYTES, MarkdownBlock,
    MarkdownInline, NotesScope, NotesWidgetConfig, ThresholdMode, ThresholdOp,
    WORKSPACE_WIDGETS_LAYOUT_NAME, WorkspaceWidgetsConfig, available_chart_group_columns,
    available_chart_value_columns, compute_chart_aggregation, compute_inventory_alerts,
    default_chart_group_column, default_chart_value_column, detect_default_qty_column,
    detect_default_threshold_column, format_compact_number, parse_markdown,
    parse_markdown_inlines, truncate_markdown_bytes,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_validation_rejects_injection_and_reserved() {
        assert!(validate_table_name("todos").is_ok());
        assert!(validate_table_name("inventory_2026").is_ok());
        assert!(validate_table_name("").is_err());
        assert!(validate_table_name("1abc").is_err());
        assert!(validate_table_name("UpperCase").is_err());
        assert!(validate_table_name("todos; DROP TABLE users").is_err());
        assert!(validate_table_name(&"a".repeat(64)).is_err());

        assert!(validate_column_name("title").is_ok());
        assert!(validate_column_name("id").is_err());
        assert!(validate_column_name("parent_id").is_err());
        assert!(validate_column_name("row_version").is_err());
    }

    #[test]
    fn cell_value_parsing_validates_types() {
        let opts = ColumnOptions {
            choices: vec![
                SelectOption::new("Todo", None),
                SelectOption::new("Done", None),
            ],
            ..Default::default()
        };
        assert_eq!(
            CellValue::parse_from_input("qty", ColType::Integer, "42", &opts).unwrap(),
            CellValue::Integer(42)
        );
        assert!(CellValue::parse_from_input("qty", ColType::Integer, "3.14", &opts).is_err());
        assert_eq!(
            CellValue::parse_from_input("price", ColType::Number, "19.95", &opts).unwrap(),
            CellValue::Number(19.95)
        );
        assert!(CellValue::parse_from_input("price", ColType::Number, "NaN", &opts).is_err());
        assert_eq!(
            CellValue::parse_from_input("done", ColType::Boolean, "true", &opts).unwrap(),
            CellValue::Boolean(true)
        );
        assert!(
            CellValue::parse_from_input("due", ColType::Date, "2026-12-04", &opts).is_ok()
        );
        assert!(
            CellValue::parse_from_input("due", ColType::Date, "12/04/2026", &opts).is_err()
        );
        assert!(
            CellValue::parse_from_input("status", ColType::SingleSelect, "Todo", &opts).is_ok()
        );
        assert!(
            CellValue::parse_from_input("status", ColType::SingleSelect, "Invalid", &opts).is_err()
        );
    }

    #[test]
    fn stress_test_snapshot_builds_10k_four_level_tree() {
        let snap = build_stress_test_snapshot(10_000);
        assert_eq!(snap.total_rows(), 10_000);
        assert_eq!(snap.visible_count(), 10_000);
        let max_depth = snap
            .tree
            .visible_rows
            .iter()
            .map(|r| r.depth)
            .max()
            .unwrap_or(0);
        assert_eq!(max_depth, 3); // 4 levels: depth 0, 1, 2, 3
    }
}
