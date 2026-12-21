use std::collections::BTreeMap;

use serde_json::{Map, json};
use teabloom_core::{
    ActorSource, AuditContext, BatchRowOp, CellValue, ChildDeletePolicy, ColType, ColumnOptions,
    ColumnUpdatePatch, CoreError, CoreService, DataFileFormat, FilterCombinator, FilterGroup,
    FilterOp, FilterRule, FormulaEngine, GanttScale, GanttViewConfig, GetTreeOptions, GroupAggOp,
    GroupByConfig, InMemoryStore, KanbanViewConfig, NewColumnDef, NewTableDef, PasteTargetMode,
    QueryRowsOptions, SortDirection, SortOrderPlan, SortSpec, StoreKind, ViewConfig, ViewType,
    WidgetLink, WidgetLinkKind, auto_map_columns, duplicate_view_name, parse_import_bytes,
    parse_tsv_clipboard, validate_and_plan_import, validate_and_plan_tsv_paste,
};

fn make_core() -> CoreService {
    let store = InMemoryStore::new().with_audit_context(AuditContext::desktop());
    CoreService::from_store(store, FormulaEngine::new())
}

#[tokio::test]
async fn in_memory_store_metadata_subscription_and_seeding() {
    let core = make_core();
    assert_eq!(core.backend_kind(), StoreKind::InMemory);
    assert_eq!(core.connection_uri(), None);
    assert!(core.subscribe_changes().expect("subscribe_changes").is_none());

    let seeded = core.seed_sample_tables().await.expect("seed samples");
    assert_eq!(seeded, vec!["suppliers", "todos", "inventory"]);

    // Second seed is idempotent.
    let again = core.seed_sample_tables().await.expect("seed idempotent");
    assert!(again.is_empty());

    let tables = core.list_tables().await.expect("list_tables");
    assert_eq!(tables.len(), 3);
    assert!(tables.iter().all(|t| t.row_count > 0));

    // Stress table seed & idempotency.
    let stress_count = core
        .seed_stress_table("bench_200", 200)
        .await
        .expect("seed stress");
    assert_eq!(stress_count, 200);
    assert_eq!(
        core.seed_stress_table("bench_200", 200)
            .await
            .expect("stress idempotent"),
        0
    );
}

#[tokio::test]
async fn in_memory_ddl_crud_optimistic_lock_and_adjust_numeric() {
    let core = make_core();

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
            ],
        })
        .await
        .expect("create_table");
    assert_eq!(schema.columns.len(), 2);

    // Add column & update metadata/type.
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

    // Update table metadata partially.
    let meta = core
        .update_table_meta_partial("items", Some("Warehouse Items"), None)
        .await
        .expect("update_table_meta_partial");
    assert_eq!(meta.display_name, "Warehouse Items");
    assert!(meta.tree_enabled);

    // Create row & test optimistic lock.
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

    let mut patch = Map::new();
    patch.insert("title".into(), json!("Widget A+"));
    let updated = core
        .update_row_json("items", row.id, &patch, Some(1))
        .await
        .expect("update_row v1->v2");
    assert_eq!(updated.row_version, 2);

    // Stale version fails with VersionConflict carrying latest row.
    let conflict = core
        .update_row_json("items", row.id, &patch, Some(1))
        .await
        .expect_err("stale version must fail");
    match conflict {
        CoreError::VersionConflict {
            row_id,
            expected_version,
            current_row,
        } => {
            assert_eq!(row_id, row.id);
            assert_eq!(expected_version, 1);
            assert_eq!(current_row.expect("current_row").row_version, 2);
        }
        other => panic!("expected VersionConflict, got {other:?}"),
    }

    // adjust_numeric within bounds & violating min bound.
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

    // Drop column & table.
    core.drop_column("items", "website")
        .await
        .expect("drop_column");
    assert!(
        core.describe_table("items")
            .await
            .unwrap()
            .column_by_name("website")
            .is_none()
    );
    core.drop_table("items").await.expect("drop_table");
    assert!(matches!(
        core.describe_table("items").await,
        Err(CoreError::UnknownTable(_))
    ));
}

#[tokio::test]
async fn in_memory_tree_cycle_rebalance_delete_policies_and_restore() {
    let core = make_core();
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

    // Cycle check: cannot move A under its descendant C or itself.
    let cyc = core
        .move_node("todos", a.id, Some(c.id), None)
        .await
        .expect_err("cycle must be rejected");
    assert!(matches!(cyc, CoreError::CycleDetected { .. }));

    // Move with sibling rebalance.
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
                columns: None,
                omit_nulls: false,
            },
        )
        .await
        .expect("get_tree");
    assert_eq!(sub.len(), 1);
    assert_eq!(sub[0].children.len(), 2);
    assert_eq!(sub[0].children[0].id, d.id);
    assert!(sub[0].children[1].children.is_empty(), "max_depth=1 cuts C");

    // Delete Reject fails when row has children.
    let reject_err = core
        .delete_row("todos", b.id, ChildDeletePolicy::Reject)
        .await
        .expect_err("reject with children");
    assert!(matches!(
        reject_err,
        CoreError::HasChildren { child_count: 1, .. }
    ));

    // Delete Reparent promotes C to A.
    let deleted = core
        .delete_row("todos", b.id, ChildDeletePolicy::Reparent)
        .await
        .expect("reparent delete");
    assert_eq!(deleted, 1);
    let schema = core.describe_table("todos").await.unwrap();
    let c_after = core.fetch_row_by_id(&schema, c.id).await.unwrap().unwrap();
    assert_eq!(c_after.parent_id, Some(a.id));

    // Restore B & reparent C back under B.
    let restored = core
        .restore_rows(
            "todos",
            std::slice::from_ref(&b),
            &[(c.id, Some(b.id), Some(a.id))],
        )
        .await
        .expect("restore_rows");
    assert_eq!(restored.len(), 1);
    let c_restored = core.fetch_row_by_id(&schema, c.id).await.unwrap().unwrap();
    assert_eq!(c_restored.parent_id, Some(b.id));

    // Delete Cascade removes A, B, C, D together.
    let cascade = core
        .delete_row("todos", a.id, ChildDeletePolicy::Cascade)
        .await
        .expect("cascade delete");
    assert_eq!(cascade, 4);
    assert!(core.fetch_row_by_id(&schema, c.id).await.unwrap().is_none());
}

#[tokio::test]
async fn in_memory_formulas_ref_descendants_views_and_layouts() {
    let core = make_core();
    core.seed_sample_tables().await.expect("seed");

    // Evaluated snapshot computes cross-table `ref()` formula on `inventory` and tree rollup on `todos`.
    let (inv, _, _) = core
        .load_evaluated_snapshot("inventory")
        .await
        .expect("load inventory");
    assert!(inv.total_rows() > 0);

    // Upsert custom `descendants` formula on `todos`.
    let upserted = core
        .upsert_formula_column(
            "todos",
            "desc_count",
            "Descendants",
            "descendants.length",
            None,
        )
        .await
        .expect("upsert descendants formula");
    assert!(upserted.column.is_formula);

    // Cyclic formula rejected.
    let cyc = core
        .upsert_formula_column("todos", "self_loop", "Loop", "row.self_loop + 1", None)
        .await
        .expect_err("cycle rejected");
    assert!(matches!(cyc, CoreError::FormulaCycle(_)));

    // Views CRUD + extra key preservation + last-view delete protection.
    let initial_views = core.list_views("todos").await.expect("list_views");
    assert_eq!(initial_views.len(), 1);
    assert!(
        core.delete_view(initial_views[0].id).await.is_err(),
        "cannot delete last view"
    );

    let mut cfg = ViewConfig::default();
    cfg.extra
        .insert("custom_ns".into(), json!({ "flag": true }));
    let kanban = core
        .create_view("todos", "Board", ViewType::Kanban, &cfg)
        .await
        .expect("create_view");

    // Updating with a config that omits `custom_ns` preserves unknown extra keys.
    let updated = core
        .update_view(kanban.id, Some("Sprint Board"), None, Some(&ViewConfig::default()))
        .await
        .expect("update_view");
    assert_eq!(updated.name, "Sprint Board");
    assert_eq!(
        updated.config.extra.get("custom_ns"),
        Some(&json!({ "flag": true }))
    );

    let queried = core
        .query_rows_with_options(
            "todos",
            &QueryRowsOptions {
                limit: 50,
                include_formulas: true,
                view_id: Some(updated.id),
                ..Default::default()
            },
        )
        .await
        .expect("query_rows with view_id");
    assert!(queried.total_matched > 0);
    assert!(
        queried.rows[0].values.contains_key("desc_count"),
        "formula column evaluated in query_rows"
    );

    core.delete_view(updated.id).await.expect("delete_view");

    // Page layouts & widget links round-trip.
    let p1 = core
        .save_page_layout("default_workspace", &json!({"v": 1}))
        .await
        .expect("save layout v1");
    let p2 = core
        .save_page_layout("default_workspace", &json!({"v": 2}))
        .await
        .expect("save layout v2");
    assert_eq!(p1.id, p2.id);
    assert_eq!(
        core.load_page_layout("default_workspace")
            .await
            .unwrap()
            .unwrap()
            .dock_state_json,
        json!({"v": 2})
    );

    let links = vec![WidgetLink {
        id: 0,
        page_id: p2.id,
        source_widget_id: "grid".into(),
        target_widget_id: "detail".into(),
        link_kind: WidgetLinkKind::DetailOfSelected,
        target_column_name: None,
    }];
    let saved_links = core
        .replace_widget_links(p2.id, &links)
        .await
        .expect("replace links");
    assert_eq!(saved_links.len(), 1);
    assert_eq!(core.list_widget_links(p2.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn in_memory_atomic_batch_import_and_paste_rollback() {
    let core = make_core();
    let schema = core
        .create_table(&NewTableDef {
            name: "orders".into(),
            display_name: "Orders".into(),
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
            ],
        })
        .await
        .expect("create orders");

    // 1. Batch atomic rollback: op #0 creates a row, op #1 fails on non-existent parent -> 0 rows committed.
    let failing_ops = vec![
        BatchRowOp::Create {
            client_ref: Some("r1".into()),
            parent_id: None,
            parent_ref: None,
            sort_order: None,
            values: serde_json::from_value(json!({"title": "Will Rollback", "qty": 5})).unwrap(),
        },
        BatchRowOp::Update {
            id: Some(999_999),
            client_ref: None,
            expected_row_version: Some(1),
            patch: serde_json::from_value(json!({"title": "Missing"})).unwrap(),
        },
    ];
    assert!(
        core.batch_write_rows("orders", &failing_ops, None)
            .await
            .is_err()
    );
    assert_eq!(
        core.load_table_snapshot("orders")
            .await
            .unwrap()
            .total_rows(),
        0,
        "failed batch_write_rows must roll back all earlier ops"
    );

    // 2. Successful batch creating parent -> child tree via client_ref / parent_ref.
    let ok_ops = vec![
        BatchRowOp::Create {
            client_ref: Some("p".into()),
            parent_id: None,
            parent_ref: None,
            sort_order: None,
            values: serde_json::from_value(json!({"title": "Parent", "qty": 10})).unwrap(),
        },
        BatchRowOp::Create {
            client_ref: Some("c".into()),
            parent_id: None,
            parent_ref: Some("p".into()),
            sort_order: None,
            values: serde_json::from_value(json!({"title": "Child", "qty": 3})).unwrap(),
        },
    ];
    let batch_res = core
        .batch_write_rows("orders", &ok_ops, None)
        .await
        .expect("batch_write_rows");
    assert_eq!(batch_res.applied_count, 2);
    let parent_id = batch_res.ref_map["p"];
    let child_id = batch_res.ref_map["c"];
    assert_eq!(
        core.fetch_row_by_id(&schema, child_id)
            .await
            .unwrap()
            .unwrap()
            .parent_id,
        Some(parent_id)
    );

    // 3. CSV Import with hierarchy + atomic delete/restore undo.
    let csv = b"id,parent_id,title,qty\n10,,ImpRoot,1\n11,10,ImpChild,2\n";
    let parsed = parse_import_bytes(csv, DataFileFormat::Csv).expect("parse csv");
    let mapping = auto_map_columns(&schema, &parsed.headers, true);
    let import_plan = validate_and_plan_import(&schema, &parsed, &mapping)
        .plan
        .expect("valid import plan");
    let imported = core
        .import_rows("orders", &import_plan, DataFileFormat::Csv)
        .await
        .expect("import_rows");
    assert_eq!(imported.inserted_count, 2);
    assert_eq!(
        imported.inserted_rows[1].parent_id,
        Some(imported.inserted_rows[0].id)
    );

    // 4. TSV Paste overwrite + append + version-conflict atomic rollback + undo/redo.
    let snap = core.load_table_snapshot("orders").await.unwrap();
    let visible_cols = vec!["title".to_string(), "qty".to_string()];
    let tsv = "Updated Parent\t99\nUpdated Child\t88\n";
    let grid = parse_tsv_clipboard(tsv).expect("parse tsv");
    let paste_plan = validate_and_plan_tsv_paste(
        &snap,
        &visible_cols,
        &grid,
        PasteTargetMode::OverwriteFromAnchor {
            anchor_row_ix: 0,
            start_col_idx: 0,
        },
    )
    .plan
    .expect("valid paste plan");

    // Mutate second target row concurrently to force a version conflict on update #2;
    // update #1 must roll back atomically!
    let mut bump = Map::new();
    bump.insert("qty".into(), json!(777));
    core.update_row_json("orders", child_id, &bump, Some(1))
        .await
        .expect("concurrent bump");

    let conflict = core
        .paste_rows("orders", &paste_plan)
        .await
        .expect_err("paste version conflict must roll back");
    assert!(matches!(conflict, CoreError::VersionConflict { .. }));
    assert_eq!(
        core.fetch_row_by_id(&schema, parent_id)
            .await
            .unwrap()
            .unwrap()
            .get("title"),
        &CellValue::Text("Parent".into()),
        "paste rollback must preserve first row untouched"
    );

    // Fresh snapshot paste succeeds and undo/redo works atomically.
    let fresh_snap = core.load_table_snapshot("orders").await.unwrap();
    let fresh_grid = parse_tsv_clipboard("Pasted Row\t42\n").expect("parse");
    let append_plan = validate_and_plan_tsv_paste(
        &fresh_snap,
        &visible_cols,
        &fresh_grid,
        PasteTargetMode::AppendRows { start_col_idx: 0 },
    )
    .plan
    .expect("append plan");
    let pasted = core
        .paste_rows("orders", &append_plan)
        .await
        .expect("paste_rows");
    assert_eq!(pasted.inserted_rows.len(), 1);
    let pasted_id = pasted.inserted_rows[0].id;

    let undone = core
        .apply_paste_undo_redo("orders", &[], &[pasted_id], &[], "undo_paste")
        .await
        .expect("undo paste");
    assert_eq!(undone.deleted_count, 1);
    assert!(
        core.fetch_row_by_id(&schema, pasted_id)
            .await
            .unwrap()
            .is_none()
    );

    let redone = core
        .apply_paste_undo_redo("orders", &[], &[], &pasted.inserted_rows, "redo_paste")
        .await
        .expect("redo paste");
    assert_eq!(redone.restored_rows.len(), 1);
    assert!(
        core.fetch_row_by_id(&schema, pasted_id)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn in_memory_audit_history_and_schema_drift_safe_rollback() {
    let core = make_core();
    let schema = core
        .create_table(&NewTableDef {
            name: "notes".into(),
            display_name: "Notes".into(),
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
                    name: "legacy".into(),
                    display_name: "Legacy".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                },
            ],
        })
        .await
        .expect("create notes");

    let mut vals = Map::new();
    vals.insert("title".into(), json!("Initial"));
    vals.insert("legacy".into(), json!("old-col"));
    let row = core
        .create_row_json("notes", &vals, None, None)
        .await
        .expect("create");

    let mut patch = BTreeMap::new();
    patch.insert("title".into(), CellValue::Text("Edited".into()));
    let edited = core
        .update_row(&schema, row.id, &patch, row.row_version)
        .await
        .expect("update");
    assert_eq!(edited.row_version, 2);

    let history = core
        .list_row_history("notes", row.id, 10, 0)
        .await
        .expect("list_row_history");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].op, "update");
    assert_eq!(history[0].actor_source, ActorSource::Desktop);
    assert_eq!(history[1].op, "insert");

    let recent = core
        .list_table_recent_audit("notes", Some(ActorSource::Desktop), 10, 0)
        .await
        .expect("recent audit");
    assert_eq!(recent.len(), 2);

    // Drop `legacy` column before rolling back the update -> schema-drift safe!
    core.drop_column("notes", "legacy")
        .await
        .expect("drop legacy");
    let rb = core
        .rollback_row_to_audit(history[0].id, Some("test-rb"))
        .await
        .expect("rollback update");
    assert_eq!(rb.action, "restored_values");
    assert_eq!(rb.skipped_columns, vec!["legacy"]);
    assert_eq!(
        rb.restored_row.expect("restored").get("title"),
        &CellValue::Text("Initial".into())
    );

    // Rollback the original insert -> deletes the row.
    let rb_ins = core
        .rollback_row_to_audit(history[1].id, Some("revert-insert"))
        .await
        .expect("rollback insert");
    assert_eq!(rb_ins.action, "deleted_inserted_row");
    assert_eq!(rb_ins.deleted_row_id, Some(row.id));
}

#[tokio::test]
async fn single_select_choice_order_persists_and_drives_query_rows_sort() {
    use teabloom_core::{SelectOption, SortDirection, SortSpec};

    let core = make_core();
    let table = NewTableDef {
        name: "backlog".into(),
        display_name: "Backlog".into(),
        tree_enabled: false,
        primary_column_name: Some("title".into()),
        columns: vec![
            NewColumnDef {
                name: "title".into(),
                display_name: "Title".into(),
                col_type: ColType::Text,
                width_px: 200.0,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
            },
            NewColumnDef {
                name: "priority".into(),
                display_name: "Priority".into(),
                col_type: ColType::SingleSelect,
                width_px: 120.0,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("High", Some("red")),
                        SelectOption::new("Medium", Some("amber")),
                        SelectOption::new("Low", Some("blue")),
                    ],
                    ..Default::default()
                },
            },
        ],
    };
    core.create_table(&table).await.expect("create backlog");

    for (title, prio) in [
        ("ItemLow", Some("Low")),
        ("ItemNull", None),
        ("ItemHigh", Some("High")),
        ("ItemMed", Some("Medium")),
    ] {
        let mut vals = Map::new();
        vals.insert("title".into(), json!(title));
        if let Some(p) = prio {
            vals.insert("priority".into(), json!(p));
        }
        core.create_row_json("backlog", &vals, None, None)
            .await
            .expect("create row");
    }

    // Query via CoreService::query_rows_with_options (MCP query_rows path): Asc = High -> Medium -> Low -> Null
    let res_asc = core
        .query_rows_with_options(
            "backlog",
            &QueryRowsOptions {
                sorts: Some(vec![SortSpec {
                    column_name: "priority".into(),
                    direction: SortDirection::Ascending,
                }]),
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .expect("query asc");
    let titles_asc: Vec<&str> = res_asc
        .rows
        .iter()
        .map(|r| r.values.get("title").and_then(|v| v.as_str()).unwrap())
        .collect();
    assert_eq!(
        titles_asc,
        vec!["ItemHigh", "ItemMed", "ItemLow", "ItemNull"]
    );

    // Persist reordered choices via CoreService::update_column: ["Low", "High", "Medium"]
    core.update_column(
        "backlog",
        "priority",
        &ColumnUpdatePatch {
            display_name: None,
            col_type: None,
            options: Some(ColumnOptions {
                choices: vec![
                    SelectOption::new("Low", Some("blue")),
                    SelectOption::new("High", Some("red")),
                    SelectOption::new("Medium", Some("amber")),
                ],
                ..Default::default()
            }),
            width_px: None,
        },
    )
    .await
    .expect("update_column");

    // Re-query immediately reflects persisted order: Low -> High -> Medium -> Null
    let res_reordered = core
        .query_rows_with_options(
            "backlog",
            &QueryRowsOptions {
                sorts: Some(vec![SortSpec {
                    column_name: "priority".into(),
                    direction: SortDirection::Ascending,
                }]),
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .expect("query reordered");
    let titles_reordered: Vec<&str> = res_reordered
        .rows
        .iter()
        .map(|r| r.values.get("title").and_then(|v| v.as_str()).unwrap())
        .collect();
    assert_eq!(
        titles_reordered,
        vec!["ItemLow", "ItemHigh", "ItemMed", "ItemNull"]
    );
}

#[tokio::test]
async fn in_memory_view_lock_enforces_update_and_delete_protection() {
    let core = make_core();
    core.seed_sample_tables().await.expect("seed samples");
    let views = core.list_views("todos").await.expect("list views");
    let default_view = &views[0];
    assert!(!default_view.config.locked);

    // Create a second view with locked = true.
    let locked_cfg = ViewConfig {
        locked: true,
        filter_query: "sprint".into(),
        ..Default::default()
    };
    let created = core
        .create_view("todos", "Locked View", ViewType::Grid, &locked_cfg)
        .await
        .expect("create locked view");
    assert!(created.config.locked);

    // Deleting a locked view is rejected with CoreError::ConstraintViolation.
    let del_err = core
        .delete_view(created.id)
        .await
        .expect_err("locked view delete must fail");
    assert!(matches!(del_err, CoreError::ConstraintViolation(_)));

    // Updating name / view_type / config without unlocking is rejected.
    let rename_err = core
        .update_view(created.id, Some("Renamed"), None, None)
        .await
        .expect_err("locked rename must fail");
    assert!(matches!(rename_err, CoreError::ConstraintViolation(_)));

    let type_err = core
        .update_view(created.id, None, Some(ViewType::TreeGrid), None)
        .await
        .expect_err("locked type switch must fail");
    assert!(matches!(type_err, CoreError::ConstraintViolation(_)));

    let mut still_locked = created.config.clone();
    still_locked.filter_query = "changed".into();
    let cfg_err = core
        .update_view(created.id, None, None, Some(&still_locked))
        .await
        .expect_err("locked config update must fail");
    assert!(matches!(cfg_err, CoreError::ConstraintViolation(_)));

    // Unlocking (locked = false) allows applying other changes in the same call.
    let mut unlocked = created.config.clone();
    unlocked.locked = false;
    unlocked.filter_query = "unlocked-query".into();
    let updated = core
        .update_view(created.id, Some("Unlocked View"), Some(ViewType::TreeGrid), Some(&unlocked))
        .await
        .expect("unlock + update must succeed");
    assert!(!updated.config.locked);
    assert_eq!(updated.name, "Unlocked View");
    assert_eq!(updated.view_type, ViewType::TreeGrid);
    assert_eq!(updated.config.filter_query, "unlocked-query");

    // Once unlocked, deleting succeeds.
    core.delete_view(created.id)
        .await
        .expect("delete unlocked view must succeed");
}

#[tokio::test]
async fn in_memory_duplicate_view_preserves_full_config_and_unlocks_copy() {
    let core = make_core();
    core.seed_sample_tables().await.expect("seed samples");

    let mut column_widths = std::collections::BTreeMap::new();
    column_widths.insert("title".to_string(), 280.0);
    let mut aggregations = std::collections::BTreeMap::new();
    aggregations.insert("est_hours".to_string(), GroupAggOp::Sum);
    let mut extra = std::collections::BTreeMap::new();
    extra.insert("custom_ext".to_string(), serde_json::json!({ "v": 42 }));

    let mut source_cfg = ViewConfig {
        filter_query: "backend".into(),
        hidden_columns: vec!["notes".into()],
        column_order: vec!["title".into(), "status".into()],
        show_row_numbers: false,
        freeze_first_column: false,
        column_widths,
        kanban: Some(KanbanViewConfig {
            group_by_column: "status".into(),
            card_columns: vec!["priority".into()],
            hide_empty_lanes: true,
        }),
        gantt: Some(GanttViewConfig {
            start_date_col: "due_date".into(),
            end_date_col: None,
            color_by_column: Some("status".into()),
            scale: GanttScale::Day,
        }),
        filters: Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "status".into(),
                op: FilterOp::Ne,
                value: Some(serde_json::json!("Done")),
                value_end: None,
            }],
        }),
        group_by: Some(GroupByConfig {
            column: "status".into(),
            aggregations,
        }),
        locked: true,
        extra,
        ..Default::default()
    };
    source_cfg.set_sorts(vec![SortSpec {
        column_name: "priority".into(),
        direction: SortDirection::Descending,
    }]);

    let source = core
        .create_view("todos", "Locked Sprint", ViewType::Grid, &source_cfg)
        .await
        .expect("create locked source view");
    assert!(source.config.locked);

    let existing_names: Vec<String> = core
        .list_views("todos")
        .await
        .expect("list views")
        .into_iter()
        .map(|v| v.name)
        .collect();
    let copy_name = duplicate_view_name(&source.name, "Copy", &existing_names);
    assert_eq!(copy_name, "Locked Sprint Copy");

    let copy_cfg = source.config.cloned_for_duplicate();
    let copy = core
        .create_view("todos", &copy_name, source.view_type, &copy_cfg)
        .await
        .expect("create duplicated view");

    assert_ne!(copy.id, source.id);
    assert_eq!(copy.name, "Locked Sprint Copy");
    assert_eq!(copy.view_type, source.view_type);
    assert!(!copy.config.locked);
    assert_eq!(copy.config.filter_query, source.config.filter_query);
    assert_eq!(copy.config.sorts, source.config.sorts);
    assert_eq!(copy.config.sort, source.config.sort);
    assert_eq!(copy.config.filters, source.config.filters);
    assert_eq!(copy.config.group_by, source.config.group_by);
    assert_eq!(copy.config.hidden_columns, source.config.hidden_columns);
    assert_eq!(copy.config.column_order, source.config.column_order);
    assert_eq!(copy.config.column_widths, source.config.column_widths);
    assert_eq!(
        copy.config.freeze_first_column,
        source.config.freeze_first_column
    );
    assert_eq!(copy.config.show_row_numbers, source.config.show_row_numbers);
    assert_eq!(copy.config.kanban, source.config.kanban);
    assert_eq!(copy.config.gantt, source.config.gantt);
    assert_eq!(copy.config.extra, source.config.extra);

    // Mutating the copy succeeds while the source view stays locked and unchanged.
    let mut edited_copy_cfg = copy.config.clone();
    edited_copy_cfg.filter_query = "frontend".into();
    let updated_copy = core
        .update_view(copy.id, None, None, Some(&edited_copy_cfg))
        .await
        .expect("update unlocked copy");
    assert_eq!(updated_copy.config.filter_query, "frontend");

    let reloaded_source = core.get_view(source.id).await.expect("get source");
    assert!(reloaded_source.config.locked);
    assert_eq!(reloaded_source.config.filter_query, "backend");
}

#[tokio::test]
async fn in_memory_store_markdown_column_option_lifecycle() {
    let store = InMemoryStore::with_sample_tables();
    let core = CoreService::from_store(store, FormulaEngine::new());

    // 1. Add a markdown-enabled Text column.
    let md_col = core
        .add_column(
            "todos",
            &NewColumnDef {
                name: "body_md".into(),
                display_name: "Body".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    markdown: true,
                    ..Default::default()
                },
                width_px: 260.0,
            },
        )
        .await
        .expect("add markdown text column");
    assert!(md_col.options.markdown);

    let schema = core.describe_table("todos").await.expect("describe todos");
    assert!(schema.column_by_name("body_md").unwrap().options.markdown);

    // 2. Reject adding markdown:true on non-Text column.
    let bad_add = core
        .add_column(
            "todos",
            &NewColumnDef {
                name: "bad_num".into(),
                display_name: "Bad Num".into(),
                col_type: ColType::Integer,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    markdown: true,
                    ..Default::default()
                },
                width_px: 120.0,
            },
        )
        .await
        .expect_err("integer column with markdown:true must fail");
    assert!(matches!(bad_add, CoreError::InvalidValue { .. }));

    // 3. Reject create_table with markdown:true on non-Text column.
    let bad_table = core
        .create_table(&NewTableDef {
            name: "bad_md_tbl".into(),
            display_name: "Bad".into(),
            tree_enabled: false,
            primary_column_name: None,
            columns: vec![NewColumnDef {
                name: "flag".into(),
                display_name: "Flag".into(),
                col_type: ColType::Boolean,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    markdown: true,
                    ..Default::default()
                },
                width_px: 120.0,
            }],
        })
        .await
        .expect_err("create_table with boolean markdown:true must fail");
    assert!(matches!(bad_table, CoreError::InvalidValue { .. }));

    // 4. Reject update_column explicitly enabling markdown on non-Text column.
    let bad_update = core
        .update_column(
            "todos",
            "estimate_hours",
            &ColumnUpdatePatch {
                options: Some(ColumnOptions {
                    markdown: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect_err("enabling markdown on numeric column must fail");
    assert!(matches!(bad_update, CoreError::InvalidValue { .. }));

    // 5. Converting Text (markdown:true) -> Url automatically clears markdown to false.
    let converted = core
        .update_column(
            "todos",
            "body_md",
            &ColumnUpdatePatch {
                col_type: Some(ColType::Url),
                ..Default::default()
            },
        )
        .await
        .expect("convert markdown text column to url");
    assert_eq!(converted.col_type, ColType::Url);
    assert!(!converted.options.markdown);

    let reloaded = core.describe_table("todos").await.expect("re-describe todos");
    assert!(!reloaded.column_by_name("body_md").unwrap().options.markdown);
}
