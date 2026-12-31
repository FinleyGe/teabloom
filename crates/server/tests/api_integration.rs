use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use teabloom_core::protocol::{
    AddColumnRequest, AdjustNumericRequest, AuditEntriesResponse, AuditEntryResponse,
    BatchWriteRowsRequest, BatchWriteRowsResponse, ColumnSchemaResponse, CreateRowRequest,
    CreateTableRequest, CreateViewRequest, DeleteFormulaColumnResponse, DeleteRowsResponse,
    EvaluateFormulasRequest, EvaluateFormulasResponse, FetchRowResponse, FetchRowsByIdsRequest,
    FetchRowsResponse, ImportRowsAtomicRequest, ImportRowsAtomicResponse, ListTablesResponse,
    ListViewsResponse, ListWidgetLinksResponse, LoadPageLayoutResponse, MoveNodeRequest,
    PreviewFormulaRequest, PreviewFormulaResponse, QuerySubtreeIdsResponse,
    ReplaceWidgetLinksRequest, RollbackRowRequest, RollbackRowResponse, RowResponse,
    SavePageLayoutRequest, SavePageLayoutResponse, SeedSampleTablesResponse, TableSchemaResponse,
    TableSnapshotResponse, UpdateColumnRequest, UpdateRowRequest, UpdateTableMetaRequest,
    UpdateViewRequest, UpsertFormulaColumnRequest, ViewResponse,
};
use teabloom_core::{
    ApiError, ApiErrorCode, AuditContext, BatchRowOp, CellValue, ChangeSubscriber,
    ChildDeletePolicy, ColType, ColumnOptions, ColumnUpdatePatch, CoreError, EVENTS_PATH,
    HEALTH_PATH, HealthResponse, ImportCommitPlan, InMemoryStore, NewColumnDef, NewTableDef,
    PlannedImportRow, RealtimeEvent, RemoteHttpStore, RemoteStoreConfig, SqliteStore, SseEvent,
    StoreKind, TeabloomConfig, ViewConfig, ViewType, WidgetLink, WidgetLinkKind, WorkspaceStore,
};
use teabloom_server::{build_app_state_from_store, build_mcp_config, build_router};
use tower::ServiceExt;

fn test_bind_addr() -> SocketAddr {
    "127.0.0.1:8788".parse().unwrap()
}

fn build_in_memory_app() -> axum::Router {
    let store = Arc::new(
        InMemoryStore::with_sample_tables()
            .with_audit_context(AuditContext::desktop_with_actor(Some("TestUser"))),
    );
    let state = build_app_state_from_store(store)
        .expect("build in-memory app state")
        .with_sse_heartbeat_interval(Duration::from_millis(60));
    build_router(state, build_mcp_config(test_bind_addr()))
}

async fn send_json<T: DeserializeOwned>(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, T) {
    let mut builder = Request::builder().method(method).uri(uri);
    let req_body = if let Some(val) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&val).unwrap())
    } else {
        Body::empty()
    };
    let req = builder.body(req_body).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: T = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "failed to decode response JSON for {uri} (status {status}): {e}; raw={}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, parsed)
}

async fn send_empty(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> StatusCode {
    let mut builder = Request::builder().method(method).uri(uri);
    let req_body = if let Some(val) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&val).unwrap())
    } else {
        Body::empty()
    };
    let req = builder.body(req_body).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    resp.status()
}

#[tokio::test]
async fn healthz_and_table_column_formula_lifecycle() {
    let app = build_in_memory_app();

    // /healthz
    let (status, health): (StatusCode, HealthResponse) =
        send_json(&app, Method::GET, HEALTH_PATH, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health.status, "ok");
    assert_eq!(health.store_kind, StoreKind::InMemory);

    // List sample tables
    let (status, list): (StatusCode, ListTablesResponse) =
        send_json(&app, Method::GET, "/api/v1/tables", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(list.tables.iter().any(|t| t.name == "todos"));

    // Create a new table
    let create_req = CreateTableRequest {
        def: NewTableDef {
            name: "orders".into(),
            display_name: "Orders".into(),
            tree_enabled: true,
            primary_column_name: Some("item".into()),
            columns: vec![
                NewColumnDef {
                    name: "item".into(),
                    display_name: "Item".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 180.0,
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
        },
    };
    let (status, created): (StatusCode, TableSchemaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables",
        Some(serde_json::to_value(&create_req).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created.schema.name, "orders");

    // Update table meta
    let status = send_empty(
        &app,
        Method::PATCH,
        "/api/v1/tables/orders",
        Some(
            serde_json::to_value(UpdateTableMetaRequest {
                display_name: "Customer Orders".into(),
                tree_enabled: true,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Add & update column
    let (status, price_col): (StatusCode, ColumnSchemaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/orders/columns",
        Some(
            serde_json::to_value(AddColumnRequest {
                def: NewColumnDef {
                    name: "unit_price".into(),
                    display_name: "Unit Price".into(),
                    col_type: ColType::Number,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                },
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(price_col.name, "unit_price");

    let (status, updated_col): (StatusCode, ColumnSchemaResponse) = send_json(
        &app,
        Method::PATCH,
        "/api/v1/tables/orders/columns/unit_price",
        Some(
            serde_json::to_value(UpdateColumnRequest {
                patch: ColumnUpdatePatch {
                    display_name: Some("Price".into()),
                    width_px: Some(140.0),
                    ..Default::default()
                },
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated_col.display_name, "Price");

    // Create a row and test formula preview + upsert + evaluate + snapshot
    let mut vals = BTreeMap::new();
    vals.insert("item".into(), CellValue::Text("Oolong".into()));
    vals.insert("qty".into(), CellValue::Integer(4));
    vals.insert("unit_price".into(), CellValue::Number(12.5));
    let (status, row): (StatusCode, RowResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/orders/rows",
        Some(
            serde_json::to_value(CreateRowRequest {
                values: vals,
                parent_id: None,
                sort_order: 1000.0,
                audit: None,
                local_date: None,
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, preview): (StatusCode, PreviewFormulaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/orders/formulas/preview",
        Some(
            serde_json::to_value(PreviewFormulaRequest {
                col_name: "line_total".into(),
                display_name: "Line Total".into(),
                formula_expr: "(row.qty || 0) * (row.unit_price || 0)".into(),
                unit: Some("USD".into()),
                sample_limit: Some(5),
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview.samples.len(), 1);
    assert_eq!(preview.samples[0].1, CellValue::Integer(50));

    let (status, formula_col): (StatusCode, ColumnSchemaResponse) = send_json(
        &app,
        Method::PUT,
        "/api/v1/tables/orders/formulas/line_total",
        Some(
            serde_json::to_value(UpsertFormulaColumnRequest {
                col_name: "line_total".into(),
                display_name: "Line Total".into(),
                formula_expr: "(row.qty || 0) * (row.unit_price || 0)".into(),
                unit: Some("USD".into()),
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(formula_col.is_formula);

    // Mismatched path vs body col_name returns 400 InvalidValue
    let (status, mismatch_err): (StatusCode, ApiError) = send_json(
        &app,
        Method::PUT,
        "/api/v1/tables/orders/formulas/other_col",
        Some(
            serde_json::to_value(UpsertFormulaColumnRequest {
                col_name: "line_total".into(),
                display_name: "Line Total".into(),
                formula_expr: "(row.qty || 0)".into(),
                unit: None,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(mismatch_err.code, ApiErrorCode::InvalidValue);

    let (status, eval): (StatusCode, EvaluateFormulasResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/orders/formulas/evaluate",
        Some(
            serde_json::to_value(EvaluateFormulasRequest {
                row_ids: vec![row.id],
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        eval.computed
            .get(&row.id)
            .and_then(|m| m.get("line_total")),
        Some(&CellValue::Integer(50))
    );

    let (status, snap): (StatusCode, TableSnapshotResponse) =
        send_json(&app, Method::GET, "/api/v1/tables/orders/snapshot", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snap.rows.len(), 1);
    assert_eq!(
        snap.computed
            .get(&row.id)
            .and_then(|m| m.get("line_total")),
        Some(&CellValue::Integer(50))
    );

    // Delete formula column, drop physical column, drop table
    let (status, del_f): (StatusCode, DeleteFormulaColumnResponse) = send_json(
        &app,
        Method::DELETE,
        "/api/v1/tables/orders/formulas/line_total",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(del_f.deleted);

    assert_eq!(
        send_empty(
            &app,
            Method::DELETE,
            "/api/v1/tables/orders/columns/unit_price",
            None
        )
        .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send_empty(&app, Method::DELETE, "/api/v1/tables/orders", None).await,
        StatusCode::NO_CONTENT
    );

    // Unknown table returns 404 UnknownTable
    let (status, err): (StatusCode, ApiError) =
        send_json(&app, Method::GET, "/api/v1/tables/orders/schema", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err.code, ApiErrorCode::UnknownTable);
}

#[tokio::test]
async fn row_crud_optimistic_lock_conflict_tree_ops_and_views_and_pages() {
    let app = build_in_memory_app();

    // Create parent and child rows in `todos`
    let mut parent_vals = BTreeMap::new();
    parent_vals.insert("title".into(), CellValue::Text("Root Task".into()));
    parent_vals.insert("estimate_hours".into(), CellValue::Number(2.0));
    let (status, parent): (StatusCode, RowResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/todos/rows",
        Some(
            serde_json::to_value(CreateRowRequest {
                values: parent_vals,
                parent_id: None,
                sort_order: 9999.0,
                audit: None,
                local_date: None,
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let mut child_vals = BTreeMap::new();
    child_vals.insert("title".into(), CellValue::Text("Child Task".into()));
    let (status, child): (StatusCode, RowResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/todos/rows",
        Some(
            serde_json::to_value(CreateRowRequest {
                values: child_vals,
                parent_id: Some(parent.id),
                sort_order: 1000.0,
                audit: None,
                local_date: None,
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Fetch single & by-ids & subtree-ids
    let (status, fetched): (StatusCode, FetchRowResponse) = send_json(
        &app,
        Method::GET,
        &format!("/api/v1/tables/todos/rows/{}", parent.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched.row.as_ref().unwrap().id, parent.id);

    let (status, by_ids): (StatusCode, FetchRowsResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/todos/rows/by-ids",
        Some(
            serde_json::to_value(FetchRowsByIdsRequest {
                row_ids: vec![parent.id, child.id],
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_ids.rows.len(), 2);

    let (status, subtree): (StatusCode, QuerySubtreeIdsResponse) = send_json(
        &app,
        Method::GET,
        &format!("/api/v1/tables/todos/subtree-ids?root_id={}", parent.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(subtree.entries.len(), 2);

    // Update row & verify optimistic lock 409 conflict lossless roundtrip
    let mut patch = BTreeMap::new();
    patch.insert("title".into(), CellValue::Text("Root Task v2".into()));
    let (status, updated): (StatusCode, RowResponse) = send_json(
        &app,
        Method::PATCH,
        &format!("/api/v1/tables/todos/rows/{}", parent.id),
        Some(
            serde_json::to_value(UpdateRowRequest {
                patch: patch.clone(),
                expected_row_version: parent.row_version,
                audit: None,
                local_date: None,
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated.row_version, parent.row_version + 1);

    let (status, conflict_err): (StatusCode, ApiError) = send_json(
        &app,
        Method::PATCH,
        &format!("/api/v1/tables/todos/rows/{}", parent.id),
        Some(
            serde_json::to_value(UpdateRowRequest {
                patch,
                expected_row_version: parent.row_version, // stale!
                audit: None,
                local_date: None,
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict_err.code, ApiErrorCode::VersionConflict);
    match conflict_err.into_core_error() {
        CoreError::VersionConflict {
            row_id,
            expected_version,
            current_row,
        } => {
            assert_eq!(row_id, parent.id);
            assert_eq!(expected_version, parent.row_version);
            assert_eq!(current_row.unwrap().row_version, updated.row_version);
        }
        other => panic!("expected VersionConflict, got {other:?}"),
    }

    // Adjust numeric
    let (status, adjusted): (StatusCode, RowResponse) = send_json(
        &app,
        Method::POST,
        &format!("/api/v1/tables/todos/rows/{}/adjust-numeric", parent.id),
        Some(
            serde_json::to_value(AdjustNumericRequest {
                column_name: "estimate_hours".into(),
                delta: 3.5,
                min_value: Some(0.0),
                max_value: None,
                audit: None,
                local_date: None,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        adjusted.values.get("estimate_hours"),
        Some(&CellValue::Number(5.5))
    );

    // Move node
    let (status, moved): (StatusCode, RowResponse) = send_json(
        &app,
        Method::POST,
        &format!("/api/v1/tables/todos/rows/{}/move", child.id),
        Some(
            serde_json::to_value(MoveNodeRequest {
                new_parent_id: None,
                new_sort_order: 12000.0,
                sibling_rebalance: vec![],
                audit: None,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(moved.parent_id, None);

    // Batch write & import atomic
    let mut batch_vals = serde_json::Map::new();
    batch_vals.insert("title".into(), json!("Batch Row"));
    let (status, batch_res): (StatusCode, BatchWriteRowsResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/todos/rows/batch",
        Some(
            serde_json::to_value(BatchWriteRowsRequest {
                ops: vec![BatchRowOp::Create {
                    client_ref: Some("r1".into()),
                    values: batch_vals,
                    parent_id: None,
                    parent_ref: None,
                    sort_order: None,
                }],
                audit_override: None,
                local_date: None,
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(batch_res.results.len(), 1);

    let mut imp_vals = BTreeMap::new();
    imp_vals.insert("title".into(), CellValue::Text("Imported Row".into()));
    let (status, imp_res): (StatusCode, ImportRowsAtomicResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/todos/rows/import",
        Some(
            serde_json::to_value(ImportRowsAtomicRequest {
                plan: ImportCommitPlan {
                    restore_hierarchy: false,
                    rows: vec![PlannedImportRow {
                        source_line: 2,
                        source_key: None,
                        parent_source_key: None,
                        depth: 0,
                        values: imp_vals,
                    }],
                },
                audit_override: None,
                local_date: None,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(imp_res.inserted_rows.len(), 1);

    // Delete row
    let (status, del_res): (StatusCode, DeleteRowsResponse) = send_json(
        &app,
        Method::DELETE,
        &format!("/api/v1/tables/todos/rows/{}?policy=cascade", child.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(del_res.deleted_count, 1);

    // Views CRUD + lock enforcement (409 ConstraintViolation)
    let (status, view): (StatusCode, ViewResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/todos/views",
        Some(
            serde_json::to_value(CreateViewRequest {
                name: "Kanban Board".into(),
                view_type: ViewType::Kanban,
                config: ViewConfig {
                    locked: true,
                    ..Default::default()
                },
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, views): (StatusCode, ListViewsResponse) =
        send_json(&app, Method::GET, "/api/v1/tables/todos/views", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(views.views.iter().any(|v| v.id == view.id));

    let (status, lock_err): (StatusCode, ApiError) = send_json(
        &app,
        Method::DELETE,
        &format!("/api/v1/views/{}", view.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(lock_err.code, ApiErrorCode::ConstraintViolation);

    // Unlock and delete view
    let (status, unlocked): (StatusCode, ViewResponse) = send_json(
        &app,
        Method::PATCH,
        &format!("/api/v1/views/{}", view.id),
        Some(
            serde_json::to_value(UpdateViewRequest {
                name: Some("Board v2".into()),
                view_type: None,
                config: Some(ViewConfig {
                    locked: false,
                    ..Default::default()
                }),
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!unlocked.config.locked);
    assert_eq!(
        send_empty(
            &app,
            Method::DELETE,
            &format!("/api/v1/views/{}", view.id),
            None
        )
        .await,
        StatusCode::NO_CONTENT
    );

    // Page Layouts & Widget Links
    let (status, saved_page): (StatusCode, SavePageLayoutResponse) = send_json(
        &app,
        Method::PUT,
        "/api/v1/layouts/workspace_main",
        Some(
            serde_json::to_value(SavePageLayoutRequest {
                dock_state_json: json!({ "version": 2 }),
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, loaded_page): (StatusCode, LoadPageLayoutResponse) =
        send_json(&app, Method::GET, "/api/v1/layouts/workspace_main", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(loaded_page.layout.unwrap().id, saved_page.id);

    let (status, links): (StatusCode, ListWidgetLinksResponse) = send_json(
        &app,
        Method::PUT,
        &format!("/api/v1/pages/{}/widget-links", saved_page.id),
        Some(
            serde_json::to_value(ReplaceWidgetLinksRequest {
                links: vec![WidgetLink {
                    id: 0,
                    page_id: saved_page.id,
                    source_widget_id: "grid".into(),
                    target_widget_id: "detail".into(),
                    link_kind: WidgetLinkKind::DetailOfSelected,
                    target_column_name: None,
                }],
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(links.links.len(), 1);

    // Non-numeric page_id returns 400 InvalidValue
    let (status, bad_page): (StatusCode, ApiError) = send_json(
        &app,
        Method::GET,
        "/api/v1/pages/not-a-number/widget-links",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_page.code, ApiErrorCode::InvalidValue);
}

#[tokio::test]
async fn sqlite_sse_multi_tab_push_audit_rollback_and_mcp_unified_mount() {
    let dir = std::env::temp_dir().join(format!(
        "teabloom-server-sqlite-test-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let db_path = dir.join("server.db");
    let db_url = TeabloomConfig::sqlite_url_for_path(&db_path);

    let sqlite_store = Arc::new(
        SqliteStore::connect(&db_url)
            .await
            .expect("connect sqlite store")
            .with_audit_context(AuditContext::desktop_with_actor(Some("Finley"))),
    );
    let state = build_app_state_from_store(sqlite_store)
        .expect("build sqlite app state")
        .with_sse_heartbeat_interval(Duration::from_millis(80));
    let app = build_router(state, build_mcp_config(test_bind_addr()));

    // Verify /healthz reports Sqlite
    let (status, health): (StatusCode, HealthResponse) =
        send_json(&app, Method::GET, HEALTH_PATH, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health.store_kind, StoreKind::Sqlite);

    // Seed sample tables via REST
    let (status, seeded): (StatusCode, SeedSampleTablesResponse) =
        send_json(&app, Method::POST, "/api/v1/seed/samples", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(seeded.created_tables.iter().any(|t| t == "todos"));

    // Open TWO concurrent SSE streams (simulating 2 browser tabs on SQLite!)
    let sse_resp_1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(EVENTS_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp_1.status(), StatusCode::OK);
    let ct = sse_resp_1
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.starts_with("text/event-stream"), "got content-type: {ct}");

    let sse_resp_2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(EVENTS_PATH)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp_2.status(), StatusCode::OK);

    let mut stream_1 = sse_resp_1.into_body().into_data_stream();
    let mut stream_2 = sse_resp_2.into_body().into_data_stream();

    // Perform a REST row creation and verify both SSE tabs receive `row_changes`
    let mut vals = BTreeMap::new();
    vals.insert("title".into(), CellValue::Text("SQLite SSE Task".into()));
    let (status, created_row): (StatusCode, RowResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/todos/rows",
        Some(
            serde_json::to_value(CreateRowRequest {
                values: vals,
                parent_id: None,
                sort_order: 5000.0,
                audit: None,
                local_date: None,
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    async fn read_until_event<S, E>(
        stream: &mut S,
        predicate: impl Fn(&SseEvent) -> bool,
    ) -> SseEvent
    where
        S: futures_util::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
        E: std::fmt::Debug,
    {
        let mut buf = String::new();
        let deadline = tokio::time::sleep(Duration::from_secs(3));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    panic!("timed out waiting for SSE event; received so far:\n{buf}");
                }
                chunk = stream.next() => {
                    let bytes = chunk.expect("SSE stream ended").expect("SSE chunk error");
                    buf.push_str(&String::from_utf8_lossy(&bytes));
                    while let Some(pos) = buf.find("\n\n") {
                        let frame = buf[..pos].to_string();
                        buf.drain(..pos + 2);
                        for line in frame.lines() {
                            if let Some(data) = line.strip_prefix("data:") {
                                let trimmed = data.trim();
                                if let Ok(ev) = serde_json::from_str::<SseEvent>(trimmed)
                                    && predicate(&ev)
                                {
                                    return ev;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let ev1 = read_until_event(&mut stream_1, |ev| {
        matches!(ev, SseEvent::RowChanges { table, upserted_ids, .. } if table == "todos" && upserted_ids.contains(&created_row.id))
    })
    .await;
    let ev2 = read_until_event(&mut stream_2, |ev| {
        matches!(ev, SseEvent::RowChanges { table, upserted_ids, .. } if table == "todos" && upserted_ids.contains(&created_row.id))
    })
    .await;
    assert_eq!(ev1, ev2);

    // Also verify heartbeat keep-alive frame arrives
    let hb = read_until_event(&mut stream_1, |ev| matches!(ev, SseEvent::Heartbeat { .. })).await;
    assert!(matches!(hb, SseEvent::Heartbeat { server_time_ms } if server_time_ms > 0));

    // Update row and test Audit History + Rollback on SQLite
    let mut patch = BTreeMap::new();
    patch.insert(
        "title".into(),
        CellValue::Text("SQLite SSE Task (edited)".into()),
    );
    let (status, _updated): (StatusCode, RowResponse) = send_json(
        &app,
        Method::PATCH,
        &format!("/api/v1/tables/todos/rows/{}", created_row.id),
        Some(
            serde_json::to_value(UpdateRowRequest {
                patch,
                expected_row_version: created_row.row_version,
                audit: None,
                local_date: None,
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, history): (StatusCode, AuditEntriesResponse) = send_json(
        &app,
        Method::GET,
        &format!(
            "/api/v1/tables/todos/rows/{}/history?limit=10&offset=0",
            created_row.id
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(history.entries.len() >= 2);
    let latest_audit_id = history.entries[0].id;

    let (status, entry): (StatusCode, AuditEntryResponse) = send_json(
        &app,
        Method::GET,
        &format!("/api/v1/audit/{latest_audit_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(entry.entry.as_ref().unwrap().id, latest_audit_id);

    let (status, rolled_back): (StatusCode, RollbackRowResponse) = send_json(
        &app,
        Method::POST,
        &format!("/api/v1/audit/{latest_audit_id}/rollback"),
        Some(
            serde_json::to_value(RollbackRowRequest {
                detail: Some("test rollback".into()),
                audit: None,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        rolled_back
            .restored_row
            .as_ref()
            .and_then(|r| r.values.get("title")),
        Some(&CellValue::Text("SQLite SSE Task".into()))
    );

    // Test unified `/mcp` Streamable HTTP endpoint sharing the same CoreService
    let init_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "server-integration-test", "version": "0.1.0" }
        }
    });
    let init_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(header::HOST, "127.0.0.1:8788")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .body(Body::from(serde_json::to_vec(&init_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(init_resp.status(), StatusCode::OK);
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .expect("mcp-session-id header present")
        .to_str()
        .unwrap()
        .to_string();
    let init_bytes = init_resp.into_body().collect().await.unwrap().to_bytes();
    let init_text = String::from_utf8_lossy(&init_bytes);
    assert!(
        init_text.contains("teabloom") || init_text.contains("tools"),
        "unexpected MCP initialize response: {init_text}"
    );

    // Send notifications/initialized
    let initialized_body = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let notif_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(header::HOST, "127.0.0.1:8788")
                .header("mcp-session-id", &session_id)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .body(Body::from(serde_json::to_vec(&initialized_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        notif_resp.status().is_success(),
        "notifications/initialized failed: {}",
        notif_resp.status()
    );

    // Call `create_row` tool via `/mcp` and verify REST + SSE both observe it immediately
    let call_body = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "create_row",
            "arguments": {
                "table": "todos",
                "values": { "title": "Created via Unified /mcp" }
            }
        }
    });
    let call_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/mcp")
                .header(header::HOST, "127.0.0.1:8788")
                .header("mcp-session-id", &session_id)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .body(Body::from(serde_json::to_vec(&call_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(call_resp.status(), StatusCode::OK);
    let call_bytes = call_resp.into_body().collect().await.unwrap().to_bytes();
    let call_text = String::from_utf8_lossy(&call_bytes);
    assert!(
        call_text.contains("Created via Unified /mcp"),
        "unexpected MCP create_row response: {call_text}"
    );

    // Verify REST snapshot sees the row created by `/mcp`
    let (status, snap): (StatusCode, TableSnapshotResponse) =
        send_json(&app, Method::GET, "/api/v1/tables/todos/snapshot", None).await;
    assert_eq!(status, StatusCode::OK);
    let mcp_row = snap
        .rows
        .iter()
        .find(|r| r.values.get("title") == Some(&CellValue::Text("Created via Unified /mcp".into())))
        .expect("REST snapshot should see row created by /mcp");

    // Verify SSE subscriber ALSO received `row_changes` for the `/mcp` mutation!
    let mcp_sse_ev = read_until_event(&mut stream_2, |ev| {
        matches!(ev, SseEvent::RowChanges { table, upserted_ids, .. } if table == "todos" && upserted_ids.contains(&mcp_row.id))
    })
    .await;
    assert!(matches!(mcp_sse_ev, SseEvent::RowChanges { .. }));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn remote_http_store_end_to_end_compatibility_with_server() {
    let dir = std::env::temp_dir().join(format!(
        "teabloom-server-remote-e2e-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let db_path = dir.join("remote_e2e.db");
    let db_url = TeabloomConfig::sqlite_url_for_path(&db_path);

    let sqlite_store = Arc::new(
        SqliteStore::connect(&db_url)
            .await
            .expect("connect sqlite store")
            .with_audit_context(AuditContext::desktop_with_actor(Some("ServerHost"))),
    );
    let state = build_app_state_from_store(sqlite_store)
        .expect("build sqlite app state")
        .with_sse_heartbeat_interval(Duration::from_millis(100));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    let app = build_router(state, build_mcp_config(addr));

    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let config = RemoteStoreConfig::new(format!("http://{addr}"))
        .expect("valid remote base_url")
        .with_audit_context(AuditContext::desktop_with_actor(Some("RemoteClient")));
    let remote = RemoteHttpStore::from_config(config).expect("construct RemoteHttpStore");

    // Subscribe to live SSE events via RemoteHttpStore::subscribe_changes()
    let mut sse_rx = remote
        .subscribe_changes()
        .expect("subscribe_changes")
        .expect("SSE enabled");
    // Give the background SSE task a brief moment to establish the connection
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Table DDL via RemoteHttpStore
    let schema = remote
        .create_table(&NewTableDef {
            name: "inventory".into(),
            display_name: "Inventory".into(),
            tree_enabled: true,
            primary_column_name: Some("sku".into()),
            columns: vec![
                NewColumnDef {
                    name: "sku".into(),
                    display_name: "SKU".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 160.0,
                },
                NewColumnDef {
                    name: "stock".into(),
                    display_name: "Stock".into(),
                    col_type: ColType::Number,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 100.0,
                },
            ],
        })
        .await
        .expect("RemoteHttpStore::create_table");
    assert_eq!(schema.name, "inventory");

    let tables = remote.list_tables().await.expect("list_tables");
    assert!(tables.iter().any(|t| t.name == "inventory"));

    // Row create + adjust_numeric (POST /api/v1/tables/{table}/rows/{row_id}/adjust-numeric)
    let mut vals = BTreeMap::new();
    vals.insert("sku".into(), CellValue::Text("TEA-001".into()));
    vals.insert("stock".into(), CellValue::Number(10.0));
    let row = remote
        .create_row(&schema, &vals, None, 1000.0)
        .await
        .expect("create_row");

    let adjusted = remote
        .adjust_numeric(&schema, row.id, "stock", 5.5, Some(0.0), None)
        .await
        .expect("RemoteHttpStore::adjust_numeric");
    assert_eq!(adjusted.values.get("stock"), Some(&CellValue::Number(15.5)));

    // Upsert formula column (PUT /api/v1/tables/{table}/formulas/{col_name}) & verify snapshot
    let formula_col = remote
        .upsert_formula_column(
            "inventory",
            "double_stock",
            "Double Stock",
            "(row.stock || 0) * 2",
            Some("pcs".into()),
        )
        .await
        .expect("RemoteHttpStore::upsert_formula_column");
    assert!(formula_col.is_formula);
    assert_eq!(formula_col.name, "double_stock");

    let snap = remote
        .load_table_snapshot("inventory")
        .await
        .expect("load_table_snapshot");
    assert_eq!(
        snap.computed.get(&(row.id, formula_col.id)),
        Some(&CellValue::Integer(31))
    );

    let deleted_formula = remote
        .delete_formula_column("inventory", "double_stock")
        .await
        .expect("delete_formula_column");
    assert!(deleted_formula);

    // Optimistic lock 409 conflict lossless roundtrip through RemoteHttpStore
    let mut patch = BTreeMap::new();
    patch.insert("sku".into(), CellValue::Text("TEA-001-R2".into()));
    let conflict = remote
        .update_row(&schema, row.id, &patch, row.row_version) // stale (adjust_numeric bumped version)
        .await
        .expect_err("stale row_version must return VersionConflict");
    assert!(
        matches!(
            conflict,
            CoreError::VersionConflict {
                row_id,
                expected_version,
                current_row: Some(ref current),
            } if row_id == row.id && expected_version == row.row_version && current.row_version == adjusted.row_version
        ),
        "unexpected error: {conflict:?}"
    );

    // Page layout save/load (PUT/GET /api/v1/layouts/{name}) & widget links
    let saved_layout = remote
        .save_page_layout("main_workspace", &json!({ "version": 3, "tabs": ["inventory"] }))
        .await
        .expect("RemoteHttpStore::save_page_layout");
    let loaded_layout = remote
        .load_page_layout("main_workspace")
        .await
        .expect("RemoteHttpStore::load_page_layout")
        .expect("layout should exist");
    assert_eq!(loaded_layout.id, saved_layout.id);
    assert_eq!(loaded_layout.dock_state_json["version"], json!(3));

    let links = remote
        .replace_widget_links(
            saved_layout.id,
            &[WidgetLink {
                id: 0,
                page_id: saved_layout.id,
                source_widget_id: "grid-1".into(),
                target_widget_id: "detail-1".into(),
                link_kind: WidgetLinkKind::DetailOfSelected,
                target_column_name: None,
            }],
        )
        .await
        .expect("replace_widget_links");
    assert_eq!(links.len(), 1);
    let listed_links = remote
        .list_widget_links(saved_layout.id)
        .await
        .expect("list_widget_links");
    assert_eq!(listed_links.len(), 1);

    // Verify SSE stream received RowChanges for our inventory mutations
    let mut saw_inventory_row_change = false;
    let deadline = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            ev = sse_rx.recv() => {
                match ev {
                    Some(RealtimeEvent::RowChanges { table, upserted_ids, .. })
                        if table == "inventory" && upserted_ids.contains(&row.id) =>
                    {
                        saw_inventory_row_change = true;
                        break;
                    }
                    Some(_) => continue,
                    None => break,
                }
            }
        }
    }
    assert!(
        saw_inventory_row_change,
        "RemoteHttpStore SSE should receive RowChanges for inventory row"
    );

    // Cleanup via RemoteHttpStore
    let deleted_rows = remote
        .delete_row(&schema, row.id, ChildDeletePolicy::Cascade)
        .await
        .expect("delete_row");
    assert_eq!(deleted_rows, 1);
    remote.drop_table("inventory").await.expect("drop_table");

    server_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reorder_views_remote_http_store_validation_and_sse() {
    let dir = std::env::temp_dir().join(format!(
        "teabloom-server-reorder-views-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("workspace.sqlite");
    let db_url = TeabloomConfig::sqlite_url_for_path(&db_path);
    let sqlite = Arc::new(SqliteStore::connect(&db_url).await.unwrap());
    let state = build_app_state_from_store(sqlite)
        .expect("build sqlite app state")
        .with_sse_heartbeat_interval(Duration::from_millis(100));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state, build_mcp_config(addr));
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let config = RemoteStoreConfig::new(format!("http://{addr}")).expect("valid remote base_url");
    let remote = RemoteHttpStore::from_config(config).expect("construct RemoteHttpStore");
    let mut sse_rx = remote
        .subscribe_changes()
        .expect("subscribe SSE")
        .expect("SSE enabled");
    // Give SSE connection a moment to attach before mutating.
    tokio::time::sleep(Duration::from_millis(80)).await;

    remote
        .create_table(&NewTableDef {
            name: "view_tabs".into(),
            display_name: "View Tabs".into(),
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
        .expect("create_table");

    let v1 = remote.list_views("view_tabs").await.unwrap()[0].clone();
    let v2 = remote
        .create_view("view_tabs", "Grid", ViewType::Grid, &ViewConfig::default())
        .await
        .unwrap();
    let v3 = remote
        .create_view(
            "view_tabs",
            "Locked",
            ViewType::TreeGrid,
            &ViewConfig {
                locked: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Drain any earlier creation events so we verify the reorder specifically emits ViewsChanged.
    while sse_rx.try_recv().is_ok() {}

    let reordered = remote
        .reorder_views("view_tabs", &[v3.id, v2.id, v1.id])
        .await
        .expect("RemoteHttpStore::reorder_views");
    assert_eq!(
        reordered.iter().map(|v| (v.id, v.position)).collect::<Vec<_>>(),
        vec![(v3.id, 0), (v2.id, 1), (v1.id, 2)]
    );

    // Verify SSE emitted ViewsChanged for view_tabs.
    let mut saw_views_changed = false;
    let deadline = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            ev = sse_rx.recv() => {
                match ev {
                    Some(RealtimeEvent::ViewsChanged { table }) if table == "view_tabs" => {
                        saw_views_changed = true;
                        break;
                    }
                    Some(_) => continue,
                    None => break,
                }
            }
        }
    }
    assert!(
        saw_views_changed,
        "RemoteHttpStore SSE should receive ViewsChanged after reorder_views"
    );

    // Concurrent mismatch (missing / duplicate / extra) must fail cleanly and keep order intact.
    assert!(remote
        .reorder_views("view_tabs", &[v3.id, v2.id])
        .await
        .is_err());
    assert!(remote
        .reorder_views("view_tabs", &[v3.id, v3.id, v1.id])
        .await
        .is_err());
    let listed = remote.list_views("view_tabs").await.unwrap();
    assert_eq!(
        listed.iter().map(|v| v.id).collect::<Vec<_>>(),
        vec![v3.id, v2.id, v1.id]
    );

    server_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn remote_http_store_delegates_default_formula_preview_and_row_eval_to_server() {
    let dir = std::env::temp_dir().join(format!(
        "teabloom-server-remote-default-formula-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("workspace.sqlite");
    let db_url = TeabloomConfig::sqlite_url_for_path(&db_path);
    let sqlite = Arc::new(SqliteStore::connect(&db_url).await.unwrap());
    let state = build_app_state_from_store(sqlite).expect("build sqlite app state");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state, build_mcp_config(addr));
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let config = RemoteStoreConfig::new(format!("http://{addr}")).unwrap();
    let remote = RemoteHttpStore::from_config(config).unwrap();
    let remote_core = teabloom_core::CoreService::from_store(remote, teabloom_core::FormulaEngine::new());

    let table_def = NewTableDef {
        name: "remote_tasks".into(),
        display_name: "Remote Tasks".into(),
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
                name: "due_date".into(),
                display_name: "Due Date".into(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    default_formula: Some("addDays(today(), 7)".into()),
                    ..Default::default()
                },
                width_px: 120.0,
            },
        ],
    };
    let schema = remote_core
        .create_table(&table_def)
        .await
        .expect("create remote table with default_formula");

    // 1. CoreService::preview_default_formula delegates over HTTP to teabloom-server
    let preview = remote_core
        .preview_default_formula(
            "remote_tasks",
            &teabloom_core::protocol::PreviewDefaultFormulaRequest {
                col_name: "due_date".into(),
                col_type: ColType::Date,
                formula_expr: "addDays(today(), 7)".into(),
                options: ColumnOptions::default(),
                local_date: Some("2026-12-28".into()),
            },
        )
        .await
        .expect("remote preview_default_formula");
    assert_eq!(
        preview,
        CellValue::Date(chrono::NaiveDate::from_ymd_opt(2027, 1, 4).unwrap())
    );

    // 2. Omitting due_date on create_row_with_schema evaluates authoritatively on server
    let expected_plus_7 =
        teabloom_core::FormulaClock::now().today() + chrono::Duration::days(7);
    let mut vals = BTreeMap::new();
    vals.insert("title".into(), CellValue::Text("From Remote".into()));
    let created = remote_core
        .create_row_with_schema(&schema, &vals, None, 1000.0)
        .await
        .expect("remote create_row");
    assert_eq!(
        created.values.get("due_date"),
        Some(&CellValue::Date(expected_plus_7))
    );

    // 3. Explicit null on create_row_with_schema stays Null
    let mut null_vals = BTreeMap::new();
    null_vals.insert("title".into(), CellValue::Text("Explicit Null".into()));
    null_vals.insert("due_date".into(), CellValue::Null);
    let created_null = remote_core
        .create_row_with_schema(&schema, &null_vals, None, 2000.0)
        .await
        .expect("remote create_row explicit null");
    assert!(
        created_null
            .values
            .get("due_date")
            .is_none_or(CellValue::is_null)
    );

    // 4. Import & Paste with omitted due_date (WASM planner behavior) get server-evaluated defaults
    let mut imp_vals = BTreeMap::new();
    imp_vals.insert("title".into(), CellValue::Text("Imported Remote".into()));
    let imp_res = remote_core
        .import_rows_with_audit(
            "remote_tasks",
            &ImportCommitPlan {
                restore_hierarchy: false,
                rows: vec![PlannedImportRow {
                    source_line: 2,
                    source_key: None,
                    parent_source_key: None,
                    depth: 0,
                    values: imp_vals,
                }],
            },
            None,
        )
        .await
        .expect("remote import_rows");
    assert_eq!(imp_res.inserted_rows.len(), 1);
    let imp_row = remote_core
        .fetch_row_by_id(&schema, imp_res.inserted_rows[0].id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        imp_row.values.get("due_date"),
        Some(&CellValue::Date(expected_plus_7))
    );

    let mut paste_vals = BTreeMap::new();
    paste_vals.insert("title".into(), CellValue::Text("Pasted Remote".into()));
    let paste_res = remote_core
        .paste_rows_with_audit(
            "remote_tasks",
            &teabloom_core::PasteCommitPlan {
                updates: vec![],
                inserts: vec![teabloom_core::PlannedPasteInsert {
                    source_line: 1,
                    values: paste_vals,
                }],
                skipped_header: false,
                skipped_formula_cells: 0,
                ignored_overflow_columns: 0,
                target_cell_count: 1,
            },
            None,
        )
        .await
        .expect("remote paste_rows");
    assert_eq!(paste_res.inserted_rows.len(), 1);
    let paste_row = remote_core
        .fetch_row_by_id(&schema, paste_res.inserted_rows[0].id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        paste_row.values.get("due_date"),
        Some(&CellValue::Date(expected_plus_7))
    );

    server_handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn trigger_formula_preview_and_remote_authoritative_execution() {
    let app = build_in_memory_app();

    let (status, _tbl): (StatusCode, TableSchemaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables",
        Some(
            serde_json::to_value(CreateTableRequest {
                def: NewTableDef {
                    name: "sprint_tasks".into(),
                    display_name: "Sprint Tasks".into(),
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
                            width_px: 180.0,
                        },
                        NewColumnDef {
                            name: "status".into(),
                            display_name: "Status".into(),
                            col_type: ColType::SingleSelect,
                            is_formula: false,
                            formula_expr: None,
                            options: ColumnOptions {
                                choices: vec![
                                    teabloom_core::SelectOption::new("Todo", None),
                                    teabloom_core::SelectOption::new("Done", None),
                                ],
                                ..Default::default()
                            },
                            width_px: 120.0,
                        },
                        NewColumnDef {
                            name: "finish_date".into(),
                            display_name: "Finish Date".into(),
                            col_type: ColType::Date,
                            is_formula: false,
                            formula_expr: None,
                            options: ColumnOptions {
                                trigger_formula: Some(
                                    "row.status === 'Done' ? (value ?? today()) : value".into(),
                                ),
                                trigger_watch_columns: vec!["status".into()],
                                trigger_on_create: true,
                                ..Default::default()
                            },
                            width_px: 120.0,
                        },
                    ],
                },
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // 1. Preview trigger formula endpoint
    let (status, preview): (StatusCode, teabloom_core::protocol::PreviewTriggerFormulaResponse) =
        send_json(
            &app,
            Method::POST,
            "/api/v1/tables/sprint_tasks/formulas/preview-trigger",
            Some(
                serde_json::to_value(teabloom_core::protocol::PreviewTriggerFormulaRequest {
                    col_name: "finish_date".into(),
                    col_type: ColType::Date,
                    formula_expr: "row.status === 'Done' ? (value ?? today()) : value".into(),
                    options: ColumnOptions {
                        trigger_watch_columns: vec!["status".into()],
                        trigger_on_create: true,
                        ..Default::default()
                    },
                    sample_row: BTreeMap::from([(
                        "status".into(),
                        CellValue::Text("Done".into()),
                    )]),
                    sample_old: Some(BTreeMap::from([(
                        "status".into(),
                        CellValue::Text("Todo".into()),
                    )])),
                    sample_value: CellValue::Null,
                    local_date: Some("2026-12-28".into()),
                })
                .unwrap(),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        preview.value,
        CellValue::Date(chrono::NaiveDate::from_ymd_opt(2026, 12, 28).unwrap())
    );

    // 2. Create Todo row -> update to Done -> finish_date auto-filled in single version bump
    let (status, row): (StatusCode, RowResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/sprint_tasks/rows",
        Some(
            serde_json::to_value(CreateRowRequest {
                values: BTreeMap::from([
                    ("title".into(), CellValue::Text("Ship Triggers".into())),
                    ("status".into(), CellValue::Text("Todo".into())),
                ]),
                parent_id: None,
                sort_order: 1000.0,
                audit: None,
                local_date: Some("2026-12-28".into()),
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(row.values.get("finish_date").is_none_or(CellValue::is_null));

    let (status, updated): (StatusCode, RowResponse) = send_json(
        &app,
        Method::PATCH,
        &format!("/api/v1/tables/sprint_tasks/rows/{}", row.id),
        Some(
            serde_json::to_value(UpdateRowRequest {
                patch: BTreeMap::from([("status".into(), CellValue::Text("Done".into()))]),
                expected_row_version: row.row_version,
                audit: None,
                local_date: Some("2026-12-28".into()),
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated.row_version, row.row_version + 1);
    assert_eq!(
        updated.values.get("finish_date"),
        Some(&CellValue::Date(
            chrono::NaiveDate::from_ymd_opt(2026, 12, 28).unwrap()
        ))
    );

    // 3. Undo via HTTP with skip_triggers=true does not re-trigger
    let (status, undone): (StatusCode, RowResponse) = send_json(
        &app,
        Method::PATCH,
        &format!("/api/v1/tables/sprint_tasks/rows/{}", row.id),
        Some(
            serde_json::to_value(UpdateRowRequest {
                patch: BTreeMap::from([
                    ("status".into(), CellValue::Text("Todo".into())),
                    ("finish_date".into(), CellValue::Null),
                ]),
                expected_row_version: updated.row_version,
                audit: None,
                local_date: Some("2026-12-28".into()),
                skip_triggers: true,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        undone.values.get("status"),
        Some(&CellValue::Text("Todo".into()))
    );
    assert!(
        undone
            .values
            .get("finish_date")
            .is_none_or(CellValue::is_null)
    );
}

#[tokio::test]
async fn trigger_warnings_returned_in_rest_writes_and_persisted_to_audit() {
    let app = build_in_memory_app();

    // Table with 1 failing trigger + 1 healthy trigger
    let (status, _tbl): (StatusCode, TableSchemaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables",
        Some(
            serde_json::to_value(CreateTableRequest {
                def: NewTableDef {
                    name: "warn_tasks".into(),
                    display_name: "Warn Tasks".into(),
                    tree_enabled: false,
                    primary_column_name: Some("status".into()),
                    columns: vec![
                        NewColumnDef {
                            name: "status".into(),
                            display_name: "Status".into(),
                            col_type: ColType::Text,
                            is_formula: false,
                            formula_expr: None,
                            options: ColumnOptions::default(),
                            width_px: 120.0,
                        },
                        NewColumnDef {
                            name: "bad_date".into(),
                            display_name: "Bad Date".into(),
                            col_type: ColType::Date,
                            is_formula: false,
                            formula_expr: None,
                            options: ColumnOptions {
                                trigger_formula: Some(
                                    "row.status === 'Done' ? 'invalid-date' : undefined".into(),
                                ),
                                trigger_watch_columns: vec!["status".into()],
                                trigger_on_create: true,
                                ..Default::default()
                            },
                            width_px: 120.0,
                        },
                        NewColumnDef {
                            name: "note".into(),
                            display_name: "Note".into(),
                            col_type: ColType::Text,
                            is_formula: false,
                            formula_expr: None,
                            options: ColumnOptions {
                                trigger_formula: Some(
                                    "row.status === 'Done' ? 'ok' : undefined".into(),
                                ),
                                trigger_watch_columns: vec!["status".into()],
                                trigger_on_create: true,
                                ..Default::default()
                            },
                            width_px: 120.0,
                        },
                    ],
                },
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // 1. Preview undefined -> keep_existing: true
    let (status, preview): (StatusCode, teabloom_core::protocol::PreviewTriggerFormulaResponse) =
        send_json(
            &app,
            Method::POST,
            "/api/v1/tables/warn_tasks/formulas/preview-trigger",
            Some(
                serde_json::to_value(teabloom_core::protocol::PreviewTriggerFormulaRequest {
                    col_name: "note".into(),
                    col_type: ColType::Text,
                    formula_expr: "row.status === 'Done' ? 'ok' : undefined".into(),
                    options: ColumnOptions {
                        trigger_watch_columns: vec!["status".into()],
                        ..Default::default()
                    },
                    sample_row: BTreeMap::from([("status".into(), CellValue::Text("Todo".into()))]),
                    sample_old: None,
                    sample_value: CellValue::Text("keep-me".into()),
                    local_date: Some("2026-12-29".into()),
                })
                .unwrap(),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(preview.keep_existing);
    assert_eq!(preview.value, CellValue::Text("keep-me".into()));

    // 2. Create row with status=Done -> bad_date fails (EvalFailed warning), note succeeds
    let (status, created): (StatusCode, teabloom_core::protocol::RowWriteResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/warn_tasks/rows",
        Some(
            serde_json::to_value(CreateRowRequest {
                values: BTreeMap::from([("status".into(), CellValue::Text("Done".into()))]),
                parent_id: None,
                sort_order: 1000.0,
                audit: None,
                local_date: Some("2026-12-29".into()),
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        created.row.values.get("note"),
        Some(&CellValue::Text("ok".into()))
    );
    assert_eq!(created.trigger_warnings.len(), 1);
    assert_eq!(
        created.trigger_warnings[0].kind,
        teabloom_core::TriggerWarningKind::EvalFailed
    );
    assert_eq!(
        created.trigger_warnings[0].column.as_deref(),
        Some("bad_date")
    );
    assert_eq!(created.trigger_warnings[0].row_id, Some(created.row.id));

    // 3. Audit history includes trigger_warning entry and rejects rollback on it
    let (status, history): (StatusCode, AuditEntriesResponse) = send_json(
        &app,
        Method::GET,
        &format!("/api/v1/tables/warn_tasks/rows/{}/history", created.row.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let warn_entry = history
        .entries
        .iter()
        .find(|e| e.op == teabloom_core::AUDIT_OP_TRIGGER_WARNING)
        .expect("trigger_warning audit entry must be persisted");
    assert_eq!(warn_entry.changed_fields, vec!["bad_date".to_string()]);

    let (rb_status, _rb_err): (StatusCode, ApiError) = send_json(
        &app,
        Method::POST,
        &format!("/api/v1/audit/{}/rollback", warn_entry.id),
        Some(serde_json::to_value(RollbackRowRequest::default()).unwrap()),
    )
    .await;
    assert_eq!(rb_status, StatusCode::CONFLICT);

    // 4. Table with MAX_TRIGGER_EVALS_PER_WRITE + 1 triggers aborts entire trigger batch,
    // writes audit log, and returns EvalLimitExceeded warning in REST response
    let mut cap_cols = vec![NewColumnDef {
        name: "src".into(),
        display_name: "Src".into(),
        col_type: ColType::Text,
        is_formula: false,
        formula_expr: None,
        options: ColumnOptions::default(),
        width_px: 120.0,
    }];
    for i in 0..=teabloom_core::MAX_TRIGGER_EVALS_PER_WRITE {
        cap_cols.push(NewColumnDef {
            name: format!("c_{i}"),
            display_name: format!("C {i}"),
            col_type: ColType::Text,
            is_formula: false,
            formula_expr: None,
            options: ColumnOptions {
                trigger_formula: Some(format!("row.src + '_{i}'")),
                trigger_watch_columns: vec!["src".into()],
                trigger_on_create: true,
                ..Default::default()
            },
            width_px: 100.0,
        });
    }
    let (status, _): (StatusCode, TableSchemaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables",
        Some(
            serde_json::to_value(CreateTableRequest {
                def: NewTableDef {
                    name: "cap_table".into(),
                    display_name: "Cap Table".into(),
                    tree_enabled: false,
                    primary_column_name: Some("src".into()),
                    columns: cap_cols,
                },
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, cap_res): (StatusCode, teabloom_core::protocol::RowWriteResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/cap_table/rows",
        Some(
            serde_json::to_value(CreateRowRequest {
                values: BTreeMap::from([("src".into(), CellValue::Text("x".into()))]),
                parent_id: None,
                sort_order: 1000.0,
                audit: None,
                local_date: Some("2026-12-29".into()),
                skip_triggers: false,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(cap_res.trigger_warnings.len(), 1);
    assert_eq!(
        cap_res.trigger_warnings[0].kind,
        teabloom_core::TriggerWarningKind::EvalLimitExceeded
    );
    // Entire batch discarded: c_0 must NOT have partial value
    assert!(cap_res.row.values.get("c_0").is_none_or(CellValue::is_null));

    let (status, cap_hist): (StatusCode, AuditEntriesResponse) = send_json(
        &app,
        Method::GET,
        &format!("/api/v1/tables/cap_table/rows/{}/history", cap_res.row.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        cap_hist
            .entries
            .iter()
            .any(|e| e.op == teabloom_core::AUDIT_OP_TRIGGER_WARNING)
    );
}

#[tokio::test]
async fn evaluate_filter_endpoint_handles_normal_partial_syntax_all_rows_and_remote_store() {
    use teabloom_core::protocol::{
        EvaluateFilterFormulaRequest, EvaluateFilterFormulaResponse, UpsertFormulaColumnRequest,
    };

    let app = build_in_memory_app();

    // 1. Create table with text, date, status + formula column `is_finished`.
    let (status, _): (StatusCode, TableSchemaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables",
        Some(
            serde_json::to_value(CreateTableRequest {
                def: NewTableDef {
                    name: "sprint_items".into(),
                    display_name: "Sprint Items".into(),
                    tree_enabled: false,
                    primary_column_name: Some("task".into()),
                    columns: vec![
                        NewColumnDef {
                            name: "task".into(),
                            display_name: "Task".into(),
                            col_type: ColType::Text,
                            is_formula: false,
                            formula_expr: None,
                            options: ColumnOptions::default(),
                            width_px: 180.0,
                        },
                        NewColumnDef {
                            name: "status".into(),
                            display_name: "Status".into(),
                            col_type: ColType::Text,
                            is_formula: false,
                            formula_expr: None,
                            options: ColumnOptions::default(),
                            width_px: 120.0,
                        },
                        NewColumnDef {
                            name: "start_date".into(),
                            display_name: "Start Date".into(),
                            col_type: ColType::Date,
                            is_formula: false,
                            formula_expr: None,
                            options: ColumnOptions::default(),
                            width_px: 120.0,
                        },
                    ],
                },
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _): (StatusCode, serde_json::Value) = send_json(
        &app,
        Method::PUT,
        "/api/v1/tables/sprint_items/formulas/is_finished",
        Some(
            serde_json::to_value(UpsertFormulaColumnRequest {
                col_name: "is_finished".into(),
                display_name: "Is Finished".into(),
                formula_expr: "row.status === 'Done'".into(),
                unit: None,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let create_row = |task: CellValue, status_val: &str, date_str: &str| {
        serde_json::to_value(CreateRowRequest {
            values: BTreeMap::from([
                ("task".into(), task),
                ("status".into(), CellValue::Text(status_val.into())),
                (
                    "start_date".into(),
                    CellValue::Date(chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d").unwrap()),
                ),
            ]),
            parent_id: None,
            sort_order: 1000.0,
            audit: None,
            local_date: None,
            skip_triggers: false,
        })
        .unwrap()
    };

    let (s1, r1): (StatusCode, teabloom_core::protocol::RowWriteResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/sprint_items/rows",
        Some(create_row(
            CellValue::Text("Build filter".into()),
            "Done",
            "2026-12-31",
        )),
    )
    .await;
    assert_eq!(s1, StatusCode::CREATED);

    let (s2, r2): (StatusCode, teabloom_core::protocol::RowWriteResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/sprint_items/rows",
        Some(create_row(CellValue::Null, "Done", "2027-01-01")),
    )
    .await;
    assert_eq!(s2, StatusCode::CREATED);

    let (s3, _r3): (StatusCode, teabloom_core::protocol::RowWriteResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/sprint_items/rows",
        Some(create_row(
            CellValue::Text("Next quarter".into()),
            "Todo",
            "2027-04-01",
        )),
    )
    .await;
    assert_eq!(s3, StatusCode::CREATED);

    // 2. Normal evaluation referencing formula col + cross-year isSame(..., today(), 'week') -> HTTP 200
    let (status, ok_res): (StatusCode, EvaluateFilterFormulaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/sprint_items/evaluate-filter",
        Some(
            serde_json::to_value(EvaluateFilterFormulaRequest {
                formula: "row.is_finished && isSame(row.start_date, today(), 'week')".into(),
                local_date: Some("2026-12-31".into()),
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!ok_res.is_formula_error());
    assert_eq!(ok_res.total_rows, 3);
    assert_eq!(ok_res.matched_row_ids, vec![r1.row.id, r2.row.id]);
    assert_eq!(ok_res.error_count, 0);

    // 3. Partial row runtime error -> HTTP 200 with error_count + first_error sample
    let (status, partial_res): (StatusCode, EvaluateFilterFormulaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/sprint_items/evaluate-filter",
        Some(
            serde_json::to_value(EvaluateFilterFormulaRequest {
                formula: "row.task.includes('Build')".into(),
                local_date: None,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!partial_res.is_formula_error());
    assert_eq!(partial_res.matched_row_ids, vec![r1.row.id]);
    assert_eq!(partial_res.error_count, 1);
    assert_eq!(partial_res.first_error.as_ref().unwrap().row_id, r2.row.id);

    // 4. Syntax error -> MUST return HTTP 200 (NEVER HTTP 500) with structured syntax_error
    let (status, syntax_res): (StatusCode, EvaluateFilterFormulaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/sprint_items/evaluate-filter",
        Some(
            serde_json::to_value(EvaluateFilterFormulaRequest {
                formula: "row.status ===".into(),
                local_date: None,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(syntax_res.is_formula_error());
    assert!(syntax_res.syntax_error.is_some());
    assert!(syntax_res.matched_row_ids.is_empty());

    // 5. All-rows runtime error -> MUST return HTTP 200 (NEVER HTTP 500) with all_rows_errored: true
    let (status, all_err_res): (StatusCode, EvaluateFilterFormulaResponse) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/sprint_items/evaluate-filter",
        Some(
            serde_json::to_value(EvaluateFilterFormulaRequest {
                formula: "row.typo_col.trim()".into(),
                local_date: None,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(all_err_res.is_formula_error());
    assert!(all_err_res.all_rows_errored);
    assert_eq!(all_err_res.error_count, 3);
    assert!(all_err_res.matched_row_ids.is_empty());
    assert!(all_err_res.first_error.is_some());

    // 6. Unknown table -> HTTP 404 (not 500)
    let (status, _err): (StatusCode, ApiError) = send_json(
        &app,
        Method::POST,
        "/api/v1/tables/no_such_table/evaluate-filter",
        Some(
            serde_json::to_value(EvaluateFilterFormulaRequest {
                formula: "true".into(),
                local_date: None,
            })
            .unwrap(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 7. Live TCP server + RemoteHttpStore end-to-end check
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let remote = RemoteHttpStore::from_config(
        RemoteStoreConfig::new(format!("http://{addr}")).unwrap(),
    )
    .unwrap();
    let remote_core = teabloom_core::CoreService::from_store(
        remote,
        teabloom_core::FormulaEngine::new(),
    );
    let remote_res = remote_core
        .evaluate_filter_formula(
            "sprint_items",
            &EvaluateFilterFormulaRequest {
                formula: "isSame(row.start_date, today(), 'month')".into(),
                local_date: Some("2026-12-15".into()),
            },
        )
        .await
        .expect("RemoteHttpStore evaluate_filter_formula");
    assert_eq!(remote_res.matched_row_ids, vec![r1.row.id]);
    assert_eq!(remote_res.total_rows, 3);

    server_handle.abort();
}
