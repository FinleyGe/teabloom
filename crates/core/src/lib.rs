#[cfg(feature = "native")]
pub mod cache;
pub mod changelog;
#[cfg(feature = "native")]
pub mod config;
pub mod error;
pub mod filter;
pub mod formula;
pub mod gantt;
pub mod ident;
pub mod import_export;
pub mod kanban;
pub mod markdown;
pub mod memory_store;
pub mod model;
#[cfg(feature = "native")]
pub mod pg;
pub mod protocol;
pub mod realtime;
pub mod remote_store;
pub mod seed;
pub mod service;
#[cfg(feature = "native")]
pub mod sqlite_store;
#[cfg(feature = "native")]
pub mod storage;
pub mod store;
pub mod templates;
pub mod tree;
#[cfg(feature = "native")]
pub mod updater;
pub mod widgets;

#[cfg(feature = "native")]
pub use cache::{
    CACHE_SCHEMA_VERSION, CachedManifest, CachedTableSnapshot, DiskCache,
    cache_key_for_database_url,
};
pub use changelog::{
    ChangelogCategory, ChangelogRelease, ChangelogSection, EMBEDDED_CHANGELOG,
    GITHUB_RELEASES_URL, embedded_changelog_releases, parse_changelog,
};
#[cfg(feature = "native")]
pub use config::{
    ConfigSource, TeabloomConfig, UpdatePreferences, WorkspaceKind, WorkspaceProfile,
    display_database_target, redact_database_url, sanitize_database_error, validate_postgres_url,
};
pub use error::{CoreError, Result};
pub use filter::{
    FilterRuleStatus, allowed_filter_ops, check_filter_rule_status, count_active_filter_rules,
    default_filter_op, evaluate_filter_group, evaluate_filter_rule, has_formula_filter_rule,
    is_cell_empty,
};
pub use formula::{
    DEFAULT_BATCH_TIMEOUT_MS, DEFAULT_CELL_TIMEOUT_MS, EvaluateFilterFormulaResult,
    FilterFormulaErrorSample, FormulaAutocompleteContext, FormulaClock, FormulaColPlan,
    FormulaCompletionItem, FormulaCompletionKind, FormulaDeps, FormulaEngine,
    FormulaHelperCategory, FormulaHelperSpec, FormulaPlan, MAX_DESCENDANT_DEPTH,
    MAX_DESCENDANTS_PER_ROW, MAX_FILTER_FORMULA_LEN, MAX_TRIGGER_EVALS_PER_WRITE, RefTableIndex, TRIGGER_FORMULA_HELPERS,
    TriggerColPlan, TriggerColumnRefIssue, TriggerEvalOutcome, TriggerPlan, TriggerWarning,
    TriggerWarningKind, analyze_formula_deps, diagnose_trigger_column_refs,
    diagnose_trigger_column_refs_for_schema, format_formula_member_access,
    formula_autocomplete_candidates, formula_autocomplete_for_columns, is_valid_js_identifier,
    trigger_addressable_column_names, validate_default_formula_static,
    validate_trigger_formula_static,
};
pub use gantt::{
    GANTT_HEADER_HEIGHT_PX, GANTT_RESIZE_HANDLE_PX, GANTT_ROW_HEIGHT_PX, GanttBoardState,
    GanttDragMode, GanttDragOutcome, GanttHeaderGroup, GanttRow, GanttRowBar, GanttTick,
    available_gantt_color_columns, available_gantt_date_columns, bar_span_px, build_gantt_board,
    build_header_groups, build_timeline_ticks, compute_gantt_drag_outcome,
    compute_timeline_bounds, date_to_x, day_width_px, default_gantt_config, delta_px_to_days,
    parse_cell_date, timeline_total_width_px,
};
pub use ident::{
    qualified_data_table, quote_ident, validate_column_name, validate_column_name_for_type,
    validate_ident, validate_table_name,
};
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
pub use markdown::{MarkdownInline, parse_markdown_inlines, strip_markdown_preview};
pub use memory_store::InMemoryStore;
pub use model::{
    ALLOWED_URL_SCHEMES, ActorSource, AttachmentItem, AuditContext, BatchOpResult, BatchRowOp,
    BatchWriteResult, CellValue, ChildDeletePolicy, ColId, ColType, ColumnOptions, ColumnSchema,
    ColumnSortKey, ColumnUpdatePatch, ConditionalStyleRule, FilterCombinator, FilterGroup,
    FilterOp, FilterRule, FormulaError, GanttScale, GanttViewConfig, GetTreeOptions, GroupAggOp,
    GroupByConfig, KanbanViewConfig, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS_PER_CELL,
    MAX_BATCH_ROW_OPS, MAX_COLUMN_WIDTH_PX, MAX_DEFAULT_FORMULA_LEN, MAX_SORT_SPECS,
    MAX_TRIGGER_FORMULA_LEN, MIN_COLUMN_WIDTH_PX, NewColumnDef, NewTableDef, PREVIEWABLE_IMAGE_MIMES, PageLayout,
    QueryRowsOptions, RollbackResult, RowAuditEntry, RowData, RowId, RowWriteResult, SelectOption, SortDirection,
    SortSpec, StyleConditionOp, StyleTarget, TableSchema, TableSummary, TimestampFilterRange,
    ViewConfig, ViewDef, ViewType, WidgetLink, WidgetLinkKind, build_default_row_values,
    clamp_column_width, display_url_text, duplicate_view_name, is_previewable_image_mime,
    is_safe_url, is_valid_sha256_hex, normalize_sort_specs, parse_timestamp_filter_range,
    resolve_updated_column_options, sanitize_column_widths, supports_default_formula,
    supports_trigger_formula, validate_and_normalize_url, validate_attachments,
    validate_batch_ops_structure, validate_column_options,
};
#[cfg(feature = "native")]
pub use pg::PgStore;
pub use protocol::{
    API_PREFIX, ApiError, ApiErrorCode, ApiErrorDetail, EVENTS_PATH, EvaluateFilterFormulaRequest,
    EvaluateFilterFormulaResponse, HEALTH_PATH, HEADER_ACTOR_DETAIL, HEADER_ACTOR_SOURCE,
    HEADER_REQUEST_ID, HealthResponse, SseEvent, TableSnapshotResponse,
};
#[cfg(feature = "native")]
pub use realtime::spawn_change_listener;
pub use realtime::{
    COALESCE_WINDOW_MS, ChangeCoalescer, NOTIFY_CHANNEL, RawChangeNotification, RealtimeEvent,
};
pub use remote_store::{
    DEFAULT_REMOTE_TIMEOUT_MS, DEFAULT_SSE_RECONNECT_INITIAL_MS, DEFAULT_SSE_RECONNECT_MAX_MS,
    HttpMethod, HttpRequest, HttpResponse, HttpTransport, RemoteHttpStore, RemoteStoreConfig,
    SseParser, decode_http_error, normalize_base_url, parse_sse_event_data,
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
#[cfg(feature = "native")]
pub use sqlite_store::SqliteStore;
#[cfg(all(feature = "native", feature = "s3"))]
pub use storage::S3ObjectStore;
#[cfg(feature = "native")]
pub use storage::{
    AttachmentCache, InMemoryObjectStore, ObjectStore, StorageConfig, build_attachment_object_key,
    compute_sha256_hex, download_attachment_bytes, extract_image_dimensions,
    sanitize_attachment_filename, sniff_content_type, storage_cache_namespace_key,
    upload_attachment_bytes, validate_storage_endpoint, verify_sha256_hex,
};
#[cfg(not(feature = "native"))]
pub use store::ChangeTryRecvError;
pub use store::{
    AUDIT_OP_TRIGGER_WARNING, ChangeReceiver, ChangeSender, ChangeSubscriber, MaybeSendSync,
    StoreKind, WorkspaceStore, change_channel,
};
pub use templates::{
    TemplateId, TemplateLocale, TemplateRowSpec, TemplateSpec, TemplateViewSpec,
    all_template_specs, build_demo_template_snapshot, build_template_batch_ops,
    resolve_unique_table_name, template_spec,
};
pub use tree::{
    DisplayRow, GroupAggValue, GroupHeaderRow, SortOrderPlan, TableSnapshot, TreeIndex, VisibleRow,
};
#[cfg(feature = "native")]
pub use updater::{
    ALLOWED_UPDATE_HOSTS, AUTO_CHECK_INTERVAL_SECS, DEFAULT_STARTUP_CHECK_DELAY_SECS,
    DownloadProgress, MANIFEST_SCHEMA_VERSION, REPO_NAME, REPO_OWNER, ReleaseAsset, ReleaseAssets,
    ReleaseManifest, RuntimeInstallCapability, StagedUpdate, SwapScriptConfig, UpdateAvailability,
    UpdateChannel, UpdateError, UpdateErrorKind, UpdaterClient, UrlPolicy,
    cleanup_stale_update_artifacts, compute_file_sha256, current_app_version,
    default_updates_cache_dir, detect_current_install_capability, detect_install_capability,
    extract_plist_string, format_bytes, generate_swap_script, is_remote_newer,
    launch_detached_swap_helper, parse_version, resolve_app_bundle_from_exe,
    shell_single_quote, should_auto_check, validate_manifest, validate_staged_app_bundle,
    validate_update_url, verify_file_sha256,
};
pub use widgets::{
    CHART_MAX_BARS, ChartAggregation, ChartBar, ChartMetric, ChartOrientation, ChartWidgetConfig,
    WORKSPACE_WIDGETS_LAYOUT_NAME, WorkspaceWidgetsConfig, available_chart_group_columns,
    available_chart_value_columns, compute_chart_aggregation, default_chart_group_column,
    default_chart_value_column, format_compact_number,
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

    #[test]
    fn url_validation_enforces_safe_scheme_allowlist_and_normalization() {
        // Allowed schemes + normalization
        assert_eq!(
            validate_and_normalize_url("link", "https://example.com/docs?a=1#top").unwrap(),
            Some("https://example.com/docs?a=1#top".to_string())
        );
        assert_eq!(
            validate_and_normalize_url("link", "http://localhost:3000/api").unwrap(),
            Some("http://localhost:3000/api".to_string())
        );
        assert_eq!(
            validate_and_normalize_url("link", "HTTPS://Example.COM/Path").unwrap(),
            Some("https://example.com/Path".to_string())
        );
        assert_eq!(
            validate_and_normalize_url("link", "mailto:ops@example.com").unwrap(),
            Some("mailto:ops@example.com".to_string())
        );
        // Auto-prefix https:// for bare domains and host:port
        assert_eq!(
            validate_and_normalize_url("link", "example.com/docs").unwrap(),
            Some("https://example.com/docs".to_string())
        );
        assert_eq!(
            validate_and_normalize_url("link", "example.com:8080/health").unwrap(),
            Some("https://example.com:8080/health".to_string())
        );
        // Blank -> Null
        assert_eq!(validate_and_normalize_url("link", "").unwrap(), None);
        assert_eq!(validate_and_normalize_url("link", "   ").unwrap(), None);

        // Dangerous schemes & malformed URLs rejected
        for bad in [
            "javascript:alert(1)",
            "JAVASCRIPT:void(0)",
            "file:///etc/passwd",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox(1)",
            "ftp://files.example.com/a.zip",
            "tel:+1234567890",
            "https://example.com/with space",
            "https://example.com/\nline",
            "https://example.com/\0nul",
            "https://",
            "mailto:not-an-email",
            "mailto:@example.com",
            "not a url",
            "localhost",
        ] {
            assert!(
                validate_and_normalize_url("link", bad).is_err(),
                "expected `{bad}` to be rejected"
            );
            assert!(!is_safe_url(bad), "expected is_safe_url(`{bad}`) == false");
        }

        assert!(is_safe_url("https://example.com/docs"));
        assert!(is_safe_url("http://example.com/"));
        assert!(is_safe_url("mailto:user@example.com"));
        assert!(!is_safe_url("example.com/docs")); // un-normalized bare domain

        assert_eq!(display_url_text("https://example.com/"), "example.com");
        assert_eq!(
            display_url_text("https://example.com/docs"),
            "example.com/docs"
        );
        assert_eq!(display_url_text("http://example.com/a"), "example.com/a");
        assert_eq!(
            display_url_text("mailto:ops@example.com"),
            "ops@example.com"
        );

        // CellValue::parse_from_input & from_json_for_column share the same URL rules
        let url_col = ColumnSchema {
            id: 1,
            table_id: 1,
            name: "website".into(),
            display_name: "Website".into(),
            col_type: ColType::Url,
            is_formula: false,
            formula_expr: None,
            formula_version: 1,
            options: ColumnOptions::default(),
            width_px: 200.0,
            position: 0,
        };
        assert_eq!(
            CellValue::from_json_for_column(&url_col, &serde_json::json!("docs.rs/url")).unwrap(),
            CellValue::Text("https://docs.rs/url".into())
        );
        assert_eq!(
            CellValue::from_json_for_column(&url_col, &serde_json::json!("  ")).unwrap(),
            CellValue::Null
        );
        assert!(
            CellValue::from_json_for_column(&url_col, &serde_json::json!("javascript:alert(1)"))
                .is_err()
        );
    }

    #[test]
    fn system_timestamp_virtual_columns_project_protect_filter_sort_and_eval_formula() {
        use chrono::{TimeZone, Utc};
        use std::collections::BTreeMap;

        // Identifier validation allows matching reserved timestamp names only for their ColType
        assert!(validate_column_name_for_type("created_at", ColType::CreatedAt).is_ok());
        assert!(validate_column_name_for_type("updated_at", ColType::UpdatedAt).is_ok());
        assert!(validate_column_name_for_type("created_time", ColType::CreatedAt).is_ok());
        assert!(validate_column_name_for_type("created_at", ColType::Text).is_err());
        assert!(validate_column_name_for_type("created_at", ColType::UpdatedAt).is_err());
        assert!(validate_column_name_for_type("id", ColType::CreatedAt).is_err());

        let t1 = Utc.with_ymd_and_hms(2026, 12, 10, 8, 0, 0).unwrap();
        let t2 = Utc.with_ymd_and_hms(2026, 12, 12, 12, 30, 0).unwrap();
        let t3 = Utc.with_ymd_and_hms(2026, 12, 15, 18, 45, 0).unwrap();

        let schema = TableSchema {
            id: 1,
            name: "tasks".into(),
            display_name: "Tasks".into(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "title".into(),
                    display_name: "Title".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 200.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "link".into(),
                    display_name: "Link".into(),
                    col_type: ColType::Url,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 200.0,
                    position: 1,
                },
            ],
        };

        let make_row = |id: RowId, title: &str, link: Option<&str>, c: chrono::DateTime<Utc>, u: chrono::DateTime<Utc>| {
            let mut values = BTreeMap::new();
            values.insert("title".into(), CellValue::Text(title.into()));
            if let Some(l) = link {
                values.insert("link".into(), CellValue::Text(l.into()));
            }
            RowData {
                id,
                parent_id: None,
                sort_order: id as f64 * 1000.0,
                row_version: 1,
                values,
                created_at: c,
                updated_at: u,
            }
        };

        let mut snap = TableSnapshot::new(
            schema,
            vec![
                make_row(1, "Alpha", Some("https://alpha.example.com"), t1, t2),
                make_row(2, "Beta", Some("https://beta.example.com"), t3, t3),
                make_row(3, "Gamma", None, t2, t2),
            ],
        );

        // Add CreatedAt & UpdatedAt dynamically to existing table: historical rows immediately project
        let created_col = ColumnSchema {
            id: 3,
            table_id: 1,
            name: "created_at".into(),
            display_name: "Created".into(),
            col_type: ColType::CreatedAt,
            is_formula: false,
            formula_expr: None,
            formula_version: 1,
            options: ColumnOptions::default(),
            width_px: 148.0,
            position: 2,
        };
        let updated_col = ColumnSchema {
            id: 4,
            table_id: 1,
            name: "updated_at".into(),
            display_name: "Updated".into(),
            col_type: ColType::UpdatedAt,
            is_formula: false,
            formula_expr: None,
            formula_version: 1,
            options: ColumnOptions::default(),
            width_px: 148.0,
            position: 3,
        };
        snap.add_column_local(created_col.clone());
        snap.add_column_local(updated_col.clone());

        assert_eq!(
            snap.cell_value_by_name(1, "created_at"),
            &CellValue::Timestamp(t1)
        );
        assert_eq!(
            snap.cell_value_by_name(1, "updated_at"),
            &CellValue::Timestamp(t2)
        );

        // Read-only protection on explicit writes (including JSON null)
        assert!(
            CellValue::from_json_for_column(&created_col, &serde_json::json!("2026-12-16T00:00:00Z"))
                .is_err()
        );
        assert!(
            CellValue::from_json_for_column(&created_col, &serde_json::Value::Null).is_err()
        );
        assert!(
            CellValue::parse_from_input("updated_at", ColType::UpdatedAt, "2026-12-16", &ColumnOptions::default())
                .is_err()
        );

        // Type conversion protection: physical <-> system timestamp forbidden, Text <-> Url lossless
        assert!(
            snap.update_column_local(
                "created_at",
                &ColumnUpdatePatch {
                    col_type: Some(ColType::Text),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            snap.update_column_local(
                "title",
                &ColumnUpdatePatch {
                    col_type: Some(ColType::CreatedAt),
                    ..Default::default()
                }
            )
            .is_err()
        );
        // Drop & re-add preserves underlying RowData.created_at
        snap.drop_column_local("created_at").unwrap();
        snap.add_column_local(created_col.clone());
        assert_eq!(
            snap.cell_value_by_name(1, "created_at"),
            &CellValue::Timestamp(t1)
        );

        // Sorting by created_at Descending puts t3 (row 2) first, then t2 (row 3), then t1 (row 1)
        snap.set_sort(Some(SortSpec {
            column_name: "created_at".into(),
            direction: SortDirection::Descending,
        }));
        let sorted_ids: Vec<RowId> = snap.tree.visible_rows.iter().map(|v| v.row_id).collect();
        assert_eq!(sorted_ids, vec![2, 3, 1]);

        // Structured filtering on CreatedAt (Gt, Between) and Url (Contains)
        let gt_rule = FilterRule {
            column: "created_at".into(),
            op: FilterOp::Gt,
            value: Some(serde_json::json!("2026-12-12T00:00:00Z")),
            value_end: None,
        };
        assert_eq!(
            evaluate_filter_rule(&CellValue::Timestamp(t1), &created_col, &gt_rule),
            Some(false)
        );
        assert_eq!(
            evaluate_filter_rule(&CellValue::Timestamp(t3), &created_col, &gt_rule),
            Some(true)
        );

        let between_rule = FilterRule {
            column: "created_at".into(),
            op: FilterOp::Between,
            value: Some(serde_json::json!("2026-12-10T00:00:00Z")),
            value_end: Some(serde_json::json!("2026-12-13T00:00:00Z")),
        };
        assert_eq!(
            evaluate_filter_rule(&CellValue::Timestamp(t2), &created_col, &between_rule),
            Some(true)
        );
        assert_eq!(
            evaluate_filter_rule(&CellValue::Timestamp(t3), &created_col, &between_rule),
            Some(false)
        );

        let url_col = snap.schema.column_by_name("link").unwrap().clone();
        let url_contains = FilterRule {
            column: "link".into(),
            op: FilterOp::Contains,
            value: Some(serde_json::json!("beta.example")),
            value_end: None,
        };
        assert_eq!(
            evaluate_filter_rule(snap.cell_value_by_name(2, "link"), &url_col, &url_contains),
            Some(true)
        );
        assert_eq!(
            evaluate_filter_rule(snap.cell_value_by_name(1, "link"), &url_col, &url_contains),
            Some(false)
        );

        // QuickJS formula reads both Url and CreatedAt (RFC 3339 UTC string)
        #[cfg(feature = "native")]
        {
            let formula_col = ColumnSchema {
                id: 5,
                table_id: 1,
                name: "summary".into(),
                display_name: "Summary".into(),
                col_type: ColType::Formula,
                is_formula: true,
                formula_expr: Some("`${row.link || 'none'}@${row.created_at}`".into()),
                formula_version: 1,
                options: ColumnOptions::default(),
                width_px: 200.0,
                position: 4,
            };
            snap.add_column_local(formula_col);
            let engine = FormulaEngine::new();
            engine
                .evaluate_snapshot(&mut snap, &RefTableIndex::default())
                .expect("formula evaluation succeeds");
            assert_eq!(
                snap.cell_value_by_name(1, "summary"),
                &CellValue::Text("https://alpha.example.com@2026-12-10T08:00:00Z".into())
            );
        }
    }

    #[cfg(feature = "native")]
    #[tokio::test]
    async fn actor_name_audit_attribution_persists_in_row_history() {
        let store = InMemoryStore::with_sample_tables()
            .with_audit_context(AuditContext::desktop_with_actor(Some("Finley")));
        let core = CoreService::from_store(store, FormulaEngine::new());

        let mut values = serde_json::Map::new();
        values.insert("title".to_string(), serde_json::json!("Audit Check"));
        let row = core
            .create_row_json("todos", &values, None, None)
            .await
            .expect("create row with actor attribution");

        let history = core
            .list_row_history("todos", row.id, 10, 0)
            .await
            .expect("list row history");
        assert!(!history.is_empty());
        assert_eq!(history[0].actor_source, ActorSource::Desktop);
        assert_eq!(history[0].actor_detail.as_deref(), Some("Finley (desktop)"));
    }

    #[test]
    fn column_options_markdown_serde_and_validation() {
        // Backward compatibility: legacy JSON without `markdown` defaults to false.
        let legacy: ColumnOptions = serde_json::from_str("{}").unwrap();
        assert!(!legacy.markdown);

        // `markdown: false` is omitted from serialized JSON (`skip_serializing_if = "is_false"`).
        let serialized_default = serde_json::to_value(&legacy).unwrap();
        assert!(serialized_default.get("markdown").is_none());

        // `markdown: true` round-trips cleanly.
        let md_opts = ColumnOptions {
            markdown: true,
            ..Default::default()
        };
        let serialized_md = serde_json::to_value(&md_opts).unwrap();
        assert_eq!(serialized_md.get("markdown"), Some(&serde_json::json!(true)));
        let roundtrip: ColumnOptions = serde_json::from_value(serialized_md).unwrap();
        assert!(roundtrip.markdown);

        // Domain validation: only ColType::Text allows `markdown: true`.
        assert!(validate_column_options("notes", ColType::Text, &md_opts).is_ok());
        for non_text in [
            ColType::Url,
            ColType::Number,
            ColType::Integer,
            ColType::Boolean,
            ColType::Date,
            ColType::CreatedAt,
            ColType::UpdatedAt,
            ColType::SingleSelect,
            ColType::MultiSelect,
            ColType::Attachment,
            ColType::Reference,
            ColType::Formula,
        ] {
            let err = validate_column_options("col", non_text, &md_opts)
                .expect_err("non-Text markdown must fail");
            assert!(
                matches!(err, CoreError::InvalidValue { .. }),
                "expected CoreError::InvalidValue for {non_text:?}, got {err:?}"
            );
            // `markdown: false` is always allowed.
            assert!(validate_column_options("col", non_text, &legacy).is_ok());
        }

        // `resolve_updated_column_options`: converting Text -> non-Text without explicit options clears markdown.
        let cleared = resolve_updated_column_options("notes", &md_opts, ColType::Url, None).unwrap();
        assert!(!cleared.markdown);

        // Explicit `markdown: true` on non-Text fails with InvalidValue.
        let err = resolve_updated_column_options("notes", &legacy, ColType::Integer, Some(&md_opts))
            .expect_err("explicit markdown:true on Integer must fail");
        assert!(matches!(err, CoreError::InvalidValue { .. }));

        // `TableSnapshot::update_column_local` enforces the same invariants.
        let mut snap = build_sample_todos_snapshot();
        let updated = snap
            .update_column_local(
                "title",
                &ColumnUpdatePatch {
                    options: Some(md_opts.clone()),
                    ..Default::default()
                },
            )
            .expect("enable markdown on Text column");
        assert!(updated.options.markdown);

        // Converting Text (markdown: true) -> Url clears markdown automatically.
        let converted = snap
            .update_column_local(
                "title",
                &ColumnUpdatePatch {
                    col_type: Some(ColType::Url),
                    ..Default::default()
                },
            )
            .expect("convert Text to Url");
        assert_eq!(converted.col_type, ColType::Url);
        assert!(!converted.options.markdown);

        // Enabling markdown on non-Text column fails without mutating snapshot.
        let err = snap
            .update_column_local(
                "title",
                &ColumnUpdatePatch {
                    options: Some(md_opts),
                    ..Default::default()
                },
            )
            .expect_err("markdown on Url must fail");
        assert!(matches!(err, CoreError::InvalidValue { .. }));
        assert!(!snap.schema.column_by_name("title").unwrap().options.markdown);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn native_core_service_and_store_remain_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CoreService>();
        assert_send_sync::<std::sync::Arc<dyn WorkspaceStore>>();
        assert_send_sync::<InMemoryStore>();
        assert_send_sync::<RemoteHttpStore>();
    }

    #[cfg(not(feature = "native"))]
    #[test]
    fn portable_change_channel_delivers_events_and_tracks_clones() {
        let (tx, mut rx) = change_channel(2);
        let tx2 = tx.clone();

        tx.try_send(RealtimeEvent::TablesChanged).unwrap();
        tx2.try_send(RealtimeEvent::Reconnected).unwrap();
        // Capacity 2 reached
        assert!(tx.try_send(RealtimeEvent::TablesChanged).is_err());

        assert_eq!(rx.try_recv().unwrap(), RealtimeEvent::TablesChanged);
        drop(tx);
        // tx2 still alive so channel is not disconnected yet
        assert_eq!(rx.try_recv().unwrap(), RealtimeEvent::Reconnected);
        assert_eq!(rx.try_recv().unwrap_err(), ChangeTryRecvError::Empty);

        drop(tx2);
        assert_eq!(rx.try_recv().unwrap_err(), ChangeTryRecvError::Disconnected);
    }

    #[cfg(feature = "native")]
    #[test]
    fn column_options_default_formula_serde_validation_and_degradation() {
        use chrono::NaiveDate;

        // Backward compatibility: legacy JSON without `default_formula` -> None and omitted on serialize
        let legacy: ColumnOptions = serde_json::from_str("{}").unwrap();
        assert!(legacy.default_formula.is_none());
        let serialized_legacy = serde_json::to_value(&legacy).unwrap();
        assert!(serialized_legacy.get("default_formula").is_none());

        // Round-trip
        let opts = ColumnOptions {
            default_formula: Some("today()".to_string()),
            ..Default::default()
        };
        let serialized = serde_json::to_value(&opts).unwrap();
        assert_eq!(serialized.get("default_formula"), Some(&serde_json::json!("today()")));
        let rt: ColumnOptions = serde_json::from_value(serialized).unwrap();
        assert_eq!(rt.default_formula.as_deref(), Some("today()"));

        // Structural validation: mutual exclusion with default_value
        let both = ColumnOptions {
            default_value: Some(CellValue::Date(NaiveDate::from_ymd_opt(2026, 1, 1).unwrap())),
            default_formula: Some("today()".to_string()),
            ..Default::default()
        };
        assert!(validate_column_options("due", ColType::Date, &both).is_err());

        // QuickJS validation: SingleSelect must evaluate to a configured choice
        let engine = FormulaEngine::new();
        let sel_opts = ColumnOptions {
            choices: vec![SelectOption::new("Todo", None), SelectOption::new("Done", None)],
            default_formula: Some("'Unknown'".to_string()),
            ..Default::default()
        };
        assert!(
            engine
                .validate_default_formula("status", ColType::SingleSelect, &sel_opts, "'Unknown'")
                .is_err()
        );

        // Runtime safe degradation: SingleSelect choice later removed -> degrades to Null (not first choice!)
        let clock = FormulaClock::from_local_date(NaiveDate::from_ymd_opt(2026, 12, 24).unwrap());
        let schema = TableSchema {
            id: 1,
            name: "t".into(),
            display_name: "T".into(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "title".into(),
                    display_name: "Title".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 160.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "status".into(),
                    display_name: "Status".into(),
                    col_type: ColType::SingleSelect,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        choices: vec![SelectOption::new("Done", None)],
                        default_formula: Some("'DeletedChoice'".to_string()),
                        ..Default::default()
                    },
                    width_px: 140.0,
                    position: 1,
                },
            ],
        };
        // build_default_row_values omits default_formula columns (never fills UI fallback)
        let mut defaults = build_default_row_values(&schema, Some("New"));
        assert!(!defaults.contains_key("status"));
        engine.apply_configured_column_defaults(&schema, &mut defaults, &clock);
        assert!(
            !defaults.contains_key("status"),
            "degraded SingleSelect default_formula must stay Null, not fall back to first choice"
        );
    }

    #[cfg(feature = "native")]
    #[tokio::test]
    async fn core_service_default_formula_lifecycle_and_explicit_null_precedence() {
        use chrono::NaiveDate;
        use std::collections::BTreeMap;

        let store = InMemoryStore::new();
        let core = CoreService::from_store(store, FormulaEngine::new());

        let table_def = NewTableDef {
            name: "tasks".into(),
            display_name: "Tasks".into(),
            tree_enabled: true,
            primary_column_name: Some("title".into()),
            columns: vec![
                NewColumnDef {
                    name: "title".into(),
                    display_name: "Title".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 200.0,
                },
                NewColumnDef {
                    name: "due_date".into(),
                    display_name: "Due Date".into(),
                    col_type: ColType::Date,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions {
                        default_formula: Some("today()".to_string()),
                        ..Default::default()
                    },
                    width_px: 120.0,
                },
            ],
        };
        let schema = core.create_table(&table_def).await.expect("create table");
        let expected_today = FormulaClock::now().today();

        // 1. create_row_json omits due_date -> evaluated to local today()
        let mut r1_vals = serde_json::Map::new();
        r1_vals.insert("title".into(), serde_json::json!("Auto today"));
        let r1 = core
            .create_row_json("tasks", &r1_vals, None, None)
            .await
            .expect("create r1");
        assert_eq!(r1.values.get("due_date"), Some(&CellValue::Date(expected_today)));

        // 2. create_row_json with explicit null -> stays Null (not overwritten)
        let mut r2_vals = serde_json::Map::new();
        r2_vals.insert("title".into(), serde_json::json!("Explicit null"));
        r2_vals.insert("due_date".into(), serde_json::Value::Null);
        let r2 = core
            .create_row_json("tasks", &r2_vals, None, None)
            .await
            .expect("create r2");
        assert!(r2.values.get("due_date").is_none_or(CellValue::is_null));

        // 3. AC-2: manually editing r1 persists and is NOT overwritten; updating column default_formula
        // does NOT retroactively change existing rows, while new rows get the new formula.
        let manual_date = NaiveDate::from_ymd_opt(2027, 5, 15).unwrap();
        let mut edit_patch = BTreeMap::new();
        edit_patch.insert("due_date".into(), CellValue::Date(manual_date));
        let r1_edited = core
            .update_row(&schema, r1.id, &edit_patch, r1.row_version)
            .await
            .expect("manual edit r1");
        assert_eq!(r1_edited.values.get("due_date"), Some(&CellValue::Date(manual_date)));

        // Non-standard `today() + 7` is rejected by CoreService QuickJS validation
        let bad_patch = ColumnUpdatePatch {
            options: Some(ColumnOptions {
                default_formula: Some("today() + 7".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(core.update_column("tasks", "due_date", &bad_patch).await.is_err());

        let col_patch = ColumnUpdatePatch {
            options: Some(ColumnOptions {
                default_formula: Some("addDays(today(), 7)".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        core.update_column("tasks", "due_date", &col_patch)
            .await
            .expect("update default_formula to addDays(today(), 7)");

        // Existing r1 stays 2027-05-15
        let snap_after = core.load_table_snapshot("tasks").await.expect("reload");
        assert_eq!(
            snap_after.row(r1.id).unwrap().values.get("due_date"),
            Some(&CellValue::Date(manual_date))
        );

        // 4. batch_write_rows Create fills omitted key with new default_formula (addDays(today(), 7)),
        // while preserving explicit null (e.g. duplicate row with empty date).
        let expected_plus_7 = expected_today + chrono::Duration::days(7);
        let mut b_auto = serde_json::Map::new();
        b_auto.insert("title".into(), serde_json::json!("Batch auto"));
        let mut b_null = serde_json::Map::new();
        b_null.insert("title".into(), serde_json::json!("Batch explicit null"));
        b_null.insert("due_date".into(), serde_json::Value::Null);

        let batch = core
            .batch_write_rows(
                "tasks",
                &[
                    BatchRowOp::Create {
                        client_ref: Some("a".into()),
                        parent_id: None,
                        parent_ref: None,
                        sort_order: None,
                        values: b_auto,
                    },
                    BatchRowOp::Create {
                        client_ref: Some("b".into()),
                        parent_id: None,
                        parent_ref: None,
                        sort_order: None,
                        values: b_null,
                    },
                ],
                None,
            )
            .await
            .expect("batch_write_rows");
        let id_a = batch.results[0].row_id.unwrap();
        let id_b = batch.results[1].row_id.unwrap();
        let snap_final = core.load_table_snapshot("tasks").await.expect("reload final");
        assert_eq!(
            snap_final.row(id_a).unwrap().values.get("due_date"),
            Some(&CellValue::Date(expected_plus_7))
        );
        assert!(
            snap_final
                .row(id_b)
                .unwrap()
                .values
                .get("due_date")
                .is_none_or(CellValue::is_null)
        );
    }
}
