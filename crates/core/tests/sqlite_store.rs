use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, json};
use sqlx::Row;
use teabloom_core::{
    ActorSource, AuditContext, BatchRowOp, CellValue, ChildDeletePolicy, ColType, ColumnOptions,
    ColumnUpdatePatch, CoreError, CoreService, DataFileFormat, FilterCombinator, FilterGroup,
    FilterOp, FilterRule, FormulaEngine, GetTreeOptions, GroupByConfig, NewColumnDef, NewTableDef,
    PasteTargetMode, QueryRowsOptions, SortDirection, SortOrderPlan, SortSpec, SqliteStore,
    StoreKind, TeabloomConfig, ViewConfig, ViewType, WidgetLink, WidgetLinkKind, auto_map_columns,
    duplicate_view_name, parse_import_bytes, parse_tsv_clipboard, validate_and_plan_import,
    validate_and_plan_tsv_paste,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDb {
    dir: PathBuf,
    path: PathBuf,
    url: String,
}

impl TempDb {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "teabloom-sqlite-{prefix}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("workspace.db");
        let url = TeabloomConfig::sqlite_url_for_path(&path);
        Self { dir, path, url }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

async fn make_memory_core() -> CoreService {
    let store = SqliteStore::connect("sqlite::memory:")
        .await
        .expect("connect sqlite::memory:")
        .with_audit_context(AuditContext::desktop());
    CoreService::from_store(store, FormulaEngine::new())
}

#[tokio::test]
async fn sqlite_pragmas_permissions_and_reopen_persistence() {
    let tmp = TempDb::new("reopen");
    {
        let store = SqliteStore::connect(&tmp.url)
            .await
            .expect("connect sqlite file")
            .with_audit_context(AuditContext::desktop());

        // Verify PRAGMAs: WAL, busy_timeout = 5000, foreign_keys = 1.
        let journal_mode: String = sqlx::query("PRAGMA journal_mode;")
            .fetch_one(store.pool())
            .await
            .expect("pragma journal_mode")
            .get(0);
        assert_eq!(journal_mode.to_lowercase(), "wal");

        let busy_timeout: i64 = sqlx::query("PRAGMA busy_timeout;")
            .fetch_one(store.pool())
            .await
            .expect("pragma busy_timeout")
            .get(0);
        assert_eq!(busy_timeout, 5000);

        let fk: i64 = sqlx::query("PRAGMA foreign_keys;")
            .fetch_one(store.pool())
            .await
            .expect("pragma foreign_keys")
            .get(0);
        assert_eq!(fk, 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let file_mode = fs::metadata(&tmp.path)
                .expect("db file metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = fs::metadata(&tmp.dir)
                .expect("db dir metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        let core = CoreService::from_store(store, FormulaEngine::new());
        assert_eq!(core.backend_kind(), StoreKind::Sqlite);
        assert_eq!(core.connection_uri(), Some(tmp.url.as_str()));
        assert!(core.subscribe_changes().expect("subscribe_changes").is_none());

        let seeded = core.seed_sample_tables().await.expect("seed samples");
        assert_eq!(seeded, vec!["suppliers", "todos", "inventory"]);
        assert!(core.seed_sample_tables().await.expect("idempotent").is_empty());

        // Create a custom view, page layout, widget link, and an edited row.
        let custom_view = core
            .create_view(
                "todos",
                "Open Board",
                ViewType::Grid,
                &ViewConfig {
                    freeze_first_column: false,
                    ..Default::default()
                },
            )
            .await
            .expect("create_view");
        assert_eq!(custom_view.name, "Open Board");

        let page = core
            .save_page_layout("default_workspace", &json!({"version": 2, "open": true}))
            .await
            .expect("save_page_layout");
        core.replace_widget_links(
            page.id,
            &[WidgetLink {
                id: 0,
                page_id: page.id,
                source_widget_id: "tree_grid".into(),
                target_widget_id: "detail_card".into(),
                link_kind: WidgetLinkKind::DetailOfSelected,
                target_column_name: None,
            }],
        )
        .await
        .expect("replace_widget_links");

        let mut vals = Map::new();
        vals.insert("title".into(), json!("Persisted Root Task"));
        vals.insert("estimate_hours".into(), json!(4.5));
        let root = core
            .create_row_json("todos", &vals, None, Some(9999.0))
            .await
            .expect("create root");
        let mut child_vals = Map::new();
        child_vals.insert("title".into(), json!("Persisted Subtask"));
        child_vals.insert("estimate_hours".into(), json!(2.5));
        let _child = core
            .create_row_json("todos", &child_vals, Some(root.id), Some(1000.0))
            .await
            .expect("create child");
    }

    // Reopen the same `.db` file from scratch and verify full consistency including QuickJS formulas.
    let reopened_store = SqliteStore::connect(&tmp.url)
        .await
        .expect("reopen sqlite file")
        .with_audit_context(AuditContext::desktop());
    let core = CoreService::from_store(reopened_store, FormulaEngine::new());

    let tables = core.list_tables().await.expect("list_tables after reopen");
    assert_eq!(tables.len(), 3);

    let views = core.list_views("todos").await.expect("list_views");
    assert!(views.iter().any(|v| v.name == "Open Board" && !v.config.freeze_first_column));

    let layout = core
        .load_page_layout("default_workspace")
        .await
        .expect("load_page_layout")
        .expect("layout present");
    assert_eq!(layout.dock_state_json, json!({"version": 2, "open": true}));
    let links = core
        .list_widget_links(layout.id)
        .await
        .expect("list_widget_links");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].source_widget_id, "tree_grid");

    // Verify QuickJS formulas on reopened inventory (uses ref() + children() + descendants()).
    let inv_eval = core
        .query_rows_with_options(
            "inventory",
            &QueryRowsOptions {
                include_formulas: true,
                ..Default::default()
            },
        )
        .await
        .expect("query inventory with formulas");
    assert!(!inv_eval.rows.is_empty());
    assert!(inv_eval.rows.iter().any(|r| {
        r.values
            .get("stock_value")
            .and_then(|v| v.as_f64())
            .is_some_and(|v| v > 0.0)
    }));

    // Verify audit history survived restart.
    let recent = core
        .list_table_recent_audit("todos", None, 20, 0)
        .await
        .expect("list_table_recent_audit");
    assert!(recent.len() >= 2);
}

#[tokio::test]
async fn sqlite_ddl_crud_optimistic_lock_and_adjust_numeric() {
    let core = make_memory_core().await;

    let schema = core
        .create_table(&NewTableDef {
            name: "items".into(),
            display_name: "Items".into(),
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
                    name: "qty".into(),
                    display_name: "Qty".into(),
                    col_type: ColType::Integer,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 100.0,
                },
                NewColumnDef {
                    name: "created_at".into(),
                    display_name: "Created".into(),
                    col_type: ColType::CreatedAt,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 150.0,
                },
            ],
        })
        .await
        .expect("create_table");
    assert_eq!(schema.columns.len(), 3);

    let added = core
        .add_column(
            "items",
            &NewColumnDef {
                name: "website".into(),
                display_name: "Website".into(),
                col_type: ColType::Url,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 180.0,
            },
        )
        .await
        .expect("add_column");
    assert_eq!(added.col_type, ColType::Url);

    let updated_col = core
        .update_column(
            "items",
            "website",
            &ColumnUpdatePatch {
                display_name: Some("Docs Link".into()),
                width_px: Some(240.0),
                ..Default::default()
            },
        )
        .await
        .expect("update_column");
    assert_eq!(updated_col.display_name, "Docs Link");
    assert_eq!(updated_col.width_px, 240.0);

    let mut vals = Map::new();
    vals.insert("title".into(), json!("Widget A"));
    vals.insert("qty".into(), json!(10));
    vals.insert("website".into(), json!("example.com/widget"));
    let row = core
        .create_row_json("items", &vals, None, None)
        .await
        .expect("create_row");
    assert_eq!(row.row_version, 1);
    assert_eq!(
        row.get("website"),
        &CellValue::Text("https://example.com/widget".into())
    );
    assert!(matches!(row.get("created_at"), CellValue::Timestamp(_)));

    let mut patch = Map::new();
    patch.insert("title".into(), json!("Widget A+"));
    let updated = core
        .update_row_json("items", row.id, &patch, Some(1))
        .await
        .expect("update_row v1->v2");
    assert_eq!(updated.row_version, 2);

    let conflict = core
        .update_row_json("items", row.id, &patch, Some(1))
        .await
        .expect_err("stale version must fail");
    assert!(matches!(
        conflict,
        CoreError::VersionConflict {
            row_id,
            expected_version: 1,
            current_row: Some(ref cur),
        } if row_id == row.id && cur.row_version == 2
    ));

    let adjusted = core
        .adjust_numeric("items", row.id, "qty", -4.0, Some(0.0), Some(100.0))
        .await
        .expect("adjust_numeric");
    assert_eq!(adjusted.get("qty"), &CellValue::Integer(6));

    let bound_err = core
        .adjust_numeric("items", row.id, "qty", -10.0, Some(0.0), None)
        .await
        .expect_err("below min_value must fail");
    assert!(matches!(bound_err, CoreError::ConstraintViolation(_)));

    // Upsert & delete formula column.
    let fcol = core
        .upsert_formula_column("items", "double_qty", "Double Qty", "row.qty * 2", None)
        .await
        .expect("upsert_formula_column");
    assert_eq!(fcol.column.formula_version, 1);
    core.drop_column("items", "double_qty")
        .await
        .expect("drop formula column");

    core.drop_column("items", "website")
        .await
        .expect("drop_column");
    core.drop_table("items").await.expect("drop_table");
    assert!(matches!(
        core.describe_table("items").await,
        Err(CoreError::UnknownTable(_))
    ));
}

#[tokio::test]
async fn sqlite_tree_cycle_rebalance_delete_batch_import_paste_and_audit_rollback() {
    let core = make_memory_core().await;
    core.seed_sample_tables().await.expect("seed");

    let make = |title: &str| {
        let mut m = Map::new();
        m.insert("title".into(), json!(title));
        m
    };
    let a = core
        .create_row_json("todos", &make("A"), None, Some(1000.0))
        .await
        .unwrap();
    let b = core
        .create_row_json("todos", &make("B"), Some(a.id), Some(1000.0))
        .await
        .unwrap();
    let c = core
        .create_row_json("todos", &make("C"), Some(b.id), Some(1000.0))
        .await
        .unwrap();
    let d = core
        .create_row_json("todos", &make("D"), Some(a.id), Some(2000.0))
        .await
        .unwrap();

    // Cycle check.
    let cyc = core
        .move_node("todos", a.id, Some(c.id), None)
        .await
        .expect_err("cycle must be rejected");
    assert!(matches!(cyc, CoreError::CycleDetected { .. }));

    // Rebalance move.
    let plan = SortOrderPlan::Rebalance {
        updates: vec![(b.id, 1000.0)],
        new_order: 500.0,
    };
    let moved_d = core
        .move_node_with_rebalance("todos", d.id, Some(a.id), &plan)
        .await
        .expect("move_node_with_rebalance");
    assert_eq!(moved_d.sort_order, 500.0);

    // get_tree respects root_id & max_depth.
    let sub = core
        .get_tree_with_options(
            "todos",
            &GetTreeOptions {
                root_id: Some(a.id),
                max_depth: Some(1),
                include_formulas: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(sub.len(), 1);
    assert_eq!(sub[0].children.len(), 2);

    // Restrict rejects deleting parent with children.
    assert!(matches!(
        core.delete_row("todos", a.id, ChildDeletePolicy::Reject)
            .await,
        Err(CoreError::HasChildren { .. })
    ));

    // Batch write with client_ref/parent_ref + atomic rollback on failure.
    let batch_ok = core
        .batch_write_rows(
            "todos",
            &[
                BatchRowOp::Create {
                    client_ref: Some("p".into()),
                    parent_id: None,
                    parent_ref: None,
                    sort_order: None,
                    values: make("Batch Parent"),
                },
                BatchRowOp::Create {
                    client_ref: Some("ch".into()),
                    parent_id: None,
                    parent_ref: Some("p".into()),
                    sort_order: None,
                    values: make("Batch Child"),
                },
            ],
            None,
        )
        .await
        .expect("batch_write_rows ok");
    assert_eq!(batch_ok.applied_count, 2);
    let batch_parent_id = batch_ok.ref_map["p"];

    // Failing batch must roll back completely.
    let before_count = core.load_table_snapshot("todos").await.unwrap().total_rows();
    let batch_fail = core
        .batch_write_rows(
            "todos",
            &[
                BatchRowOp::Create {
                    client_ref: Some("tmp".into()),
                    parent_id: None,
                    parent_ref: None,
                    sort_order: None,
                    values: make("Should Rollback"),
                },
                BatchRowOp::Update {
                    id: Some(999_999),
                    client_ref: None,
                    expected_row_version: Some(1),
                    patch: make("Missing"),
                },
            ],
            None,
        )
        .await;
    assert!(batch_fail.is_err());
    let after_count = core.load_table_snapshot("todos").await.unwrap().total_rows();
    assert_eq!(before_count, after_count);

    // Import CSV atomically.
    let schema = core.describe_table("todos").await.unwrap();
    let csv = b"title,estimate_hours\nImported 1,3\nImported 2,5\n";
    let parsed = parse_import_bytes(csv, DataFileFormat::Csv).unwrap();
    let mapping = auto_map_columns(&schema, &parsed.headers, false);
    let import_plan = validate_and_plan_import(&schema, &parsed, &mapping)
        .plan
        .expect("valid import plan");
    let imp_res = core
        .import_rows("todos", &import_plan, DataFileFormat::Csv)
        .await
        .expect("import_rows");
    assert_eq!(imp_res.inserted_count, 2);

    // Paste TSV atomically + undo.
    let snap = core.load_table_snapshot("todos").await.unwrap();
    let tsv = parse_tsv_clipboard("Pasted A\nPasted B\n").unwrap();
    let paste_plan = validate_and_plan_tsv_paste(
        &snap,
        &["title".into()],
        &tsv,
        PasteTargetMode::AppendRows { start_col_idx: 0 },
    )
    .plan
    .expect("valid paste plan");
    let paste_res = core
        .paste_rows("todos", &paste_plan)
        .await
        .expect("paste_rows");
    assert_eq!(paste_res.inserted_rows.len(), 2);

    let undo_ids: Vec<i64> = paste_res.inserted_rows.iter().map(|r| r.id).collect();
    let undo_res = core
        .apply_paste_undo_redo("todos", &[], &undo_ids, &[], "undo_paste")
        .await
        .expect("undo paste");
    assert_eq!(undo_res.deleted_count, 2);

    // Audit history & rollback.
    let mut patch = Map::new();
    patch.insert("title".into(), json!("Batch Parent Edited"));
    let edited = core
        .update_row_json("todos", batch_parent_id, &patch, Some(1))
        .await
        .unwrap();
    assert_eq!(edited.get("title"), &CellValue::Text("Batch Parent Edited".into()));

    let history = core
        .list_row_history("todos", batch_parent_id, 10, 0)
        .await
        .unwrap();
    assert_eq!(history[0].op, "update");
    assert_eq!(history[0].actor_source, ActorSource::Desktop);

    let rb = core
        .rollback_row_to_audit(history[0].id, Some("test-rb"))
        .await
        .expect("rollback_row_to_audit");
    assert_eq!(rb.action, "restored_values");
    let restored = rb.restored_row.expect("restored row");
    assert_eq!(restored.get("title"), &CellValue::Text("Batch Parent".into()));

    // Stress table seed & idempotency.
    let stress_count = core.seed_stress_table("bench_100", 100).await.unwrap();
    assert_eq!(stress_count, 100);
    assert_eq!(core.seed_stress_table("bench_100", 100).await.unwrap(), 0);
}

#[tokio::test]
async fn sqlite_concurrent_dual_connections_do_not_deadlock_or_corrupt() {
    let tmp = TempDb::new("concurrent");

    let store_a = SqliteStore::connect(&tmp.url)
        .await
        .expect("connect store A")
        .with_audit_context(AuditContext::desktop());
    let core_a = CoreService::from_store(store_a, FormulaEngine::new());
    core_a.seed_sample_tables().await.expect("seed");

    let store_b = SqliteStore::connect(&tmp.url)
        .await
        .expect("connect store B")
        .with_audit_context(AuditContext::mcp());
    let core_b = CoreService::from_store(store_b, FormulaEngine::new());

    let task_a = tokio::spawn(async move {
        for i in 0..25 {
            let mut vals = Map::new();
            vals.insert("title".into(), json!(format!("Desktop task {i}")));
            let row = core_a
                .create_row_json("todos", &vals, None, None)
                .await
                .expect("desktop create");
            let _ = core_a.load_table_snapshot("todos").await.expect("desktop read");
            let mut patch = BTreeMap::new();
            patch.insert("estimate_hours".into(), CellValue::Number(i as f64 + 1.0));
            let schema = core_a.describe_table("todos").await.unwrap();
            let _ = core_a
                .update_row(&schema, row.id, &patch, row.row_version)
                .await
                .expect("desktop update");
        }
    });

    let task_b = tokio::spawn(async move {
        for i in 0..25 {
            let mut vals = Map::new();
            vals.insert("title".into(), json!(format!("MCP task {i}")));
            let row = core_b
                .create_row_json("todos", &vals, None, None)
                .await
                .expect("mcp create");
            let _ = core_b
                .list_row_history("todos", row.id, 10, 0)
                .await
                .expect("mcp history read");
        }
    });

    task_a.await.expect("task_a join");
    task_b.await.expect("task_b join");

    // Verify both writers' rows and audit entries are intact.
    let verify_store = SqliteStore::connect(&tmp.url).await.expect("verify connect");
    let verify_core = CoreService::from_store(verify_store, FormulaEngine::new());
    let snap = verify_core.load_table_snapshot("todos").await.unwrap();
    let desktop_rows = snap
        .rows
        .values()
        .filter(|r| matches!(r.get("title"), CellValue::Text(s) if s.starts_with("Desktop task ")))
        .count();
    let mcp_rows = snap
        .rows
        .values()
        .filter(|r| matches!(r.get("title"), CellValue::Text(s) if s.starts_with("MCP task ")))
        .count();
    assert_eq!(desktop_rows, 25);
    assert_eq!(mcp_rows, 25);

    let mcp_audit = verify_core
        .list_table_recent_audit("todos", Some(ActorSource::Mcp), 100, 0)
        .await
        .unwrap();
    assert_eq!(mcp_audit.len(), 25);
}

#[tokio::test]
async fn sqlite_view_lock_persists_across_reconnect_and_guards_mutations() {
    let tmp = TempDb::new("view_lock");
    let view_id = {
        let store = SqliteStore::connect(&tmp.url).await.expect("connect");
        let core = CoreService::from_store(store, FormulaEngine::new());
        core.seed_sample_tables().await.expect("seed");
        let cfg = ViewConfig {
            locked: true,
            freeze_first_column: false,
            ..Default::default()
        };
        let v = core
            .create_view("todos", "Pinned Sprint", ViewType::Grid, &cfg)
            .await
            .expect("create locked view");
        assert!(v.config.locked);
        v.id
    };

    // Reconnect and verify `locked` persisted across restart.
    let store2 = SqliteStore::connect(&tmp.url).await.expect("reconnect");
    let core2 = CoreService::from_store(store2, FormulaEngine::new());
    let loaded = core2.get_view(view_id).await.expect("get view");
    assert!(loaded.config.locked);
    assert!(!loaded.config.freeze_first_column);

    assert!(matches!(
        core2.delete_view(view_id).await,
        Err(CoreError::ConstraintViolation(_))
    ));
    assert!(matches!(
        core2.update_view(view_id, Some("Nope"), None, None).await,
        Err(CoreError::ConstraintViolation(_))
    ));

    let mut unlock_cfg = loaded.config.clone();
    unlock_cfg.locked = false;
    let unlocked = core2
        .update_view(view_id, Some("Editable Sprint"), None, Some(&unlock_cfg))
        .await
        .expect("unlock view");
    assert!(!unlocked.config.locked);
    assert_eq!(unlocked.name, "Editable Sprint");

    core2.delete_view(view_id).await.expect("delete unlocked");
}

#[tokio::test]
async fn sqlite_duplicate_view_persists_full_config_and_unlocks_across_reconnect() {
    let tmp = TempDb::new("duplicate_view");
    let (source_id, copy_id) = {
        let store = SqliteStore::connect(&tmp.url).await.expect("connect");
        let core = CoreService::from_store(store, FormulaEngine::new());
        core.seed_sample_tables().await.expect("seed");

        let mut column_widths = std::collections::BTreeMap::new();
        column_widths.insert("title".to_string(), 260.0);
        let mut extra = std::collections::BTreeMap::new();
        extra.insert("future_flag".to_string(), serde_json::json!(true));

        let mut cfg = ViewConfig {
            filter_query: "q4".into(),
            hidden_columns: vec!["notes".into()],
            show_row_numbers: false,
            freeze_first_column: false,
            column_widths,
            filters: Some(FilterGroup {
                combinator: FilterCombinator::And,
                rules: vec![FilterRule {
                    column: "status".into(),
                    op: FilterOp::Eq,
                    value: Some(serde_json::json!("Todo")),
                    value_end: None,
                }],
            }),
            group_by: Some(GroupByConfig {
                column: "status".into(),
                aggregations: std::collections::BTreeMap::new(),
            }),
            locked: true,
            extra,
            ..Default::default()
        };
        cfg.set_sorts(vec![SortSpec {
            column_name: "title".into(),
            direction: SortDirection::Ascending,
        }]);

        let source = core
            .create_view("todos", "Q4 规划", ViewType::TreeGrid, &cfg)
            .await
            .expect("create source view");
        let existing: Vec<String> = core
            .list_views("todos")
            .await
            .expect("list views")
            .into_iter()
            .map(|v| v.name)
            .collect();
        let copy_name = duplicate_view_name(&source.name, "副本", &existing);
        assert_eq!(copy_name, "Q4 规划 副本");

        let copy = core
            .create_view(
                "todos",
                &copy_name,
                source.view_type,
                &source.config.cloned_for_duplicate(),
            )
            .await
            .expect("create copy view");
        (source.id, copy.id)
    };

    let store2 = SqliteStore::connect(&tmp.url).await.expect("reconnect");
    let core2 = CoreService::from_store(store2, FormulaEngine::new());
    let source = core2.get_view(source_id).await.expect("get source");
    let copy = core2.get_view(copy_id).await.expect("get copy");

    assert!(source.config.locked);
    assert!(!copy.config.locked);
    assert_eq!(copy.name, "Q4 规划 副本");
    assert_eq!(copy.view_type, ViewType::TreeGrid);
    assert_eq!(copy.config.filter_query, "q4");
    assert_eq!(copy.config.sorts, source.config.sorts);
    assert_eq!(copy.config.filters, source.config.filters);
    assert_eq!(copy.config.group_by, source.config.group_by);
    assert_eq!(copy.config.hidden_columns, source.config.hidden_columns);
    assert_eq!(copy.config.column_widths, source.config.column_widths);
    assert!(!copy.config.show_row_numbers);
    assert!(!copy.config.freeze_first_column);
    assert_eq!(copy.config.extra, source.config.extra);
}

#[tokio::test]
async fn sqlite_store_markdown_column_option_persists_across_reconnect() {
    let tmp = TempDb::new("markdown_col_opts");
    {
        let store = SqliteStore::connect(&tmp.url).await.expect("connect");
        let core = CoreService::from_store(store, FormulaEngine::new());
        core.seed_sample_tables().await.expect("seed");

        // Add markdown-enabled Text column.
        let added = core
            .add_column(
                "todos",
                &NewColumnDef {
                    name: "spec_md".into(),
                    display_name: "Spec".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions {
                        markdown: true,
                        ..Default::default()
                    },
                    width_px: 280.0,
                },
            )
            .await
            .expect("add markdown text column");
        assert!(added.options.markdown);

        // Non-Text column with markdown:true is rejected.
        let bad = core
            .add_column(
                "todos",
                &NewColumnDef {
                    name: "bad_date".into(),
                    display_name: "Bad Date".into(),
                    col_type: ColType::Date,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions {
                        markdown: true,
                        ..Default::default()
                    },
                    width_px: 140.0,
                },
            )
            .await
            .expect_err("date column with markdown:true must fail");
        assert!(matches!(bad, CoreError::InvalidValue { .. }));

        // Also enable markdown on an existing Text column (`title`) via update_column.
        let existing_title = core
            .describe_table("todos")
            .await
            .expect("describe")
            .column_by_name("title")
            .unwrap()
            .clone();
        let mut opts = existing_title.options;
        opts.markdown = true;
        let updated = core
            .update_column(
                "todos",
                "title",
                &ColumnUpdatePatch {
                    options: Some(opts),
                    ..Default::default()
                },
            )
            .await
            .expect("enable markdown on title");
        assert!(updated.options.markdown);
    }

    // Reconnect and verify persistence + auto-clear on type conversion.
    {
        let store2 = SqliteStore::connect(&tmp.url).await.expect("reconnect");
        let core2 = CoreService::from_store(store2, FormulaEngine::new());
        let schema = core2.describe_table("todos").await.expect("describe after reconnect");
        assert!(schema.column_by_name("spec_md").unwrap().options.markdown);
        assert!(schema.column_by_name("title").unwrap().options.markdown);

        // Convert `spec_md` from Text -> Url; markdown must auto-clear to false and persist.
        let converted = core2
            .update_column(
                "todos",
                "spec_md",
                &ColumnUpdatePatch {
                    col_type: Some(ColType::Url),
                    ..Default::default()
                },
            )
            .await
            .expect("convert spec_md to url");
        assert_eq!(converted.col_type, ColType::Url);
        assert!(!converted.options.markdown);
    }

    let store3 = SqliteStore::connect(&tmp.url).await.expect("reconnect 3");
    let core3 = CoreService::from_store(store3, FormulaEngine::new());
    let schema3 = core3.describe_table("todos").await.expect("describe 3");
    let spec_col = schema3.column_by_name("spec_md").unwrap();
    assert_eq!(spec_col.col_type, ColType::Url);
    assert!(!spec_col.options.markdown);
    assert!(schema3.column_by_name("title").unwrap().options.markdown);
}
