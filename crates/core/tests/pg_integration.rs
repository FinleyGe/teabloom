use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, json};
use sqlx::postgres::PgPoolOptions;

use teabloom_core::{
    ActorSource, AuditContext, BatchRowOp, CachedManifest, CellValue, ChildDeletePolicy, ColType,
    ColumnOptions, CoreError, CoreService, DataFileFormat, DiskCache, ExportOptions, ExportScope,
    FormulaEngine, GetTreeOptions, NewColumnDef, NewTableDef, PgStore, QueryRowsOptions,
    RealtimeEvent, ViewConfig, ViewType, WidgetLink, WidgetLinkKind, auto_map_columns,
    cache_key_for_database_url, export_snapshot_to_bytes, parse_import_bytes, quote_ident,
    spawn_change_listener, validate_and_plan_import, validate_table_name,
};

static DB_SEQ: AtomicU64 = AtomicU64::new(1);

fn admin_url() -> String {
    std::env::var("TEABLOOM_TEST_ADMIN_URL").expect(
        "Set TEABLOOM_TEST_ADMIN_URL (e.g. postgres://user:pass@host:5432/postgres) to run PostgreSQL integration tests",
    )
}

/// Replace the database path segment in a `postgres://` URL while preserving credentials & query params.
fn url_with_db(base_url: &str, db_name: &str) -> String {
    let (without_query, query) = match base_url.split_once('?') {
        Some((l, r)) => (l, Some(r)),
        None => (base_url, None),
    };
    let scheme_end = without_query
        .find("://")
        .map(|i| i + 3)
        .expect("valid postgres URL with scheme");
    let prefix = match without_query[scheme_end..].rfind('/') {
        Some(rel) => &without_query[..scheme_end + rel],
        None => without_query,
    };
    match query {
        Some(q) => format!("{prefix}/{db_name}?{q}"),
        None => format!("{prefix}/{db_name}"),
    }
}

async fn ensure_database_exists(admin_url: &str, db_name: &str) -> bool {
    validate_table_name(db_name).expect("valid database identifier");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(admin_url)
        .await
        .expect("connect to postgres admin database");

    let exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM pg_database WHERE datname = $1")
        .bind(db_name)
        .fetch_optional(&pool)
        .await
        .expect("query pg_database");

    let created = if exists.is_none() {
        let qdb = quote_ident(db_name).expect("quote db name");
        let sql = format!("CREATE DATABASE {qdb}");
        sqlx::query(&sql)
            .execute(&pool)
            .await
            .expect("CREATE DATABASE");
        true
    } else {
        false
    };
    pool.close().await;
    created
}

async fn drop_database_force(admin_url: &str, db_name: &str) {
    validate_table_name(db_name).expect("valid database identifier");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(admin_url)
        .await
        .expect("connect to postgres admin database for cleanup");

    let _ = sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(db_name)
    .execute(&pool)
    .await;

    let qdb = quote_ident(db_name).expect("quote db name");
    let sql = format!("DROP DATABASE IF EXISTS {qdb}");
    sqlx::query(&sql)
        .execute(&pool)
        .await
        .expect("DROP DATABASE");
    pool.close().await;
}

/// Run an async test body against a fresh, isolated PostgreSQL database and ALWAYS drop it afterward,
/// even if the test panics.
async fn with_temp_db<F, Fut>(label: &str, body: F)
where
    F: FnOnce(String) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let admin = admin_url();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let seq = DB_SEQ.fetch_add(1, Ordering::Relaxed);
    let db_name = format!("teabloom_it_{label}_{ts}_{seq}");
    ensure_database_exists(&admin, &db_name).await;
    let db_url = url_with_db(&admin, &db_name);

    let handle = tokio::spawn(async move {
        body(db_url).await;
    });
    let outcome = handle.await;

    // Always clean up the ephemeral database.
    drop_database_force(&admin, &db_name).await;

    if let Err(join_err) = outcome {
        if join_err.is_panic() {
            std::panic::resume_unwind(join_err.into_panic());
        } else {
            panic!("test task cancelled: {join_err}");
        }
    }
}

async fn connect_and_init(db_url: &str) -> Arc<CoreService> {
    let store = PgStore::connect(db_url).await.expect("connect PgStore");
    store.run_migrations().await.expect("run migrations");
    Arc::new(CoreService::from_store(store, FormulaEngine::new()))
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL; creates/migrates/seeds persistent test DB"]
async fn bootstrap_persistent_test_db() {
    let admin = admin_url();
    let db_name = std::env::var("TEABLOOM_TEST_DB_NAME").unwrap_or_else(|_| "teabloom_test".into());
    let created_db = ensure_database_exists(&admin, &db_name).await;
    let db_url = url_with_db(&admin, &db_name);

    let core = connect_and_init(&db_url).await;
    let seeded = core
        .seed_sample_tables()
        .await
        .expect("seed sample tables");
    let tables = core.list_tables().await.expect("list tables");

    assert!(tables.iter().any(|t| t.name == "suppliers"));
    assert!(tables.iter().any(|t| t.name == "todos"));
    assert!(tables.iter().any(|t| t.name == "inventory"));

    // Sanity check evaluated snapshots on the persistent DB.
    let (todos, _, _) = core
        .load_evaluated_snapshot("todos")
        .await
        .expect("load todos");
    let (inv, refs, _) = core
        .load_evaluated_snapshot("inventory")
        .await
        .expect("load inventory");
    assert!(todos.total_rows() > 0);
    assert!(inv.total_rows() > 0);
    assert!(!refs.tables.is_empty());

    eprintln!(
        "[bootstrap] db={db_name} created_db={created_db} seeded={seeded:?} tables={:?}",
        tables
            .iter()
            .map(|t| (&t.name, t.row_count))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_migrations_and_seed_idempotency() {
    with_temp_db("migrate", |db_url| async move {
        let store = PgStore::connect(&db_url).await.expect("connect");
        store.run_migrations().await.expect("first migration");
        store
            .run_migrations()
            .await
            .expect("second migration idempotent");

        let first = store.seed_sample_tables().await.expect("first seed");
        assert_eq!(first, vec!["suppliers", "todos", "inventory"]);

        let counts_after_first: BTreeMap<String, i64> = store
            .list_tables()
            .await
            .expect("list tables 1")
            .into_iter()
            .map(|t| (t.name, t.row_count))
            .collect();

        let second = store.seed_sample_tables().await.expect("second seed");
        assert!(second.is_empty(), "second seed must be idempotent");

        let counts_after_second: BTreeMap<String, i64> = store
            .list_tables()
            .await
            .expect("list tables 2")
            .into_iter()
            .map(|t| (t.name, t.row_count))
            .collect();
        assert_eq!(counts_after_first, counts_after_second);
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_evaluated_snapshots_formulas_and_references() {
    with_temp_db("formulas", |db_url| async move {
        let core = connect_and_init(&db_url).await;
        core.seed_sample_tables().await.expect("seed");

        // 1. Todos: check bottom-up tree rollup `progress`
        let (todos, _, _) = core
            .load_evaluated_snapshot("todos")
            .await
            .expect("load todos");
        let progress_col = todos.schema.column_by_name("progress").expect("progress col");
        let mut saw_parent_progress = false;
        for row in todos.rows.values() {
            let val = todos.cell_value(row.id, progress_col);
            assert!(
                !val.is_error(),
                "unexpected formula error on todo row {}: {val:?}",
                row.id
            );
            let has_children = todos
                .tree
                .children_by_parent
                .get(&Some(row.id))
                .is_some_and(|c| !c.is_empty());
            if has_children {
                saw_parent_progress = true;
                let pct = match val {
                    CellValue::Integer(i) => *i as f64,
                    CellValue::Number(n) => *n,
                    other => panic!("expected numeric progress, got {other:?}"),
                };
                assert!((0.0..=100.0).contains(&pct), "progress out of range: {pct}");
            }
        }
        assert!(saw_parent_progress, "expected parent todos with progress rollup");

        // 2. Inventory: check `total_qty`, `stock_value`, and `supplier_id` reference resolution
        let (inv, refs, ref_schemas) = core
            .load_evaluated_snapshot("inventory")
            .await
            .expect("load inventory");
        assert!(ref_schemas.contains_key("suppliers"));
        assert!(!refs.tables.is_empty());

        let total_qty_col = inv
            .schema
            .column_by_name("total_qty")
            .expect("total_qty col");
        let stock_val_col = inv
            .schema
            .column_by_name("stock_value")
            .expect("stock_value col");

        // Root warehouse row should aggregate descendant quantities and stock values.
        let root_id = inv
            .tree
            .children_by_parent
            .get(&None)
            .and_then(|v| v.first().copied())
            .expect("root inventory row");
        let root_total_qty = match inv.cell_value(root_id, total_qty_col) {
            CellValue::Integer(i) => *i as f64,
            CellValue::Number(n) => *n,
            other => panic!("expected numeric total_qty on root, got {other:?}"),
        };
        let root_stock_value = match inv.cell_value(root_id, stock_val_col) {
            CellValue::Integer(i) => *i as f64,
            CellValue::Number(n) => *n,
            other => panic!("expected numeric stock_value on root, got {other:?}"),
        };
        assert!(root_total_qty > 0.0, "root total_qty should be > 0");
        assert!(root_stock_value > 0.0, "root stock_value should be > 0");

        // Reference column lookup works for at least one inventory SKU row.
        let mut resolved_supplier = false;
        let suppliers_map = refs
            .tables
            .get("suppliers")
            .expect("suppliers indexed in RefTableIndex");
        for row in inv.rows.values() {
            if let Some(sid) = row.get("supplier_id").as_row_id() {
                let target = suppliers_map.get(&sid);
                assert!(
                    target.is_some(),
                    "supplier_id={sid} should resolve in RefTableIndex"
                );
                resolved_supplier = true;
            }
        }
        assert!(resolved_supplier, "expected at least one inventory row referencing suppliers");
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_crud_optimistic_lock_and_concurrent_adjust_numeric() {
    with_temp_db("crud", |db_url| async move {
        let core = connect_and_init(&db_url).await;
        core.seed_sample_tables().await.expect("seed");

        // Create a todo row with all core types
        let mut vals = Map::new();
        vals.insert("title".into(), json!("Integration Test Task"));
        vals.insert("done".into(), json!(false));
        vals.insert("status".into(), json!("Doing"));
        vals.insert("priority".into(), json!("P1"));
        vals.insert("due_date".into(), json!("2026-12-31"));
        vals.insert("estimate_hours".into(), json!(3.5));
        vals.insert("tags".into(), json!(["backend", "pg"]));
        vals.insert("notes".into(), json!("created by integration test"));

        let created = core
            .create_row_json("todos", &vals, None, None)
            .await
            .expect("create todo row");
        assert_eq!(created.row_version, 1);
        assert_eq!(
            created.get("tags"),
            &CellValue::MultiSelect(vec!["backend".into(), "pg".into()])
        );

        // Update with matching row_version -> succeeds and bumps version to 2
        let mut patch = Map::new();
        patch.insert("done".into(), json!(true));
        patch.insert("estimate_hours".into(), json!(4.25));
        let updated = core
            .update_row_json("todos", created.id, &patch, Some(1))
            .await
            .expect("update with valid version");
        assert_eq!(updated.row_version, 2);
        assert_eq!(updated.get("done"), &CellValue::Boolean(true));

        // Update with stale row_version=1 -> VersionConflict
        let mut stale_patch = Map::new();
        stale_patch.insert("notes".into(), json!("stale write"));
        let err = core
            .update_row_json("todos", created.id, &stale_patch, Some(1))
            .await
            .expect_err("stale update must fail");
        match err {
            CoreError::VersionConflict {
                row_id,
                expected_version,
                current_row,
            } => {
                assert_eq!(row_id, created.id);
                assert_eq!(expected_version, 1);
                assert_eq!(current_row.as_ref().map(|r| r.row_version), Some(2));
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }

        // Atomic concurrent adjust_numeric on an inventory SKU
        let mut inv_vals = Map::new();
        inv_vals.insert("name".into(), json!("Atomic SKU"));
        inv_vals.insert("sku".into(), json!("SKU-ATOM-01"));
        inv_vals.insert("node_type".into(), json!("SKU"));
        inv_vals.insert("status".into(), json!("InStock"));
        inv_vals.insert("qty".into(), json!(100));
        inv_vals.insert("min_qty".into(), json!(5));
        inv_vals.insert("unit_price".into(), json!(12.5));
        let sku = core
            .create_row_json("inventory", &inv_vals, None, None)
            .await
            .expect("create sku");

        // Fire 20 concurrent deltas: 10 x (+3) and 10 x (-1) => net +20 => 120
        let mut tasks = Vec::new();
        for i in 0..20 {
            let c = core.clone();
            let rid = sku.id;
            let delta = if i % 2 == 0 { 3.0 } else { -1.0 };
            tasks.push(tokio::spawn(async move {
                c.adjust_numeric("inventory", rid, "qty", delta, Some(0.0), None)
                    .await
            }));
        }
        for t in tasks {
            t.await.expect("join").expect("adjust_numeric succeeds");
        }

        let schema = core.describe_table("inventory").await.expect("schema");
        let after = core
            .fetch_row_by_id(&schema, sku.id)
            .await
            .expect("fetch sku")
            .expect("sku exists");
        assert_eq!(after.get("qty"), &CellValue::Integer(120));
        assert_eq!(after.row_version, 21);

        // Bounds violation must reject and keep qty=120
        let bound_err = core
            .adjust_numeric("inventory", sku.id, "qty", -500.0, Some(0.0), None)
            .await
            .expect_err("negative overshoot must fail");
        assert!(matches!(bound_err, CoreError::ConstraintViolation(_)));

        let still = core
            .fetch_row_by_id(&schema, sku.id)
            .await
            .expect("fetch sku again")
            .expect("sku exists");
        assert_eq!(still.get("qty"), &CellValue::Integer(120));
        assert_eq!(still.row_version, 21);
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_tree_move_cycle_and_delete_policies() {
    with_temp_db("tree", |db_url| async move {
        let core = connect_and_init(&db_url).await;
        core.seed_sample_tables().await.expect("seed");

        let make_todo = |title: &str| {
            let mut m = Map::new();
            m.insert("title".into(), json!(title));
            m.insert("done".into(), json!(false));
            m
        };

        // Build chain A -> B -> C -> D
        let a = core
            .create_row_json("todos", &make_todo("Node A"), None, None)
            .await
            .expect("create A");
        let b = core
            .create_row_json("todos", &make_todo("Node B"), Some(a.id), None)
            .await
            .expect("create B");
        let c = core
            .create_row_json("todos", &make_todo("Node C"), Some(b.id), None)
            .await
            .expect("create C");
        let d = core
            .create_row_json("todos", &make_todo("Node D"), Some(c.id), None)
            .await
            .expect("create D");

        // Self-cycle rejected
        let self_err = core
            .move_node("todos", a.id, Some(a.id), None)
            .await
            .expect_err("self parent must fail");
        assert!(matches!(self_err, CoreError::CycleDetected { .. }));

        // Descendant-cycle (A under C) rejected via PostgreSQL recursive CTE
        let cycle_err = core
            .move_node("todos", a.id, Some(c.id), None)
            .await
            .expect_err("cycle move must fail");
        assert!(matches!(cycle_err, CoreError::CycleDetected { .. }));

        // Valid move: D under A
        let moved_d = core
            .move_node("todos", d.id, Some(a.id), None)
            .await
            .expect("move D under A");
        assert_eq!(moved_d.parent_id, Some(a.id));

        // Verify get_tree on A with max_depth=1 vs full depth
        let shallow = core
            .get_tree("todos", Some(a.id), Some(1), true)
            .await
            .expect("get_tree depth 1");
        assert_eq!(shallow.len(), 1);
        assert_eq!(shallow[0].children.len(), 2); // B and D
        for child in &shallow[0].children {
            assert!(child.children.is_empty(), "max_depth=1 must stop at depth 1");
        }

        // Delete A with Reject -> HasChildren
        let reject_err = core
            .delete_row("todos", a.id, ChildDeletePolicy::Reject)
            .await
            .expect_err("reject delete with children");
        assert!(matches!(reject_err, CoreError::HasChildren { child_count: 2, .. }));

        // Delete B with Reparent -> C moves up under A
        let reparent_deleted = core
            .delete_row("todos", b.id, ChildDeletePolicy::Reparent)
            .await
            .expect("reparent delete B");
        assert_eq!(reparent_deleted, 1);

        let schema = core.describe_table("todos").await.expect("todos schema");
        let c_after = core
            .fetch_row_by_id(&schema, c.id)
            .await
            .expect("fetch C")
            .expect("C still exists");
        assert_eq!(c_after.parent_id, Some(a.id));

        // Delete A with Cascade -> removes A, C, and D via deferred FK
        let cascade_deleted = core
            .delete_row("todos", a.id, ChildDeletePolicy::Cascade)
            .await
            .expect("cascade delete A");
        assert_eq!(cascade_deleted, 3);
        assert!(
            core.fetch_row_by_id(&schema, c.id)
                .await
                .expect("check C gone")
                .is_none()
        );
        assert!(
            core.fetch_row_by_id(&schema, d.id)
                .await
                .expect("check D gone")
                .is_none()
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_formula_upsert_and_page_layouts() {
    with_temp_db("studio", |db_url| async move {
        let core = connect_and_init(&db_url).await;
        core.seed_sample_tables().await.expect("seed");

        // Upsert cross-table reference formula column on `inventory`
        let res = core
            .upsert_formula_column(
                "inventory",
                "supplier_label",
                "Supplier Label",
                "ref('supplier_id')?.name ?? 'Internal'",
                None,
            )
            .await
            .expect("upsert formula column");
        assert_eq!(res.column.formula_version, 1);
        assert!(!res.sample_preview.is_empty());

        // Reload and verify evaluated values
        let (inv, _, _) = core
            .load_evaluated_snapshot("inventory")
            .await
            .expect("reload inventory");
        let col = inv
            .schema
            .column_by_name("supplier_label")
            .expect("supplier_label persisted");
        let mut saw_real_supplier = false;
        let mut saw_internal = false;
        for row in inv.rows.values() {
            match inv.cell_value(row.id, col) {
                CellValue::Text(s) if s == "Internal" => saw_internal = true,
                CellValue::Text(s) if !s.is_empty() => saw_real_supplier = true,
                other => panic!("unexpected supplier_label value: {other:?}"),
            }
        }
        assert!(saw_real_supplier, "expected resolved supplier name from ref()");
        assert!(saw_internal, "expected fallback 'Internal' for non-SKU rows");

        // Updating existing formula bumps formula_version to 2
        let res2 = core
            .upsert_formula_column(
                "inventory",
                "supplier_label",
                "Supplier Name",
                "ref('supplier_id')?.region ?? 'N/A'",
                None,
            )
            .await
            .expect("update formula column");
        assert_eq!(res2.column.formula_version, 2);

        // Reject overwriting a physical column
        let phys_err = core
            .upsert_formula_column("inventory", "qty", "Bad", "1 + 1", None)
            .await
            .expect_err("cannot overwrite physical column");
        assert!(matches!(phys_err, CoreError::ConstraintViolation(_)));

        // Reject self-cyclic formula
        let cyc_err = core
            .upsert_formula_column("inventory", "bad_cycle", "Cycle", "row.bad_cycle + 1", None)
            .await
            .expect_err("cyclic formula must fail");
        assert!(matches!(cyc_err, CoreError::FormulaCycle(_)));

        // Page layout save/load/upsert round-trip (`ON CONFLICT (name)`)
        let layout_v1 = json!({ "version": 1, "panels": ["tree_grid", "detail_card"] });
        let saved1 = core
            .save_page_layout("default_workspace", &layout_v1)
            .await
            .expect("save page layout v1");
        assert_eq!(saved1.dock_state_json, layout_v1);

        let layout_v2 = json!({ "version": 2, "panels": ["tree_grid", "detail_card", "summary_bar"] });
        let saved2 = core
            .save_page_layout("default_workspace", &layout_v2)
            .await
            .expect("upsert page layout v2");
        assert_eq!(saved2.id, saved1.id, "ON CONFLICT (name) should update in place");

        let loaded = core
            .load_page_layout("default_workspace")
            .await
            .expect("load page layout")
            .expect("layout exists");
        assert_eq!(loaded.dock_state_json, layout_v2);

        // Widget links round-trip
        let links = vec![WidgetLink {
            id: 0,
            page_id: loaded.id,
            source_widget_id: "tree_grid".into(),
            target_widget_id: "detail_card".into(),
            link_kind: WidgetLinkKind::DetailOfSelected,
            target_column_name: None,
        }];
        let saved_links = core
            .replace_widget_links(loaded.id, &links)
            .await
            .expect("replace_widget_links");
        assert_eq!(saved_links.len(), 1);
        let listed = core
            .list_widget_links(loaded.id)
            .await
            .expect("list_widget_links");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].target_widget_id, "detail_card");
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_stress_10k_seed_and_load_perf() {
    with_temp_db("stress10k", |db_url| async move {
        let core = connect_and_init(&db_url).await;

        let t_seed = Instant::now();
        let inserted = core
            .seed_stress_table("inventory_bench_10k", 10_000)
            .await
            .expect("seed 10k rows");
        let seed_ms = t_seed.elapsed().as_millis();
        assert_eq!(inserted, 10_000);

        // Second call is a no-op
        let again = core
            .seed_stress_table("inventory_bench_10k", 10_000)
            .await
            .expect("seed 10k idempotent");
        assert_eq!(again, 0);

        // Load evaluated snapshot (verifies zero-formula short-circuit + 4-level tree)
        let t_load = Instant::now();
        let (mut snap, _, _) = core
            .load_evaluated_snapshot("inventory_bench_10k")
            .await
            .expect("load 10k snapshot");
        let load_ms = t_load.elapsed().as_millis();

        assert_eq!(snap.total_rows(), 10_000);
        // Default expansion expands depth 0 (10 warehouses) + depth 1 (50 zones) => 560 visible rows
        assert_eq!(snap.visible_count(), 560);

        snap.expand_all();
        assert_eq!(snap.visible_count(), 10_000);
        let max_depth = snap
            .tree
            .visible_rows
            .iter()
            .map(|r| r.depth)
            .max()
            .unwrap_or(0);
        assert_eq!(max_depth, 3);

        // Verify BIGSERIAL sequence was advanced properly by inserting row 10,001
        let mut extra = Map::new();
        extra.insert("name".into(), json!("Post-Seed Row"));
        extra.insert("qty".into(), json!(1));
        let row_10001 = core
            .create_row_json("inventory_bench_10k", &extra, None, None)
            .await
            .expect("insert after 10k seed must not collide on id sequence");
        assert!(row_10001.id > 10_000);

        eprintln!(
            "[stress10k] seeded 10,000 rows in {seed_ms} ms; loaded+indexed snapshot in {load_ms} ms; next id={}",
            row_10001.id
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_realtime_listen_notify_end_to_end() {
    with_temp_db("realtime", |db_url| async move {
        let core = connect_and_init(&db_url).await;
        core.seed_sample_tables().await.expect("seed");

        let mut rx = spawn_change_listener(db_url.clone());
        // Give PgListener time to connect and execute LISTEN teabloom_changes.
        tokio::time::sleep(Duration::from_millis(400)).await;

        // 1. Insert + Update -> RowChanges upserted_ids
        let mut vals = Map::new();
        vals.insert("title".into(), json!("Realtime Test"));
        vals.insert("done".into(), json!(false));
        let row = core
            .create_row_json("todos", &vals, None, None)
            .await
            .expect("create row");

        let mut saw_insert = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_insert {
            if let Ok(Some(RealtimeEvent::RowChanges {
                table,
                upserted_ids,
                versions,
                ..
            })) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
                && table == "todos"
                && upserted_ids.contains(&row.id)
            {
                assert_eq!(versions.get(&row.id).copied(), Some(1));
                saw_insert = true;
            }
        }
        assert!(saw_insert, "expected RowChanges notification for insert");

        // 2. Delete -> RowChanges deleted_ids
        core.delete_row("todos", row.id, ChildDeletePolicy::Reject)
            .await
            .expect("delete row");
        let mut saw_delete = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_delete {
            if let Ok(Some(RealtimeEvent::RowChanges {
                table,
                deleted_ids,
                ..
            })) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
                && table == "todos"
                && deleted_ids.contains(&row.id)
            {
                saw_delete = true;
            }
        }
        assert!(saw_delete, "expected RowChanges notification for delete");

        // 3. Formula upsert -> SchemaChanged
        core.upsert_formula_column("todos", "is_p0", "Is P0", "row.priority === 'P0'", None)
            .await
            .expect("upsert formula");
        let mut saw_schema = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_schema {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
                && matches!(ev, RealtimeEvent::SchemaChanged { ref table } if table == "todos")
            {
                saw_schema = true;
            }
        }
        assert!(saw_schema, "expected SchemaChanged notification");

        // 4. Create new table -> TablesChanged
        let new_def = NewTableDef {
            name: "realtime_notes".into(),
            display_name: "Realtime Notes".into(),
            tree_enabled: false,
            primary_column_name: Some("body".into()),
            columns: vec![NewColumnDef {
                name: "body".into(),
                display_name: "Body".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 200.0,
            }],
        };
        core.create_table(&new_def)
            .await
            .expect("create realtime_notes table");
        let mut saw_tables = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_tables {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
                && matches!(ev, RealtimeEvent::TablesChanged)
            {
                saw_tables = true;
            }
        }
        assert!(saw_tables, "expected TablesChanged notification");
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_single_rtt_list_tables_and_cached_ref_loading() {
    with_temp_db("cache_rtt", |db_url| async move {
        let core = connect_and_init(&db_url).await;
        core.seed_sample_tables().await.expect("seed");

        // Create an additional empty table to verify 0-row counts in the single-RTT UNION ALL query.
        let empty_def = NewTableDef {
            name: "empty_audit_log".into(),
            display_name: "Empty Audit Log".into(),
            tree_enabled: false,
            primary_column_name: Some("entry".into()),
            columns: vec![NewColumnDef {
                name: "entry".into(),
                display_name: "Entry".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 200.0,
            }],
        };
        core.create_table(&empty_def)
            .await
            .expect("create empty table");

        // 1. Single-RTT list_tables returns accurate row counts for all 4 tables (including 0-row table).
        let tables = core.list_tables().await.expect("list_tables");
        assert_eq!(tables.len(), 4);
        let counts: BTreeMap<String, i64> = tables
            .iter()
            .map(|t| (t.name.clone(), t.row_count))
            .collect();
        assert_eq!(counts.get("empty_audit_log").copied(), Some(0));
        assert!(counts.get("suppliers").copied().unwrap_or(0) > 0);
        assert!(counts.get("todos").copied().unwrap_or(0) > 0);
        assert!(counts.get("inventory").copied().unwrap_or(0) > 0);

        // 2. Cache miss: load_evaluated_snapshot_with_cache fetches `suppliers` concurrently and returns it.
        let empty_cache = HashMap::new();
        let cold = core
            .load_evaluated_snapshot_with_cache("inventory", &empty_cache)
            .await
            .expect("cold load inventory");
        assert!(
            cold.fetched_ref_snapshots.contains_key("suppliers"),
            "cache miss must fetch referenced `suppliers` table from PG"
        );
        assert!(cold.ref_schemas.contains_key("suppliers"));
        assert!(cold.ref_index.tables.contains_key("suppliers"));
        assert_eq!(
            cold.snapshot.total_rows() as i64,
            counts["inventory"],
            "list_tables count matches loaded snapshot row count"
        );

        // 3. Cache hit: supplying cached `suppliers` skips PG fetch for referenced table while producing identical evaluation.
        let mut warm_cache = HashMap::new();
        warm_cache.insert(
            "suppliers".to_string(),
            cold.fetched_ref_snapshots["suppliers"].clone(),
        );
        let warm = core
            .load_evaluated_snapshot_with_cache("inventory", &warm_cache)
            .await
            .expect("warm load inventory");
        assert!(
            warm.fetched_ref_snapshots.is_empty(),
            "cache hit must not re-fetch already cached referenced tables"
        );
        assert!(warm.ref_schemas.contains_key("suppliers"));
        assert_eq!(warm.snapshot.total_rows(), cold.snapshot.total_rows());
        assert_eq!(warm.snapshot.computed, cold.snapshot.computed);

        // 4. DiskCache SWR round-trip with real PG snapshots (credential-safe key + manifest + raw tables).
        let temp_dir = std::env::temp_dir().join(format!(
            "teabloom_pg_disk_cache_{}_{}",
            std::process::id(),
            DB_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let disk = DiskCache::new(temp_dir.clone());
        let cache_key = cache_key_for_database_url(&db_url);
        let manifest = CachedManifest::new(tables.clone(), Some("inventory".into()), None);
        disk.save_manifest(&cache_key, &manifest)
            .expect("save manifest");
        disk.save_table(&cache_key, &cold.snapshot)
            .expect("save inventory");
        disk.save_table(&cache_key, &cold.fetched_ref_snapshots["suppliers"])
            .expect("save suppliers");

        let hydrated_manifest = disk.load_manifest(&cache_key).expect("load manifest");
        assert_eq!(hydrated_manifest.tables.len(), 4);
        assert_eq!(
            hydrated_manifest.last_active_table.as_deref(),
            Some("inventory")
        );
        let hydrated_inv = disk
            .load_table(&cache_key, "inventory")
            .expect("load cached inventory")
            .into_snapshot();
        assert_eq!(hydrated_inv.total_rows(), cold.snapshot.total_rows());
        let _ = std::fs::remove_dir_all(&temp_dir);
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_schema_ddl_and_move_rebalance() {
    with_temp_db("ddl_move", |db_url| async move {
        let core = connect_and_init(&db_url).await;

        // 1. Create two custom tables: `projects` and `work_items`.
        let proj_def = NewTableDef {
            name: "projects".into(),
            display_name: "Projects".into(),
            tree_enabled: false,
            primary_column_name: Some("name".into()),
            columns: vec![NewColumnDef {
                name: "name".into(),
                display_name: "Project".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 200.0,
            }],
        };
        core.create_table(&proj_def)
            .await
            .expect("create projects");

        let work_def = NewTableDef {
            name: "work_items".into(),
            display_name: "Work Items".into(),
            tree_enabled: true,
            primary_column_name: Some("title".into()),
            columns: vec![NewColumnDef {
                name: "title".into(),
                display_name: "Title".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 220.0,
            }],
        };
        core.create_table(&work_def)
            .await
            .expect("create work_items");

        // 2. Add a stepper integer column and a Reference column pointing to `projects`.
        let count_col = core
            .add_column(
                "work_items",
                &NewColumnDef {
                    name: "points".into(),
                    display_name: "Points".into(),
                    col_type: ColType::Integer,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions {
                        stepper: true,
                        ..Default::default()
                    },
                    width_px: 100.0,
                },
            )
            .await
            .expect("add points column");
        assert!(count_col.options.stepper);

        core.add_column(
            "work_items",
            &NewColumnDef {
                name: "project_id".into(),
                display_name: "Project".into(),
                col_type: ColType::Reference,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    ref_table: Some("projects".into()),
                    ..Default::default()
                },
                width_px: 140.0,
            },
        )
        .await
        .expect("add reference column");

        // Reject invalid reference target table.
        let bad_ref = core
            .add_column(
                "work_items",
                &NewColumnDef {
                    name: "bad_ref".into(),
                    display_name: "Bad Ref".into(),
                    col_type: ColType::Reference,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions {
                        ref_table: Some("nonexistent_table".into()),
                        ..Default::default()
                    },
                    width_px: 120.0,
                },
            )
            .await;
        assert!(matches!(bad_ref, Err(CoreError::UnknownTable(_))));

        // 3. Insert 3 rows and test move_node_with_rebalance (reorder + indent).
        let mut m1 = Map::new();
        m1.insert("title".into(), json!("First"));
        m1.insert("points".into(), json!(1));
        let r1 = core
            .create_row_json("work_items", &m1, None, Some(1.0))
            .await
            .expect("row 1");

        let mut m2 = Map::new();
        m2.insert("title".into(), json!("Second"));
        m2.insert("points".into(), json!(2));
        let r2 = core
            .create_row_json("work_items", &m2, None, Some(1.0 + 1e-10))
            .await
            .expect("row 2");

        let mut m3 = Map::new();
        m3.insert("title".into(), json!("Third"));
        m3.insert("points".into(), json!(3));
        let r3 = core
            .create_row_json("work_items", &m3, None, Some(2.0))
            .await
            .expect("row 3");

        let (snap_before, _, _) = core
            .load_evaluated_snapshot("work_items")
            .await
            .expect("load work_items");
        // Move r3 between r1 and r2 where the gap is tiny -> triggers Rebalance!
        let plan = snap_before
            .plan_move_row(r3.id, None, Some(r1.id))
            .expect("plan rebalance move");
        assert!(matches!(plan, teabloom_core::SortOrderPlan::Rebalance { .. }));
        core.move_node_with_rebalance("work_items", r3.id, None, &plan)
            .await
            .expect("execute rebalance move");

        let (snap_after, _, _) = core
            .load_evaluated_snapshot("work_items")
            .await
            .expect("reload after move");
        assert_eq!(snap_after.siblings_of(None), vec![r1.id, r3.id, r2.id]);

        // 4. Drop primary column (`title`) -> primary_col_id automatically promotes to next physical column.
        core.drop_column("work_items", "title")
            .await
            .expect("drop title");
        let schema_after_drop = core.describe_table("work_items").await.expect("describe");
        assert_eq!(schema_after_drop.columns.len(), 2);
        assert_eq!(
            schema_after_drop.primary_column().map(|c| c.name.as_str()),
            Some("points")
        );

        // Drop `project_id`, then dropping the last column `points` must be rejected.
        core.drop_column("work_items", "project_id")
            .await
            .expect("drop project_id");
        let drop_last = core.drop_column("work_items", "points").await;
        assert!(matches!(drop_last, Err(CoreError::ConstraintViolation(_))));

        // 5. Drop both tables cleanly.
        core.drop_table("work_items")
            .await
            .expect("drop work_items");
        core.drop_table("projects").await.expect("drop projects");
        let remaining = core.list_tables().await.expect("list_tables");
        assert!(remaining.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_row_audit_provenance_and_schema_drift_rollback() {
    with_temp_db("audit_rb", |db_url| async move {
        let desktop_store = PgStore::connect(&db_url)
            .await
            .expect("connect desktop")
            .with_audit_context(AuditContext::desktop());
        desktop_store.run_migrations().await.expect("migrations");
        desktop_store.seed_sample_tables().await.expect("seed");
        let desktop_core = CoreService::from_store(desktop_store.clone(), FormulaEngine::new());

        let mcp_store = PgStore::connect(&db_url)
            .await
            .expect("connect mcp")
            .with_audit_context(AuditContext::mcp());
        let mcp_core = CoreService::from_store(mcp_store, FormulaEngine::new());

        // 1. Desktop creates parent & child row in `todos`.
        let mut parent_vals = Map::new();
        parent_vals.insert("title".into(), json!("Audit Parent"));
        parent_vals.insert("status".into(), json!("Todo"));
        parent_vals.insert("est_hours".into(), json!(4.0));
        let parent = desktop_core
            .create_row_json("todos", &parent_vals, None, None)
            .await
            .expect("create parent");

        let mut child_vals = Map::new();
        child_vals.insert("title".into(), json!("Audit Child"));
        child_vals.insert("status".into(), json!("Todo"));
        child_vals.insert("est_hours".into(), json!(2.0));
        let child = desktop_core
            .create_row_json("todos", &child_vals, Some(parent.id), None)
            .await
            .expect("create child");

        // 2. MCP updates child row + adjusts numeric est_hours.
        let mut patch = Map::new();
        patch.insert("status".into(), json!("Doing"));
        mcp_core
            .update_row_json("todos", child.id, &patch, None)
            .await
            .expect("mcp update");
        mcp_core
            .adjust_numeric("todos", child.id, "est_hours", 3.5, Some(0.0), None)
            .await
            .expect("mcp adjust_numeric");

        // 3. Direct external SQL update (no teabloom.actor_source set -> 'external').
        sqlx::query("UPDATE teabloom_data.todos SET title = 'External Edit' WHERE id = $1")
            .bind(child.id)
            .execute(desktop_store.pool())
            .await
            .expect("external sql update");

        let history = desktop_core
            .list_row_history("todos", child.id, 20, 0)
            .await
            .expect("list_row_history");
        assert_eq!(history.len(), 4);
        assert_eq!(history[0].actor_source, ActorSource::External);
        assert_eq!(history[0].changed_fields, vec!["title".to_string()]);
        assert_eq!(history[1].actor_source, ActorSource::Mcp);
        assert_eq!(history[1].changed_fields, vec!["est_hours".to_string()]);
        assert_eq!(history[2].actor_source, ActorSource::Mcp);
        assert_eq!(history[2].changed_fields, vec!["status".to_string()]);
        assert_eq!(history[3].actor_source, ActorSource::Desktop);
        assert_eq!(history[3].op, "insert");

        // 4. Schema drift: drop `notes` column (present in audit snapshot) then roll back external edit.
        desktop_core
            .drop_column("todos", "notes")
            .await
            .expect("drop notes column");
        let rb_ext = desktop_core
            .rollback_row_to_audit(history[0].id, Some("test-rollback"))
            .await
            .expect("rollback external edit");
        assert_eq!(rb_ext.action, "restored_values");
        assert!(rb_ext.skipped_columns.contains(&"notes".to_string()));
        let restored = rb_ext.restored_row.expect("restored row");
        assert_eq!(restored.get("title"), &CellValue::Text("Audit Child".into()));

        // Verify rollback itself wrote an op = 'rollback' audit entry.
        let history_after_rb = desktop_core
            .list_row_history("todos", child.id, 5, 0)
            .await
            .expect("history after rollback");
        assert_eq!(history_after_rb[0].op, "rollback");
        assert_eq!(history_after_rb[0].actor_source, ActorSource::Rollback);

        // 5. Cascade delete parent -> removes parent + child; then roll back child's delete.
        // Since parent is still gone, child must be recreated at root (`parent_reset_to_root == true`).
        desktop_core
            .delete_row("todos", parent.id, ChildDeletePolicy::Cascade)
            .await
            .expect("cascade delete");
        let child_after_del = desktop_core
            .list_row_history("todos", child.id, 5, 0)
            .await
            .expect("history after cascade");
        assert_eq!(child_after_del[0].op, "delete");

        let rb_del = desktop_core
            .rollback_row_to_audit(child_after_del[0].id, None)
            .await
            .expect("rollback deleted child");
        assert_eq!(rb_del.action, "recreated_row");
        assert!(rb_del.parent_reset_to_root);
        assert_eq!(rb_del.restored_row.expect("recreated").parent_id, None);

        // 6. Rollback of an insert deletes the row.
        let insert_entry = history.last().expect("insert entry");
        let rb_ins = desktop_core
            .rollback_row_to_audit(insert_entry.id, None)
            .await
            .expect("rollback insert");
        assert_eq!(rb_ins.action, "deleted_inserted_row");
        assert_eq!(rb_ins.deleted_row_id, Some(child.id));

        // 7. Dropping table cleans up audit log entries for that table.
        desktop_core.drop_table("todos").await.expect("drop todos");
        let remaining_audit = desktop_core
            .list_table_recent_audit("todos", None, 10, 0)
            .await
            .expect("audit after drop");
        assert!(remaining_audit.is_empty());
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_batch_write_rows_and_enhanced_queries() {
    with_temp_db("batch_qry", |db_url| async move {
        let store = PgStore::connect(&db_url)
            .await
            .expect("connect")
            .with_audit_context(AuditContext::mcp());
        store.run_migrations().await.expect("migrations");
        store.seed_sample_tables().await.expect("seed");
        let core = CoreService::from_store(store.clone(), FormulaEngine::new());

        // 1. Atomic 3-level tree insert + update + adjust_numeric via client_ref / parent_ref.
        let ops = vec![
            BatchRowOp::Create {
                client_ref: Some("epic".into()),
                parent_id: None,
                parent_ref: None,
                sort_order: None,
                values: json!({"title": "Q4 Launch", "status": "Doing", "est_hours": 10.0})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
            BatchRowOp::Create {
                client_ref: Some("task".into()),
                parent_id: None,
                parent_ref: Some("epic".into()),
                sort_order: None,
                values: json!({"title": "Ship MCP", "status": "Todo", "est_hours": 4.0})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
            BatchRowOp::Create {
                client_ref: Some("subtask".into()),
                parent_id: None,
                parent_ref: Some("task".into()),
                sort_order: None,
                values: json!({"title": "Write tests", "status": "Done", "est_hours": 2.0})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
            BatchRowOp::AdjustNumeric {
                id: None,
                client_ref: Some("subtask".into()),
                column: "est_hours".into(),
                delta: 1.5,
                min_value: Some(0.0),
                max_value: None,
            },
        ];

        let batch = core
            .batch_write_rows("todos", &ops, None)
            .await
            .expect("batch_write_rows");
        assert_eq!(batch.applied_count, 4);
        assert_eq!(batch.ref_map.len(), 3);
        let epic_id = batch.ref_map["epic"];
        let subtask_id = batch.ref_map["subtask"];

        // Every audit entry in this batch shares the same `batch_id`.
        let sub_hist = core
            .list_row_history("todos", subtask_id, 10, 0)
            .await
            .expect("subtask history");
        assert_eq!(sub_hist.len(), 2);
        assert_eq!(sub_hist[0].batch_id.as_deref(), Some(batch.batch_id.as_str()));
        assert_eq!(sub_hist[1].batch_id.as_deref(), Some(batch.batch_id.as_str()));

        // 2. Atomic rollback when a mid-batch op fails (unknown column in op #1).
        let before_count = core
            .query_rows("todos", None, None, 500, 0, false)
            .await
            .expect("count before")
            .total_matched;
        let bad_ops = vec![
            BatchRowOp::Create {
                client_ref: Some("rollback_me".into()),
                parent_id: None,
                parent_ref: None,
                sort_order: None,
                values: json!({"title": "Should Not Persist"})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
            BatchRowOp::Create {
                client_ref: None,
                parent_id: None,
                parent_ref: None,
                sort_order: None,
                values: json!({"nonexistent_col": "boom"})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        ];
        assert!(core.batch_write_rows("todos", &bad_ops, None).await.is_err());
        let after_count = core
            .query_rows("todos", None, None, 500, 0, false)
            .await
            .expect("count after")
            .total_matched;
        assert_eq!(before_count, after_count, "failed batch must roll back atomically");

        // 3. Enhanced query_rows_with_options: exact eq, projection, omit_nulls, view_id, unknown col error.
        let view = core
            .create_view(
                "todos",
                "Doing View",
                ViewType::Grid,
                &ViewConfig {
                    filter_query: "Q4 Launch".into(),
                    sort: None,
                    hidden_columns: vec!["notes".into()],
                    column_order: Vec::new(),
                    ..Default::default()
                },
            )
            .await
            .expect("create view");

        let projected_res = core
            .query_rows_with_options(
                "todos",
                &QueryRowsOptions {
                    filters: Some(
                        json!({"status": {"eq": "Done"}})
                            .as_object()
                            .unwrap()
                            .clone(),
                    ),
                    sort: None,
                    sorts: None,
                    limit: 50,
                    offset: 0,
                    include_formulas: true,
                    columns: Some(vec!["title".into(), "status".into(), "notes".into()]),
                    omit_nulls: true,
                    view_id: Some(view.id),
                },
            )
            .await
            .expect("query_rows_with_options");
        assert_eq!(projected_res.total_matched, 1);
        assert_eq!(projected_res.rows[0].id, subtask_id);
        assert!(projected_res.rows[0].values.contains_key("title"));
        assert!(!projected_res.rows[0].values.contains_key("notes")); // omitted because null

        // Unknown filter column must error.
        let bad_filter = core
            .query_rows_with_options(
                "todos",
                &QueryRowsOptions {
                    filters: Some(json!({"does_not_exist": "x"}).as_object().unwrap().clone()),
                    limit: 10,
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(bad_filter, Err(CoreError::UnknownColumn { .. })));

        // 4. get_tree_with_options with columns projection & omit_nulls.
        let tree = core
            .get_tree_with_options(
                "todos",
                &GetTreeOptions {
                    root_id: Some(epic_id),
                    max_depth: Some(2),
                    include_formulas: false,
                    columns: Some(vec!["title".into(), "notes".into()]),
                    omit_nulls: true,
                },
            )
            .await
            .expect("get_tree_with_options");
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].children.len(), 1);
        assert_eq!(tree[0].children[0].children.len(), 1);
        assert!(tree[0].values.contains_key("title"));
        assert!(!tree[0].values.contains_key("notes"));
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_import_rows_over_200_atomic_audit_and_undo_redo() {
    with_temp_db("import_300_undo", |db_url| async move {
        let store = PgStore::connect(&db_url)
            .await
            .expect("connect")
            .with_audit_context(AuditContext::desktop());
        store.run_migrations().await.expect("migrations");
        let core = CoreService::from_store(store.clone(), FormulaEngine::new());

        let schema = core
            .create_table(&NewTableDef {
                name: "import_bulk".into(),
                display_name: "Import Bulk".into(),
                tree_enabled: false,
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

        let mut csv = String::from("title,qty\r\n");
        for i in 1..=300 {
            csv.push_str(&format!("Item {i},{i}\r\n"));
        }
        let parsed = parse_import_bytes(csv.as_bytes(), DataFileFormat::Csv).expect("parse csv");
        let mapping = auto_map_columns(&schema, &parsed.headers, false);
        let report = validate_and_plan_import(&schema, &parsed, &mapping);
        assert_eq!(report.total_error_count, 0);
        let plan = report.plan.expect("plan");

        let committed = core
            .import_rows("import_bulk", &plan, DataFileFormat::Csv)
            .await
            .expect("import 300 rows");
        assert_eq!(committed.inserted_count, 300);
        assert_eq!(committed.inserted_rows.len(), 300);

        // Verify all 300 audit entries share the exact same batch_id and desktop/import_csv provenance.
        let (batch_count, distinct_batches, desktop_csv_count): (i64, i64, i64) = sqlx::query_as(
            r#"
            SELECT
                COUNT(*)::BIGINT,
                COUNT(DISTINCT batch_id)::BIGINT,
                COUNT(*) FILTER (WHERE actor_source = 'desktop' AND actor_detail = 'import_csv')::BIGINT
            FROM teabloom_meta.row_audit_log
            WHERE table_name = 'import_bulk' AND op = 'insert'
            "#,
        )
        .fetch_one(store.pool())
        .await
        .expect("query audit log");
        assert_eq!(batch_count, 300);
        assert_eq!(distinct_batches, 1);
        assert_eq!(desktop_csv_count, 300);

        // Single-transaction Undo via delete_rows_atomic.
        let ids: Vec<i64> = committed.inserted_rows.iter().map(|r| r.id).collect();
        let deleted = core
            .delete_rows_atomic(
                "import_bulk",
                &ids,
                ChildDeletePolicy::Cascade,
                "undo_batch_delete",
            )
            .await
            .expect("undo delete 300 rows");
        assert_eq!(deleted, 300);
        let (snap_after_undo, _, _) = core
            .load_evaluated_snapshot("import_bulk")
            .await
            .expect("load after undo");
        assert_eq!(snap_after_undo.total_rows(), 0);

        // Single-transaction Redo via restore_rows preserves original IDs.
        let restored = core
            .restore_rows("import_bulk", &committed.inserted_rows, &[])
            .await
            .expect("redo restore 300 rows");
        assert_eq!(restored.len(), 300);
        assert_eq!(restored[0].id, committed.inserted_rows[0].id);
        assert_eq!(restored[299].id, committed.inserted_rows[299].id);
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_import_rows_over_200_rolls_back_on_final_row_failure() {
    with_temp_db("import_300_rollback", |db_url| async move {
        let store = PgStore::connect(&db_url)
            .await
            .expect("connect")
            .with_audit_context(AuditContext::desktop());
        store.run_migrations().await.expect("migrations");
        let core = CoreService::from_store(store.clone(), FormulaEngine::new());

        let schema = core
            .create_table(&NewTableDef {
                name: "import_rollback".into(),
                display_name: "Import Rollback".into(),
                tree_enabled: false,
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

        // Enforce a DB-level CHECK constraint so row #300 fails inside PostgreSQL after earlier
        // 100-row multi-value INSERT chunks have already executed in the same transaction.
        sqlx::query("ALTER TABLE teabloom_data.\"import_rollback\" ADD CONSTRAINT chk_qty_nonneg CHECK (qty >= 0)")
            .execute(store.pool())
            .await
            .expect("add check constraint");

        let mut csv = String::from("title,qty\r\n");
        for i in 1..300 {
            csv.push_str(&format!("Row {i},{i}\r\n"));
        }
        csv.push_str("Final Failing Row,-1\r\n");

        let parsed = parse_import_bytes(csv.as_bytes(), DataFileFormat::Csv).expect("parse csv");
        let mapping = auto_map_columns(&schema, &parsed.headers, false);
        let plan = validate_and_plan_import(&schema, &parsed, &mapping)
            .plan
            .expect("valid pre-DB plan");

        let err = core
            .import_rows("import_rollback", &plan, DataFileFormat::Csv)
            .await;
        assert!(err.is_err(), "row #300 constraint violation must abort import");

        // Strict atomic rollback: 0 business rows AND 0 audit rows committed.
        let (snap, _, _) = core
            .load_evaluated_snapshot("import_rollback")
            .await
            .expect("load snapshot");
        assert_eq!(snap.total_rows(), 0);

        let audit_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::BIGINT FROM teabloom_meta.row_audit_log WHERE table_name = 'import_rollback'",
        )
        .fetch_one(store.pool())
        .await
        .expect("query audit count");
        assert_eq!(audit_count, 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_import_three_level_tree_out_of_order_and_rollup_formulas() {
    with_temp_db("import_tree_3lvl", |db_url| async move {
        let store = PgStore::connect(&db_url)
            .await
            .expect("connect")
            .with_audit_context(AuditContext::desktop());
        store.run_migrations().await.expect("migrations");
        let core = CoreService::from_store(store.clone(), FormulaEngine::new());

        let schema = core
            .create_table(&NewTableDef {
                name: "wbs_tree".into(),
                display_name: "WBS Tree".into(),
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
                        width_px: 220.0,
                    },
                    NewColumnDef {
                        name: "hours".into(),
                        display_name: "Hours".into(),
                        col_type: ColType::Integer,
                        is_formula: false,
                        formula_expr: None,
                        options: ColumnOptions::default(),
                        width_px: 100.0,
                    },
                    NewColumnDef {
                        name: "total_hours".into(),
                        display_name: "Total Hours".into(),
                        col_type: ColType::Formula,
                        is_formula: true,
                        formula_expr: Some(
                            "children.length > 0 ? children.reduce((s, c) => s + (c.total_hours || 0), 0) : (row.hours || 0)".into(),
                        ),
                        options: ColumnOptions::default(),
                        width_px: 110.0,
                    },
                ],
            })
            .await
            .expect("create tree table");

        // Seed 3-level tree: Root -> (Phase A -> [Task A1=3, Task A2=7], Phase B=5)
        let root = core
            .create_row_json("wbs_tree", json!({"title": "Root", "hours": 0}).as_object().unwrap(), None, Some(1000.0))
            .await
            .expect("root");
        let phase_a = core
            .create_row_json("wbs_tree", json!({"title": "Phase A", "hours": 0}).as_object().unwrap(), Some(root.id), Some(1000.0))
            .await
            .expect("phase a");
        let _phase_b = core
            .create_row_json("wbs_tree", json!({"title": "Phase B", "hours": 5}).as_object().unwrap(), Some(root.id), Some(2000.0))
            .await
            .expect("phase b");
        let _task_a1 = core
            .create_row_json("wbs_tree", json!({"title": "Task A1", "hours": 3}).as_object().unwrap(), Some(phase_a.id), Some(1000.0))
            .await
            .expect("task a1");
        let _task_a2 = core
            .create_row_json("wbs_tree", json!({"title": "Task A2", "hours": 7}).as_object().unwrap(), Some(phase_a.id), Some(2000.0))
            .await
            .expect("task a2");

        let (orig_snap, _, _) = core
            .load_evaluated_snapshot("wbs_tree")
            .await
            .expect("load evaluated tree");
        assert_eq!(
            orig_snap.cell_value_by_name(root.id, "total_hours"),
            &CellValue::Integer(15)
        );

        // Export JSON with hierarchy, then reorder so grandchildren & children appear before parents
        // while keeping sibling pairs (Task A1 before Task A2, Phase A before Phase B).
        let exported = export_snapshot_to_bytes(
            &orig_snap,
            &ExportOptions {
                format: DataFileFormat::Json,
                scope: ExportScope::AllRows,
                include_formulas: true,
                include_hierarchy: true,
                exclude_hidden_columns: false,
                visible_columns: Vec::new(),
                utf8_bom: false,
            },
        )
        .expect("export json");
        let arr: Vec<serde_json::Value> = serde_json::from_slice(&exported.bytes).unwrap();
        // Pre-order DFS: [0]=Root, [1]=Phase A, [2]=Task A1, [3]=Task A2, [4]=Phase B
        let shuffled = vec![
            arr[2].clone(),
            arr[3].clone(),
            arr[1].clone(),
            arr[4].clone(),
            arr[0].clone(),
        ];
        let parsed = parse_import_bytes(&serde_json::to_vec(&shuffled).unwrap(), DataFileFormat::Json)
            .expect("parse shuffled json");
        let mapping = auto_map_columns(&schema, &parsed.headers, true);
        let plan = validate_and_plan_import(&schema, &parsed, &mapping)
            .plan
            .expect("valid tree plan");

        let imported = core
            .import_rows("wbs_tree", &plan, DataFileFormat::Json)
            .await
            .expect("import out-of-order tree");
        assert_eq!(imported.inserted_count, 5);

        let (reloaded, _, _) = core
            .load_evaluated_snapshot("wbs_tree")
            .await
            .expect("reload tree");
        assert_eq!(reloaded.total_rows(), 10);

        let new_root = &imported.inserted_rows[0];
        let new_phase_a = &imported.inserted_rows[1];
        let new_phase_b = &imported.inserted_rows[2];
        let new_task_a1 = &imported.inserted_rows[3];
        let new_task_a2 = &imported.inserted_rows[4];

        // Non-colliding IDs & 100% preserved hierarchy + sibling order.
        assert_ne!(new_root.id, root.id);
        assert_eq!(new_root.parent_id, None);
        assert_eq!(new_phase_a.parent_id, Some(new_root.id));
        assert_eq!(new_phase_b.parent_id, Some(new_root.id));
        assert!(new_phase_a.sort_order < new_phase_b.sort_order);
        assert_eq!(new_task_a1.parent_id, Some(new_phase_a.id));
        assert_eq!(new_task_a2.parent_id, Some(new_phase_a.id));
        assert!(new_task_a1.sort_order < new_task_a2.sort_order);

        // QuickJS tree rollup formula matches original subtree identically.
        assert_eq!(
            reloaded.cell_value_by_name(new_phase_a.id, "total_hours"),
            &CellValue::Integer(10)
        );
        assert_eq!(
            reloaded.cell_value_by_name(new_root.id, "total_hours"),
            &CellValue::Integer(15)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_paste_rows_over_200_atomic_audit_and_undo_redo() {
    with_temp_db("paste_250_undo", |db_url| async move {
        let store = PgStore::connect(&db_url)
            .await
            .expect("connect")
            .with_audit_context(AuditContext::desktop());
        store.run_migrations().await.expect("migrations");
        let core = CoreService::from_store(store.clone(), FormulaEngine::new());

        let def = NewTableDef {
            name: "paste_bulk".to_string(),
            display_name: "Paste Bulk".to_string(),
            tree_enabled: true,
            primary_column_name: Some("title".to_string()),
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
                    name: "double_qty".into(),
                    display_name: "Double Qty".into(),
                    col_type: ColType::Formula,
                    is_formula: true,
                    formula_expr: Some("row.qty * 2".into()),
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                },
            ],
        };
        let _schema = store.create_table(&def).await.expect("create paste_bulk");

        // Seed 5 existing rows to be overwritten while 245 more overflow as new root rows (250 total > 200).
        for i in 1..=5 {
            core.create_row_json(
                "paste_bulk",
                serde_json::json!({ "title": format!("Orig-{i}"), "qty": i })
                    .as_object()
                    .unwrap(),
                None,
                None,
            )
            .await
            .expect("seed row");
        }

        let (snap_before, _, _) = core
            .load_evaluated_snapshot("paste_bulk")
            .await
            .expect("load initial snapshot");
        assert_eq!(snap_before.total_rows(), 5);

        let tsv_lines: Vec<String> = (1..=250)
            .map(|i| format!("Pasted-{i}\t{}", i * 10))
            .collect();
        let parsed = teabloom_core::parse_tsv_clipboard(&tsv_lines.join("\n")).expect("parse tsv");
        let visible_cols = vec![
            "title".to_string(),
            "qty".to_string(),
            "double_qty".to_string(),
        ];
        let report = teabloom_core::validate_and_plan_tsv_paste(
            &snap_before,
            &visible_cols,
            &parsed,
            teabloom_core::PasteTargetMode::OverwriteFromAnchor {
                anchor_row_ix: 0,
                start_col_idx: 0,
            },
        );
        let plan = report.plan.expect("valid 250-row paste plan");
        assert_eq!(plan.updates.len(), 5);
        assert_eq!(plan.inserts.len(), 245);

        let committed = core
            .paste_rows("paste_bulk", &plan)
            .await
            .expect("atomic 250-row paste");
        assert_eq!(committed.updated_rows.len(), 5);
        assert_eq!(committed.inserted_rows.len(), 245);

        let (snap_after, _, _) = core
            .load_evaluated_snapshot("paste_bulk")
            .await
            .expect("reload after paste");
        assert_eq!(snap_after.total_rows(), 250);
        let first_id = committed.updated_rows[0].id;
        assert_eq!(
            snap_after.cell_value_by_name(first_id, "double_qty"),
            &CellValue::Integer(20)
        );

        // Verify shared batch_id + actor_detail = 'paste_tsv' in audit log
        let audits = core
            .list_table_recent_audit("paste_bulk", None, 200, 0)
            .await
            .expect("list audit");
        let paste_audits: Vec<_> = audits
            .iter()
            .filter(|a| a.actor_detail.as_deref() == Some("paste_tsv"))
            .collect();
        assert!(!paste_audits.is_empty());
        assert!(
            paste_audits
                .iter()
                .all(|a| a.batch_id.as_deref() == Some(committed.batch_id.as_str()))
        );

        // Single-transaction Undo restores original 5 rows and deletes 245 inserted rows
        let undo_updates: Vec<_> = plan
            .updates
            .iter()
            .map(|u| (u.row_id, u.old_values.clone()))
            .collect();
        let inserted_ids: Vec<_> = committed.inserted_rows.iter().map(|r| r.id).collect();
        let undone = core
            .apply_paste_undo_redo(
                "paste_bulk",
                &undo_updates,
                &inserted_ids,
                &[],
                "undo_paste_tsv",
            )
            .await
            .expect("atomic undo paste");
        assert_eq!(undone.updated_rows.len(), 5);
        assert_eq!(undone.deleted_count, 245);

        let (snap_undone, _, _) = core
            .load_evaluated_snapshot("paste_bulk")
            .await
            .expect("reload after undo");
        assert_eq!(snap_undone.total_rows(), 5);
        assert_eq!(
            snap_undone.cell_value_by_name(first_id, "title"),
            &CellValue::Text("Orig-1".to_string())
        );

        // Single-transaction Redo reapplies updates and restores 245 rows with original IDs
        let redo_updates: Vec<_> = plan
            .updates
            .iter()
            .map(|u| (u.row_id, u.patch.clone()))
            .collect();
        let redone = core
            .apply_paste_undo_redo(
                "paste_bulk",
                &redo_updates,
                &[],
                &committed.inserted_rows,
                "redo_paste_tsv",
            )
            .await
            .expect("atomic redo paste");
        assert_eq!(redone.updated_rows.len(), 5);
        assert_eq!(redone.restored_rows.len(), 245);
        assert_eq!(redone.restored_rows[0].id, committed.inserted_rows[0].id);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_paste_rows_rolls_back_all_on_version_conflict() {
    with_temp_db("paste_conflict_rb", |db_url| async move {
        let store = PgStore::connect(&db_url)
            .await
            .expect("connect")
            .with_audit_context(AuditContext::desktop());
        store.run_migrations().await.expect("migrations");
        let core = CoreService::from_store(store.clone(), FormulaEngine::new());

        let def = NewTableDef {
            name: "paste_conflict".to_string(),
            display_name: "Paste Conflict".to_string(),
            tree_enabled: false,
            primary_column_name: Some("title".to_string()),
            columns: vec![NewColumnDef {
                name: "title".into(),
                display_name: "Title".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 200.0,
            }],
        };
        let schema = store
            .create_table(&def)
            .await
            .expect("create paste_conflict");
        let r1 = core
            .create_row_json(
                "paste_conflict",
                serde_json::json!({ "title": "Row1" }).as_object().unwrap(),
                None,
                None,
            )
            .await
            .expect("insert r1");
        let r2 = core
            .create_row_json(
                "paste_conflict",
                serde_json::json!({ "title": "Row2" }).as_object().unwrap(),
                None,
                None,
            )
            .await
            .expect("insert r2");

        let (snap, _, _) = core
            .load_evaluated_snapshot("paste_conflict")
            .await
            .expect("load snapshot");

        // Concurrent update bumps r2's row_version behind the snapshot's back.
        store
            .update_row(
                &schema,
                r2.id,
                &BTreeMap::from([("title".to_string(), CellValue::Text("Concurrent".to_string()))]),
                r2.row_version,
            )
            .await
            .expect("concurrent update");

        let parsed = teabloom_core::parse_tsv_clipboard("New1\nNew2\nNew3").unwrap();
        let report = teabloom_core::validate_and_plan_tsv_paste(
            &snap,
            &["title".to_string()],
            &parsed,
            teabloom_core::PasteTargetMode::OverwriteFromAnchor {
                anchor_row_ix: 0,
                start_col_idx: 0,
            },
        );
        let plan = report.plan.expect("valid plan");
        let err = core
            .paste_rows("paste_conflict", &plan)
            .await
            .expect_err("must fail with VersionConflict");
        assert!(matches!(err, CoreError::VersionConflict { .. }));

        // Verify 0 updates on r1 and 0 inserts committed (full rollback).
        let (reloaded, _, _) = core
            .load_evaluated_snapshot("paste_conflict")
            .await
            .expect("reload after rollback");
        assert_eq!(reloaded.total_rows(), 2);
        assert_eq!(
            reloaded.cell_value_by_name(r1.id, "title"),
            &CellValue::Text("Row1".to_string())
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_drop_column_prunes_view_configs_and_handles_formula_refs() {
    use teabloom_core::{
        FilterCombinator, FilterGroup, FilterOp, FilterRule, GroupAggOp, GroupByConfig,
        KanbanViewConfig, SelectOption, SortDirection, SortSpec,
    };

    with_temp_db("drop_col_views", |db_url| async move {
        let store = PgStore::connect(&db_url).await.expect("connect");
        store.run_migrations().await.expect("migrations");
        let core = CoreService::from_store(store, FormulaEngine::new());

        let def = NewTableDef {
            name: "tasks_drop".to_string(),
            display_name: "Tasks Drop".to_string(),
            tree_enabled: true,
            primary_column_name: Some("title".to_string()),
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
                    name: "status".into(),
                    display_name: "Status".into(),
                    col_type: ColType::SingleSelect,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions {
                        choices: vec![
                            SelectOption::new("Todo", Some("slate")),
                            SelectOption::new("Done", Some("green")),
                        ],
                        ..Default::default()
                    },
                    width_px: 120.0,
                },
                NewColumnDef {
                    name: "hours".into(),
                    display_name: "Hours".into(),
                    col_type: ColType::Number,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 100.0,
                },
                NewColumnDef {
                    name: "double_hours".into(),
                    display_name: "Double Hours".into(),
                    col_type: ColType::Formula,
                    is_formula: true,
                    formula_expr: Some("(row.hours || 0) * 2".into()),
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                },
            ],
        };
        core.create_table(&def).await.expect("create table");

        let mut row_vals = Map::new();
        row_vals.insert("title".into(), json!("Task 1"));
        row_vals.insert("status".into(), json!("Todo"));
        row_vals.insert("hours".into(), json!(3.5));
        let created = core
            .create_row_json("tasks_drop", &row_vals, None, None)
            .await
            .expect("create row");

        // Create a view referencing `status` and `hours` across sort, filters, group_by, widths, and kanban.
        let view_cfg = ViewConfig {
            sort: Some(SortSpec {
                column_name: "status".to_string(),
                direction: SortDirection::Ascending,
            }),
            hidden_columns: vec!["status".to_string()],
            column_order: vec![
                "title".to_string(),
                "status".to_string(),
                "hours".to_string(),
            ],
            column_widths: BTreeMap::from([
                ("status".to_string(), 150.0),
                ("title".to_string(), 220.0),
            ]),
            filters: Some(FilterGroup {
                combinator: FilterCombinator::And,
                rules: vec![FilterRule {
                    column: "status".to_string(),
                    op: FilterOp::Eq,
                    value: Some(json!("Todo")),
                    value_end: None,
                }],
            }),
            group_by: Some(GroupByConfig {
                column: "status".to_string(),
                aggregations: BTreeMap::from([("hours".to_string(), GroupAggOp::Sum)]),
            }),
            kanban: Some(KanbanViewConfig {
                group_by_column: "status".to_string(),
                card_columns: vec!["status".to_string(), "hours".to_string()],
                hide_empty_lanes: false,
            }),
            ..Default::default()
        };
        let created_view = core
            .create_view("tasks_drop", "Status Board", ViewType::Kanban, &view_cfg)
            .await
            .expect("create view");

        // Drop `status` and verify view config was atomically pruned in PostgreSQL.
        core.drop_column("tasks_drop", "status")
            .await
            .expect("drop status");

        let views = core.list_views("tasks_drop").await.expect("list views");
        let pruned = views
            .iter()
            .find(|v| v.id == created_view.id)
            .expect("view exists");
        assert!(pruned.config.sort.is_none());
        assert!(pruned.config.hidden_columns.is_empty());
        assert_eq!(pruned.config.column_order, vec!["title", "hours"]);
        assert!(!pruned.config.column_widths.contains_key("status"));
        assert!(pruned.config.filters.is_none());
        assert!(pruned.config.group_by.is_none());
        let kb = pruned.config.kanban.as_ref().expect("kanban config");
        assert!(kb.group_by_column.is_empty());
        assert_eq!(kb.card_columns, vec!["hours"]);

        // Drop `hours` (referenced by formula `double_hours`) and verify snapshot reloads & evaluates cleanly.
        core.drop_column("tasks_drop", "hours")
            .await
            .expect("drop hours");
        let (snap, _, _) = core
            .load_evaluated_snapshot("tasks_drop")
            .await
            .expect("reload after dropping referenced column");
        assert!(snap.schema.column_by_name("hours").is_none());
        assert_eq!(
            snap.cell_value_by_name(created.id, "double_hours"),
            &CellValue::Integer(0)
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "Requires TEABLOOM_TEST_ADMIN_URL"]
async fn pg_column_type_alter_cached_plan_and_safe_conversion() {
    use chrono::NaiveDate;
    use teabloom_core::ColumnUpdatePatch;

    with_temp_db("col_alter_plan", |db_url| async move {
        let core = connect_and_init(&db_url).await;

        let col = |name: &str, display_name: &str, col_type: ColType| NewColumnDef {
            name: name.into(),
            display_name: display_name.into(),
            col_type,
            is_formula: false,
            formula_expr: None,
            options: ColumnOptions::default(),
            width_px: 140.0,
        };
        let def = NewTableDef {
            name: "alter_plan_tasks".into(),
            display_name: "Alter Plan Tasks".into(),
            tree_enabled: true,
            primary_column_name: Some("title".into()),
            columns: vec![
                col("title", "Title", ColType::Text),
                col("estimate_hours", "Estimate Hours", ColType::Number),
                col("due_text", "Due Text", ColType::Text),
                col("count_text", "Count Text", ColType::Text),
                col("score_text", "Score Text", ColType::Text),
                col("flag_text", "Flag Text", ColType::Text),
            ],
        };
        core.create_table(&def).await.expect("create table");

        // Insert rows with mixed valid and unparseable values across all target types.
        let r1 = core
            .create_row_json(
                "alter_plan_tasks",
                &Map::from_iter([
                    ("title".into(), json!("Row 1")),
                    ("estimate_hours".into(), json!(2.5)),
                    ("due_text".into(), json!("2026-04-17")),
                    ("count_text".into(), json!("42")),
                    ("score_text".into(), json!("12.75")),
                    ("flag_text".into(), json!("yes")),
                ]),
                None,
                None,
            )
            .await
            .expect("create r1");

        let r2 = core
            .create_row_json(
                "alter_plan_tasks",
                &Map::from_iter([
                    ("title".into(), json!("Row 2")),
                    ("estimate_hours".into(), json!(8.0)),
                    ("due_text".into(), json!("2026-02-31")), // invalid Gregorian date
                    ("count_text".into(), json!("not-a-number")),
                    ("score_text".into(), json!("abc")),
                    ("flag_text".into(), json!("maybe")),
                ]),
                None,
                None,
            )
            .await
            .expect("create r2");

        let r3 = core
            .create_row_json(
                "alter_plan_tasks",
                &Map::from_iter([
                    ("title".into(), json!("Row 3")),
                    ("due_text".into(), json!("2024-02-29")), // valid leap day
                    ("count_text".into(), json!("#-17")),
                    ("score_text".into(), json!("1.5e2")),
                    ("flag_text".into(), json!("off")),
                ]),
                None,
                None,
            )
            .await
            .expect("create r3");

        let r4 = core
            .create_row_json(
                "alter_plan_tasks",
                &Map::from_iter([
                    ("title".into(), json!("Row 4")),
                    ("estimate_hours".into(), json!(0.0)),
                    ("due_text".into(), json!("2025-02-29")), // non-leap year Feb 29
                    ("count_text".into(), json!("999999999999999999999999")),
                    ("score_text".into(), json!("1e500")),
                    ("flag_text".into(), json!("false")),
                ]),
                None,
                None,
            )
            .await
            .expect("create r4");

        // Warm up the same PgStore connection pool with repeated load_table + row writes
        // (historically this populated sqlx's prepared statement cache and triggered
        // `cached plan must not change result type` after ALTER COLUMN TYPE).
        for _ in 0..8 {
            let (snap, _, _) = core
                .load_evaluated_snapshot("alter_plan_tasks")
                .await
                .expect("warmup load");
            assert_eq!(snap.total_rows(), 4);
        }
        let r1_updated = core
            .update_row_json(
                "alter_plan_tasks",
                r1.id,
                &Map::from_iter([("estimate_hours".into(), json!(4.5))]),
                Some(r1.row_version),
            )
            .await
            .expect("warmup update row");

        // 1) Number -> Date on non-null values (e.g. 4.5, 8.0, 0.0): must succeed with zero
        //    `cached plan` error and clear all unparseable values to NULL.
        core.update_column(
            "alter_plan_tasks",
            "estimate_hours",
            &ColumnUpdatePatch {
                col_type: Some(ColType::Date),
                ..Default::default()
            },
        )
        .await
        .expect("alter estimate_hours Number -> Date");

        let (snap, _, _) = core
            .load_evaluated_snapshot("alter_plan_tasks")
            .await
            .expect("load_table immediately after Number -> Date");
        for rid in [r1.id, r2.id, r3.id, r4.id] {
            assert_eq!(
                snap.cell_value_by_name(rid, "estimate_hours"),
                &CellValue::Null
            );
        }

        // Write a real Date value and create a new row immediately after ALTER to verify
        // PL/pgSQL audit/notify triggers and subsequent queries stay healthy on the same pool.
        let r1_after_date = core
            .update_row_json(
                "alter_plan_tasks",
                r1.id,
                &Map::from_iter([("estimate_hours".into(), json!("2026-05-01"))]),
                Some(r1_updated.row_version),
            )
            .await
            .expect("update row with Date after Number -> Date");
        assert_eq!(
            r1_after_date.values.get("estimate_hours"),
            Some(&CellValue::Date(
                NaiveDate::from_ymd_opt(2026, 5, 1).unwrap()
            ))
        );

        // 2) Text -> Date (valid date, valid leap day, invalid Gregorian dates -> NULL).
        core.update_column(
            "alter_plan_tasks",
            "due_text",
            &ColumnUpdatePatch {
                col_type: Some(ColType::Date),
                ..Default::default()
            },
        )
        .await
        .expect("alter due_text Text -> Date");

        let (snap, _, _) = core
            .load_evaluated_snapshot("alter_plan_tasks")
            .await
            .expect("load_table immediately after Text -> Date");
        assert_eq!(
            snap.cell_value_by_name(r1.id, "due_text"),
            &CellValue::Date(NaiveDate::from_ymd_opt(2026, 4, 17).unwrap())
        );
        assert_eq!(snap.cell_value_by_name(r2.id, "due_text"), &CellValue::Null);
        assert_eq!(
            snap.cell_value_by_name(r3.id, "due_text"),
            &CellValue::Date(NaiveDate::from_ymd_opt(2024, 2, 29).unwrap())
        );
        assert_eq!(snap.cell_value_by_name(r4.id, "due_text"), &CellValue::Null);

        // 3) Text -> Integer (valid, #-17, non-numeric, bigint overflow).
        core.update_column(
            "alter_plan_tasks",
            "count_text",
            &ColumnUpdatePatch {
                col_type: Some(ColType::Integer),
                ..Default::default()
            },
        )
        .await
        .expect("alter count_text Text -> Integer");

        let (snap, _, _) = core
            .load_evaluated_snapshot("alter_plan_tasks")
            .await
            .expect("load_table immediately after Text -> Integer");
        assert_eq!(
            snap.cell_value_by_name(r1.id, "count_text"),
            &CellValue::Integer(42)
        );
        assert_eq!(
            snap.cell_value_by_name(r2.id, "count_text"),
            &CellValue::Null
        );
        assert_eq!(
            snap.cell_value_by_name(r3.id, "count_text"),
            &CellValue::Integer(-17)
        );
        assert_eq!(
            snap.cell_value_by_name(r4.id, "count_text"),
            &CellValue::Null
        );

        // 4) Text -> Number (valid float, scientific notation, invalid text, overflow).
        core.update_column(
            "alter_plan_tasks",
            "score_text",
            &ColumnUpdatePatch {
                col_type: Some(ColType::Number),
                ..Default::default()
            },
        )
        .await
        .expect("alter score_text Text -> Number");

        let (snap, _, _) = core
            .load_evaluated_snapshot("alter_plan_tasks")
            .await
            .expect("load_table immediately after Text -> Number");
        assert_eq!(
            snap.cell_value_by_name(r1.id, "score_text"),
            &CellValue::Number(12.75)
        );
        assert_eq!(
            snap.cell_value_by_name(r2.id, "score_text"),
            &CellValue::Null
        );
        assert_eq!(
            snap.cell_value_by_name(r3.id, "score_text"),
            &CellValue::Number(150.0)
        );
        assert_eq!(
            snap.cell_value_by_name(r4.id, "score_text"),
            &CellValue::Null
        );

        // 5) Text -> Boolean (yes/off/false valid, "maybe" -> NULL).
        core.update_column(
            "alter_plan_tasks",
            "flag_text",
            &ColumnUpdatePatch {
                col_type: Some(ColType::Boolean),
                ..Default::default()
            },
        )
        .await
        .expect("alter flag_text Text -> Boolean");

        let (snap, _, _) = core
            .load_evaluated_snapshot("alter_plan_tasks")
            .await
            .expect("load_table immediately after Text -> Boolean");
        assert_eq!(
            snap.cell_value_by_name(r1.id, "flag_text"),
            &CellValue::Boolean(true)
        );
        assert_eq!(
            snap.cell_value_by_name(r2.id, "flag_text"),
            &CellValue::Null
        );
        assert_eq!(
            snap.cell_value_by_name(r3.id, "flag_text"),
            &CellValue::Boolean(false)
        );
        assert_eq!(
            snap.cell_value_by_name(r4.id, "flag_text"),
            &CellValue::Boolean(false)
        );

        // 6) Chained alter on the same column: Date -> Number -> Integer, verifying
        //    load_table & row write stay clean on the same pool.
        core.update_column(
            "alter_plan_tasks",
            "estimate_hours",
            &ColumnUpdatePatch {
                col_type: Some(ColType::Number),
                ..Default::default()
            },
        )
        .await
        .expect("alter estimate_hours Date -> Number");
        let (snap, _, _) = core
            .load_evaluated_snapshot("alter_plan_tasks")
            .await
            .expect("load_table after Date -> Number");
        assert_eq!(
            snap.cell_value_by_name(r1.id, "estimate_hours"),
            &CellValue::Null
        );

        let r1_num = core
            .update_row_json(
                "alter_plan_tasks",
                r1.id,
                &Map::from_iter([("estimate_hours".into(), json!(6.6))]),
                Some(r1_after_date.row_version),
            )
            .await
            .expect("update estimate_hours as Number");
        assert_eq!(
            r1_num.values.get("estimate_hours"),
            Some(&CellValue::Number(6.6))
        );

        core.update_column(
            "alter_plan_tasks",
            "estimate_hours",
            &ColumnUpdatePatch {
                col_type: Some(ColType::Integer),
                ..Default::default()
            },
        )
        .await
        .expect("alter estimate_hours Number -> Integer");
        let (snap, _, _) = core
            .load_evaluated_snapshot("alter_plan_tasks")
            .await
            .expect("load_table after Number -> Integer");
        assert_eq!(
            snap.cell_value_by_name(r1.id, "estimate_hours"),
            &CellValue::Integer(7)
        );

        // Confirm audit log captured the post-alter row updates cleanly.
        let history = core
            .list_row_history("alter_plan_tasks", r1.id, 10, 0)
            .await
            .expect("list row history");
        assert!(history.len() >= 3);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires live PostgreSQL via TEABLOOM_TEST_ADMIN_URL"]
async fn pg_reorder_views_atomic_locked_and_distinct_notify() {
    with_temp_db("reorder_views", |db_url| async move {
        let store = PgStore::connect(&db_url).await.expect("connect pg store");
        let core = CoreService::from_store(store.clone(), FormulaEngine::new());
        core.create_table(&NewTableDef {
            name: "pg_reorder_tbl".into(),
            display_name: "PG Reorder".into(),
            tree_enabled: true,
            primary_column_name: Some("title".into()),
            columns: vec![NewColumnDef {
                name: "title".into(),
                display_name: "Title".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: Default::default(),
                width_px: 180.0,
            }],
        })
        .await
        .expect("create pg_reorder_tbl");

        let v1 = core.list_views("pg_reorder_tbl").await.unwrap()[0].clone();
        let v2 = core
            .create_view(
                "pg_reorder_tbl",
                "Board",
                ViewType::Grid,
                &ViewConfig::default(),
            )
            .await
            .unwrap();
        let v3 = core
            .create_view(
                "pg_reorder_tbl",
                "Locked",
                ViewType::TreeGrid,
                &ViewConfig {
                    locked: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Capture v1 updated_at before reordering only v2 and v3.
        let v1_updated_before: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT updated_at FROM teabloom_meta.views WHERE id = $1")
                .bind(v1.id)
                .fetch_one(store.pool())
                .await
                .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        // Swap v2 and v3 while keeping v1 at position 0 (including locked v3).
        let reordered = core
            .reorder_views("pg_reorder_tbl", &[v1.id, v3.id, v2.id])
            .await
            .expect("reorder_views should succeed for locked view");
        assert_eq!(
            reordered.iter().map(|v| (v.id, v.position)).collect::<Vec<_>>(),
            vec![(v1.id, 0), (v3.id, 1), (v2.id, 2)]
        );

        // v1 stayed at position 0 so WHERE position IS DISTINCT FROM $1 must NOT touch v1.
        let v1_updated_after: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("SELECT updated_at FROM teabloom_meta.views WHERE id = $1")
                .bind(v1.id)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(
            v1_updated_before, v1_updated_after,
            "unchanged view row must not be updated to avoid spurious notify trigger"
        );

        // Duplicate / missing / extra IDs must fail atomically and preserve [v1, v3, v2].
        assert!(core
            .reorder_views("pg_reorder_tbl", &[v1.id, v1.id, v2.id])
            .await
            .is_err());
        assert!(core
            .reorder_views("pg_reorder_tbl", &[v1.id, v3.id])
            .await
            .is_err());
        assert!(core
            .reorder_views("pg_reorder_tbl", &[v1.id, v3.id, v2.id, 999_999])
            .await
            .is_err());

        let listed = core.list_views("pg_reorder_tbl").await.unwrap();
        assert_eq!(
            listed.iter().map(|v| v.id).collect::<Vec<_>>(),
            vec![v1.id, v3.id, v2.id]
        );
    })
    .await;
}
