use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, json};
use sqlx::postgres::PgPoolOptions;

use teabloom_core::{
    CachedManifest, CellValue, ChildDeletePolicy, ColType, ColumnOptions, CoreError, CoreService,
    DiskCache, FormulaEngine, NewColumnDef, NewTableDef, PgStore, RealtimeEvent, WidgetLink,
    WidgetLinkKind, cache_key_for_database_url, quote_ident, spawn_change_listener,
    validate_table_name,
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
    Arc::new(CoreService::new(store, FormulaEngine::new()))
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
        .store()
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
        core.store().seed_sample_tables().await.expect("seed");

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
        core.store().seed_sample_tables().await.expect("seed");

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
            .store()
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
            .store()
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
        core.store().seed_sample_tables().await.expect("seed");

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
            .store()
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
            core.store()
                .fetch_row_by_id(&schema, c.id)
                .await
                .expect("check C gone")
                .is_none()
        );
        assert!(
            core.store()
                .fetch_row_by_id(&schema, d.id)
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
        core.store().seed_sample_tables().await.expect("seed");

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
            .store()
            .save_page_layout("default_workspace", &layout_v1)
            .await
            .expect("save page layout v1");
        assert_eq!(saved1.dock_state_json, layout_v1);

        let layout_v2 = json!({ "version": 2, "panels": ["tree_grid", "detail_card", "summary_bar"] });
        let saved2 = core
            .store()
            .save_page_layout("default_workspace", &layout_v2)
            .await
            .expect("upsert page layout v2");
        assert_eq!(saved2.id, saved1.id, "ON CONFLICT (name) should update in place");

        let loaded = core
            .store()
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
            .store()
            .replace_widget_links(loaded.id, &links)
            .await
            .expect("replace_widget_links");
        assert_eq!(saved_links.len(), 1);
        let listed = core
            .store()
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
            .store()
            .seed_stress_table("inventory_bench_10k", 10_000)
            .await
            .expect("seed 10k rows");
        let seed_ms = t_seed.elapsed().as_millis();
        assert_eq!(inserted, 10_000);

        // Second call is a no-op
        let again = core
            .store()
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
        core.store().seed_sample_tables().await.expect("seed");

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
        core.store()
            .create_table(&new_def)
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
        core.store().seed_sample_tables().await.expect("seed");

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
        core.store()
            .create_table(&empty_def)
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
