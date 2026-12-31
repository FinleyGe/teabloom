use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::response::sse::{Event, Sse};
use axum::routing::{any, delete, get, patch, post, put};
use axum::{Json, Router};
use chrono::Utc;
use futures_util::Stream;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde::Deserialize;
use teabloom_core::protocol::{
    AddColumnRequest, AdjustNumericRequest, ApplyPasteUndoRedoRequest, ApplyPasteUndoRedoResponse,
    AuditEntriesResponse, AuditEntryResponse, BatchWriteRowsRequest, BatchWriteRowsResponse,
    ColumnSchemaResponse, CreateRowRequest, CreateTableRequest, CreateViewRequest,
    DeleteFormulaColumnResponse, DeleteRowQuery, DeleteRowsByIdsRequest, DeleteRowsResponse,
    EvaluateFilterFormulaRequest, EvaluateFilterFormulaResponse, EvaluateFormulasRequest,
    EvaluateFormulasResponse, FetchRowResponse, FetchRowsByIdsRequest,
    FetchRowsResponse, ImportRowsAtomicRequest, ImportRowsAtomicResponse, ListTablesResponse,
    ListViewsResponse, ListWidgetLinksResponse, LoadPageLayoutResponse, MoveNodeRequest,
    PasteRowsAtomicRequest, PasteRowsAtomicResponse, PreviewDefaultFormulaRequest,
    PreviewDefaultFormulaResponse, PreviewFormulaRequest, PreviewFormulaResponse,
    PreviewTriggerFormulaRequest, PreviewTriggerFormulaResponse, QuerySubtreeIdsQuery, QuerySubtreeIdsResponse, ReorderViewsRequest,
    ReplaceWidgetLinksRequest, RestoreRowsRequest,
    RollbackRowRequest, RollbackRowResponse, RowResponse, RowWriteResponse, SavePageLayoutRequest,
    SavePageLayoutResponse, SeedSampleTablesResponse, SeedStressTableRequest,
    SeedStressTableResponse, SubtreeIdEntry, TableSchemaResponse, TableSnapshotResponse,
    UpdateColumnRequest, UpdateRowRequest, UpdateTableMetaRequest, UpdateViewRequest,
    UpsertFormulaColumnRequest, ViewResponse,
};
use teabloom_core::{
    CoreError, CoreService, EVENTS_PATH, FormulaClock, HEALTH_PATH, HealthResponse, RealtimeEvent,
    RowId, SortOrderPlan, SseEvent, current_app_version,
};
use teabloom_mcp::TeabloomMcpServer;
use tokio::sync::broadcast;
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

use crate::auth::{
    AuthState, auth_middleware, create_token_handler, delete_token_handler, list_tokens_handler,
    login_handler, logout_handler, me_handler,
};
use crate::error::{AppError, AppResult};
use crate::static_files::{StaticFilesConfig, serve_static_fallback};

/// Default SSE keep-alive heartbeat interval.
pub const DEFAULT_SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);

/// Maximum HTTP request body size (16 MiB — accommodates 10 MiB CSV/JSON imports with JSON overhead).
pub const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub core: Arc<CoreService>,
    pub events_tx: broadcast::Sender<RealtimeEvent>,
    pub sse_heartbeat_interval: Duration,
    pub auth: Arc<AuthState>,
    pub static_files: Option<Arc<StaticFilesConfig>>,
}

impl AppState {
    pub fn new(core: Arc<CoreService>, events_tx: broadcast::Sender<RealtimeEvent>) -> Self {
        Self {
            core,
            events_tx,
            sse_heartbeat_interval: DEFAULT_SSE_HEARTBEAT_INTERVAL,
            auth: Arc::new(AuthState::anonymous_loopback()),
            static_files: None,
        }
    }

    pub fn with_sse_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.sse_heartbeat_interval = interval;
        self
    }

    pub fn with_auth(mut self, auth: Arc<AuthState>) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_static_files(mut self, static_files: Option<Arc<StaticFilesConfig>>) -> Self {
        self.static_files = static_files;
        self
    }
}

/// Build the unified `teabloom-server` router:
/// - `GET /healthz` (public)
/// - `POST /api/v1/auth/login` (public, rate-limited)
/// - `/api/v1/*` REST API + `/api/v1/auth/{logout,me,tokens}` (auth-protected, Brotli/Gzip)
/// - `GET /api/v1/events` SSE realtime change stream (auth-protected, uncompressed)
/// - `/mcp` Streamable HTTP MCP server sharing the exact same `Arc<CoreService>` (auth-protected)
/// - Optional pre-compressed static asset hosting + SPA fallback (never intercepts `/api/*` or `/mcp`)
pub fn build_router(state: AppState, mcp_config: StreamableHttpServerConfig) -> Router {
    let auth = state.auth.clone();
    let static_files = state.static_files.clone();

    let public_routes = Router::new()
        .route(HEALTH_PATH, get(healthz))
        .with_state(state.clone())
        .merge(
            Router::new()
                .route("/api/v1/auth/login", post(login_handler))
                .with_state(auth.clone()),
        );

    let auth_protected_routes = Router::new()
        .route("/api/v1/auth/logout", post(logout_handler))
        .route("/api/v1/auth/me", get(me_handler))
        .route(
            "/api/v1/auth/tokens",
            get(list_tokens_handler).post(create_token_handler),
        )
        .route("/api/v1/auth/tokens/{id}", delete(delete_token_handler))
        .with_state(auth.clone());

    let rest_routes = Router::new()
        // Tables & Schema DDL
        .route("/api/v1/tables", get(list_tables).post(create_table))
        .route(
            "/api/v1/tables/{table}",
            patch(update_table_meta).delete(drop_table),
        )
        .route("/api/v1/tables/{table}/schema", get(load_table_schema))
        .route("/api/v1/tables/{table}/snapshot", get(load_table_snapshot))
        .route("/api/v1/tables/{table}/columns", post(add_column))
        .route(
            "/api/v1/tables/{table}/columns/{column}",
            patch(update_column).delete(drop_column),
        )
        .route(
            "/api/v1/tables/{table}/formulas/{column}",
            put(upsert_formula_column).delete(delete_formula_column),
        )
        .route(
            "/api/v1/tables/{table}/formulas/evaluate",
            post(evaluate_formulas),
        )
        .route(
            "/api/v1/tables/{table}/formulas/preview",
            post(preview_formula),
        )
        .route(
            "/api/v1/tables/{table}/formulas/preview-default",
            post(preview_default_formula),
        )
        .route(
            "/api/v1/tables/{table}/formulas/preview-trigger",
            post(preview_trigger_formula),
        )
        .route(
            "/api/v1/tables/{table}/evaluate-filter",
            post(evaluate_filter_formula),
        )
        // Rows CRUD, Tree & Atomic Bulk Ops
        .route("/api/v1/tables/{table}/rows", post(create_row))
        .route("/api/v1/tables/{table}/rows/by-ids", post(fetch_rows_by_ids))
        .route("/api/v1/tables/{table}/rows/restore", post(restore_rows))
        .route("/api/v1/tables/{table}/rows/batch", post(batch_write_rows))
        .route("/api/v1/tables/{table}/rows/import", post(import_rows_atomic))
        .route(
            "/api/v1/tables/{table}/rows/delete-batch",
            post(delete_rows_by_ids),
        )
        .route("/api/v1/tables/{table}/rows/paste", post(paste_rows_atomic))
        .route(
            "/api/v1/tables/{table}/rows/paste-undo-redo",
            post(apply_paste_undo_redo),
        )
        .route(
            "/api/v1/tables/{table}/rows/{row_id}",
            get(fetch_row_by_id).patch(update_row).delete(delete_row),
        )
        .route(
            "/api/v1/tables/{table}/rows/{row_id}/adjust-numeric",
            post(adjust_numeric),
        )
        .route("/api/v1/tables/{table}/rows/{row_id}/move", post(move_node))
        .route(
            "/api/v1/tables/{table}/rows/{row_id}/history",
            get(list_row_history),
        )
        .route("/api/v1/tables/{table}/subtree-ids", get(query_subtree_ids))
        .route("/api/v1/tables/{table}/audit", get(list_table_recent_audit))
        // Views
        .route(
            "/api/v1/tables/{table}/views",
            get(list_views).post(create_view),
        )
        .route("/api/v1/tables/{table}/views/reorder", put(reorder_views))
        .route(
            "/api/v1/views/{view_id}",
            get(get_view).patch(update_view).delete(delete_view),
        )
        // Page Layouts & Widget Links
        .route(
            "/api/v1/layouts/{name}",
            get(load_page_layout).put(save_page_layout),
        )
        .route(
            "/api/v1/pages/{page_key}/widget-links",
            get(list_widget_links).put(replace_widget_links),
        )
        // Row-Level Audit & Rollback
        .route("/api/v1/audit/{audit_id}", get(get_audit_entry))
        .route("/api/v1/audit/{audit_id}/rollback", post(rollback_row))
        // Seeding
        .route("/api/v1/seed/samples", post(seed_sample_tables))
        .route("/api/v1/seed/stress", post(seed_stress_table))
        .layer(CompressionLayer::new())
        .with_state(state.clone());

    let sse_routes = Router::new()
        .route(EVENTS_PATH, get(sse_events))
        .with_state(state.clone());

    let core_for_mcp = state.core.clone();
    let mcp_service = StreamableHttpService::new(
        move || Ok(TeabloomMcpServer::new(core_for_mcp.clone())),
        Arc::new(LocalSessionManager::default()),
        mcp_config,
    );

    let protected_routes = Router::new()
        .merge(auth_protected_routes)
        .merge(rest_routes)
        .merge(sse_routes)
        .nest_service("/mcp", mcp_service)
        .route("/api/v1/{*rest}", any(api_not_found))
        .layer(middleware::from_fn_with_state(auth, auth_middleware));

    let mut app = Router::new()
        .merge(public_routes)
        .merge(protected_routes);

    if let Some(static_cfg) = static_files {
        let fallback_router = Router::new()
            .fallback(serve_static_fallback)
            .with_state(static_cfg);
        app = app.fallback_service(fallback_router);
    }

    app.layer(RequestBodyLimitLayer::new(MAX_REQUEST_BODY_BYTES))
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
}

// ===========================================================================
// Health
// ===========================================================================

async fn healthz(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: current_app_version().to_string(),
        store_kind: state.core.backend_kind(),
    })
}

async fn api_not_found(uri: axum::http::Uri) -> (StatusCode, Json<teabloom_core::ApiError>) {
    (
        StatusCode::NOT_FOUND,
        Json(teabloom_core::ApiError::new(
            teabloom_core::ApiErrorCode::NotFound,
            format!("Endpoint `{}` not found", uri.path()),
        )),
    )
}

// ===========================================================================
// SSE Realtime Change Stream (/api/v1/events)
// ===========================================================================

type SseStream = Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>;

async fn sse_events(State(state): State<AppState>) -> Sse<SseStream> {
    let mut rx = state.events_tx.subscribe();
    let heartbeat_interval = state.sse_heartbeat_interval;

    let stream = async_stream_sse(move |tx| async move {
        let mut ticker = tokio::time::interval(heartbeat_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume the immediate zero-delay tick so heartbeats fire at `heartbeat_interval`.
        ticker.tick().await;

        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let hb = SseEvent::Heartbeat {
                        server_time_ms: Utc::now().timestamp_millis(),
                    };
                    if let Ok(json) = serde_json::to_string(&hb) {
                        let ev = Event::default().event(hb.event_name()).data(json);
                        if tx.send(Ok(ev)).await.is_err() {
                            break;
                        }
                    }
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(realtime_event) => {
                            let sse_ev = SseEvent::from(realtime_event);
                            if let Ok(json) = serde_json::to_string(&sse_ev) {
                                let ev = Event::default().event(sse_ev.event_name()).data(json);
                                if tx.send(Ok(ev)).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::debug!(skipped, "SSE subscriber lagged; emitting reconnected");
                            let sse_ev = SseEvent::Reconnected;
                            if let Ok(json) = serde_json::to_string(&sse_ev) {
                                let ev = Event::default().event(sse_ev.event_name()).data(json);
                                if tx.send(Ok(ev)).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            break;
                        }
                    }
                }
            }
        }
    });

    Sse::new(stream)
}

fn async_stream_sse<F, Fut>(producer: F) -> SseStream
where
    F: FnOnce(tokio::sync::mpsc::Sender<Result<Event, Infallible>>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(producer(tx));
    Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))
}

// ===========================================================================
// Table & Column DDL
// ===========================================================================

async fn list_tables(State(state): State<AppState>) -> AppResult<Json<ListTablesResponse>> {
    let tables = state.core.list_tables().await?;
    Ok(Json(ListTablesResponse { tables }))
}

async fn create_table(
    State(state): State<AppState>,
    Json(req): Json<CreateTableRequest>,
) -> AppResult<(StatusCode, Json<TableSchemaResponse>)> {
    let schema = state.core.create_table(&req.def).await?;
    Ok((StatusCode::CREATED, Json(TableSchemaResponse { schema })))
}

async fn load_table_schema(
    State(state): State<AppState>,
    Path(table): Path<String>,
) -> AppResult<Json<TableSchemaResponse>> {
    let schema = state.core.describe_table(&table).await?;
    Ok(Json(TableSchemaResponse { schema }))
}

#[derive(Debug, Deserialize)]
struct SnapshotQuery {
    #[serde(default = "default_true")]
    evaluate_formulas: bool,
}

fn default_true() -> bool {
    true
}

async fn load_table_snapshot(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Query(query): Query<SnapshotQuery>,
) -> AppResult<Json<TableSnapshotResponse>> {
    let snapshot = if query.evaluate_formulas {
        let (snap, _, _) = state.core.load_evaluated_snapshot(&table).await?;
        snap
    } else {
        state.core.load_table_snapshot(&table).await?
    };
    Ok(Json(TableSnapshotResponse::from_snapshot(&snapshot)))
}

async fn update_table_meta(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<UpdateTableMetaRequest>,
) -> AppResult<StatusCode> {
    state
        .core
        .update_table_meta(&table, &req.display_name, req.tree_enabled)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn drop_table(
    State(state): State<AppState>,
    Path(table): Path<String>,
) -> AppResult<StatusCode> {
    state.core.drop_table(&table).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn add_column(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<AddColumnRequest>,
) -> AppResult<(StatusCode, Json<ColumnSchemaResponse>)> {
    let col = state.core.add_column(&table, &req.def).await?;
    Ok((StatusCode::CREATED, Json(col)))
}

async fn update_column(
    State(state): State<AppState>,
    Path((table, column)): Path<(String, String)>,
    Json(req): Json<UpdateColumnRequest>,
) -> AppResult<Json<ColumnSchemaResponse>> {
    let col = state.core.update_column(&table, &column, &req.patch).await?;
    Ok(Json(col))
}

async fn drop_column(
    State(state): State<AppState>,
    Path((table, column)): Path<(String, String)>,
) -> AppResult<StatusCode> {
    state.core.drop_column(&table, &column).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn upsert_formula_column(
    State(state): State<AppState>,
    Path((table, column)): Path<(String, String)>,
    Json(req): Json<UpsertFormulaColumnRequest>,
) -> AppResult<Json<ColumnSchemaResponse>> {
    let col_name = if req.col_name.is_empty() {
        column.as_str()
    } else if req.col_name != column {
        return Err(AppError(CoreError::InvalidValue {
            column: "col_name".to_string(),
            expected: column,
            detail: format!(
                "request body col_name `{}` does not match path column",
                req.col_name
            ),
        }));
    } else {
        req.col_name.as_str()
    };
    let res = state
        .core
        .upsert_formula_column(
            &table,
            col_name,
            &req.display_name,
            &req.formula_expr,
            req.unit,
        )
        .await?;
    Ok(Json(res.column))
}

async fn delete_formula_column(
    State(state): State<AppState>,
    Path((table, column)): Path<(String, String)>,
) -> AppResult<Json<DeleteFormulaColumnResponse>> {
    let deleted = state.core.delete_formula_column(&table, &column).await?;
    Ok(Json(DeleteFormulaColumnResponse { deleted }))
}

async fn evaluate_formulas(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<EvaluateFormulasRequest>,
) -> AppResult<Json<EvaluateFormulasResponse>> {
    let computed = state
        .core
        .evaluate_table_formulas(&table, &req.row_ids)
        .await?;
    Ok(Json(EvaluateFormulasResponse { table, computed }))
}

async fn preview_formula(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<PreviewFormulaRequest>,
) -> AppResult<Json<PreviewFormulaResponse>> {
    let samples = state
        .core
        .preview_formula_column(
            &table,
            &req.col_name,
            &req.display_name,
            &req.formula_expr,
            req.unit,
            req.sample_limit.unwrap_or(5),
        )
        .await?;
    Ok(Json(PreviewFormulaResponse { samples }))
}

async fn preview_default_formula(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<PreviewDefaultFormulaRequest>,
) -> AppResult<Json<PreviewDefaultFormulaResponse>> {
    let _ = state.core.describe_table(&table).await?;
    let value = state.core.preview_default_formula(&table, &req).await?;
    Ok(Json(PreviewDefaultFormulaResponse { value }))
}

async fn preview_trigger_formula(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<PreviewTriggerFormulaRequest>,
) -> AppResult<Json<PreviewTriggerFormulaResponse>> {
    let _ = state.core.describe_table(&table).await?;
    let outcome = state.core.preview_trigger_formula(&table, &req).await?;
    Ok(Json(PreviewTriggerFormulaResponse::from_outcome(
        outcome,
        &req.sample_value,
    )))
}

async fn evaluate_filter_formula(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<EvaluateFilterFormulaRequest>,
) -> AppResult<Json<EvaluateFilterFormulaResponse>> {
    let result = state.core.evaluate_filter_formula(&table, &req).await?;
    Ok(Json(result))
}

// ===========================================================================
// Rows CRUD, Tree & Atomic Bulk Operations
// ===========================================================================

async fn create_row(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<CreateRowRequest>,
) -> AppResult<(StatusCode, Json<RowWriteResponse>)> {
    let clock = FormulaClock::from_optional_local_date(req.local_date.as_deref())?;
    let schema = state.core.describe_table(&table).await?;
    let row = state
        .core
        .create_row_with_schema_and_options_detailed(
            &schema,
            &req.values,
            req.parent_id,
            req.sort_order,
            Some(&clock),
            req.skip_triggers,
        )
        .await?;
    Ok((StatusCode::CREATED, Json(row)))
}

async fn fetch_row_by_id(
    State(state): State<AppState>,
    Path((table, row_id)): Path<(String, RowId)>,
) -> AppResult<Json<FetchRowResponse>> {
    let schema = state.core.describe_table(&table).await?;
    let row = state.core.fetch_row_by_id(&schema, row_id).await?;
    Ok(Json(FetchRowResponse { row }))
}

async fn update_row(
    State(state): State<AppState>,
    Path((table, row_id)): Path<(String, RowId)>,
    Json(req): Json<UpdateRowRequest>,
) -> AppResult<Json<RowWriteResponse>> {
    let clock = FormulaClock::from_optional_local_date(req.local_date.as_deref())?;
    let schema = state.core.describe_table(&table).await?;
    let row = state
        .core
        .update_row_with_options_detailed(
            &schema,
            row_id,
            &req.patch,
            req.expected_row_version,
            Some(&clock),
            req.skip_triggers,
        )
        .await?;
    Ok(Json(row))
}

async fn delete_row(
    State(state): State<AppState>,
    Path((table, row_id)): Path<(String, RowId)>,
    Query(query): Query<DeleteRowQuery>,
) -> AppResult<Json<DeleteRowsResponse>> {
    let deleted_count = state.core.delete_row(&table, row_id, query.policy).await?;
    Ok(Json(DeleteRowsResponse { deleted_count }))
}

async fn adjust_numeric(
    State(state): State<AppState>,
    Path((table, row_id)): Path<(String, RowId)>,
    Json(req): Json<AdjustNumericRequest>,
) -> AppResult<Json<RowWriteResponse>> {
    let clock = FormulaClock::from_optional_local_date(req.local_date.as_deref())?;
    let row = state
        .core
        .adjust_numeric_with_clock_detailed(
            &table,
            row_id,
            &req.column_name,
            req.delta,
            req.min_value,
            req.max_value,
            Some(&clock),
        )
        .await?;
    Ok(Json(row))
}

async fn move_node(
    State(state): State<AppState>,
    Path((table, row_id)): Path<(String, RowId)>,
    Json(req): Json<MoveNodeRequest>,
) -> AppResult<Json<RowResponse>> {
    let plan = if req.sibling_rebalance.is_empty() {
        SortOrderPlan::Single(req.new_sort_order)
    } else {
        SortOrderPlan::Rebalance {
            updates: req.sibling_rebalance,
            new_order: req.new_sort_order,
        }
    };
    let row = state
        .core
        .move_node_with_rebalance(&table, row_id, req.new_parent_id, &plan)
        .await?;
    Ok(Json(row))
}

async fn fetch_rows_by_ids(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<FetchRowsByIdsRequest>,
) -> AppResult<Json<FetchRowsResponse>> {
    let schema = state.core.describe_table(&table).await?;
    let rows = state.core.fetch_rows_by_ids(&schema, &req.row_ids).await?;
    Ok(Json(FetchRowsResponse { rows }))
}

async fn query_subtree_ids(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Query(query): Query<QuerySubtreeIdsQuery>,
) -> AppResult<Json<QuerySubtreeIdsResponse>> {
    let pairs = state
        .core
        .query_subtree_ids(&table, query.root_id, query.max_depth)
        .await?;
    let entries = pairs
        .into_iter()
        .map(|(row_id, depth)| SubtreeIdEntry { row_id, depth })
        .collect();
    Ok(Json(QuerySubtreeIdsResponse { entries }))
}

async fn restore_rows(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<RestoreRowsRequest>,
) -> AppResult<Json<FetchRowsResponse>> {
    let rows = state
        .core
        .restore_rows(&table, &req.rows, &req.reparented_children)
        .await?;
    Ok(Json(FetchRowsResponse { rows }))
}

async fn batch_write_rows(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<BatchWriteRowsRequest>,
) -> AppResult<Json<BatchWriteRowsResponse>> {
    let clock = FormulaClock::from_optional_local_date(req.local_date.as_deref())?;
    let res = state
        .core
        .batch_write_rows_with_options(
            &table,
            &req.ops,
            req.audit_override.as_ref(),
            Some(&clock),
            req.skip_triggers,
        )
        .await?;
    Ok(Json(res))
}

async fn import_rows_atomic(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<ImportRowsAtomicRequest>,
) -> AppResult<Json<ImportRowsAtomicResponse>> {
    let clock = FormulaClock::from_optional_local_date(req.local_date.as_deref())?;
    let res = state
        .core
        .import_rows_with_audit_and_clock(
            &table,
            &req.plan,
            req.audit_override.as_ref(),
            Some(&clock),
        )
        .await?;
    Ok(Json(res))
}

async fn delete_rows_by_ids(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<DeleteRowsByIdsRequest>,
) -> AppResult<Json<DeleteRowsResponse>> {
    let deleted_count = state
        .core
        .delete_rows_by_ids_with_audit(
            &table,
            &req.root_ids,
            req.policy,
            req.audit_override.as_ref(),
        )
        .await?;
    Ok(Json(DeleteRowsResponse { deleted_count }))
}

async fn paste_rows_atomic(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<PasteRowsAtomicRequest>,
) -> AppResult<Json<PasteRowsAtomicResponse>> {
    let clock = FormulaClock::from_optional_local_date(req.local_date.as_deref())?;
    let res = state
        .core
        .paste_rows_with_audit_and_clock(
            &table,
            &req.plan,
            req.audit_override.as_ref(),
            Some(&clock),
        )
        .await?;
    Ok(Json(res))
}

async fn apply_paste_undo_redo(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<ApplyPasteUndoRedoRequest>,
) -> AppResult<Json<ApplyPasteUndoRedoResponse>> {
    let res = state
        .core
        .apply_paste_undo_redo_with_audit(
            &table,
            &req.updates,
            &req.delete_ids,
            &req.restore_rows,
            req.audit_override.as_ref(),
        )
        .await?;
    Ok(Json(res))
}

// ===========================================================================
// Views
// ===========================================================================

async fn list_views(
    State(state): State<AppState>,
    Path(table): Path<String>,
) -> AppResult<Json<ListViewsResponse>> {
    let views = state.core.list_views(&table).await?;
    Ok(Json(ListViewsResponse { views }))
}

async fn create_view(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<CreateViewRequest>,
) -> AppResult<(StatusCode, Json<ViewResponse>)> {
    let view = state
        .core
        .create_view(&table, &req.name, req.view_type, &req.config)
        .await?;
    Ok((StatusCode::CREATED, Json(view)))
}

async fn get_view(
    State(state): State<AppState>,
    Path(view_id): Path<i64>,
) -> AppResult<Json<ViewResponse>> {
    let view = state.core.get_view(view_id).await?;
    Ok(Json(view))
}

async fn update_view(
    State(state): State<AppState>,
    Path(view_id): Path<i64>,
    Json(req): Json<UpdateViewRequest>,
) -> AppResult<Json<ViewResponse>> {
    let view = state
        .core
        .update_view(
            view_id,
            req.name.as_deref(),
            req.view_type,
            req.config.as_ref(),
        )
        .await?;
    Ok(Json(view))
}

async fn delete_view(
    State(state): State<AppState>,
    Path(view_id): Path<i64>,
) -> AppResult<StatusCode> {
    state.core.delete_view(view_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn reorder_views(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Json(req): Json<ReorderViewsRequest>,
) -> AppResult<Json<ListViewsResponse>> {
    let views = state.core.reorder_views(&table, &req.view_ids).await?;
    Ok(Json(ListViewsResponse { views }))
}

// ===========================================================================
// Page Layouts & Widget Links
// ===========================================================================

async fn load_page_layout(
    State(state): State<AppState>,
    Path(page_key): Path<String>,
) -> AppResult<Json<LoadPageLayoutResponse>> {
    let layout = state.core.load_page_layout(&page_key).await?;
    Ok(Json(LoadPageLayoutResponse { layout }))
}

async fn save_page_layout(
    State(state): State<AppState>,
    Path(page_key): Path<String>,
    Json(req): Json<SavePageLayoutRequest>,
) -> AppResult<Json<SavePageLayoutResponse>> {
    let layout = state
        .core
        .save_page_layout(&page_key, &req.dock_state_json)
        .await?;
    Ok(Json(layout))
}

fn parse_page_id(raw: &str) -> AppResult<i64> {
    raw.parse::<i64>().map_err(|_| {
        AppError(CoreError::InvalidValue {
            column: "page_id".to_string(),
            expected: "integer".to_string(),
            detail: format!("invalid page_id `{raw}`"),
        })
    })
}

async fn list_widget_links(
    State(state): State<AppState>,
    Path(page_key): Path<String>,
) -> AppResult<Json<ListWidgetLinksResponse>> {
    let page_id = parse_page_id(&page_key)?;
    let links = state.core.list_widget_links(page_id).await?;
    Ok(Json(ListWidgetLinksResponse { links }))
}

async fn replace_widget_links(
    State(state): State<AppState>,
    Path(page_key): Path<String>,
    Json(req): Json<ReplaceWidgetLinksRequest>,
) -> AppResult<Json<ListWidgetLinksResponse>> {
    let page_id = parse_page_id(&page_key)?;
    let links = state.core.replace_widget_links(page_id, &req.links).await?;
    Ok(Json(ListWidgetLinksResponse { links }))
}

// ===========================================================================
// Row-Level Audit & Rollback
// ===========================================================================

#[derive(Debug, Deserialize)]
struct RowHistoryQueryParams {
    #[serde(default = "default_audit_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
}

#[derive(Debug, Deserialize)]
struct TableAuditQueryParams {
    #[serde(default)]
    actor_filter: Option<teabloom_core::ActorSource>,
    #[serde(default = "default_audit_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
}

fn default_audit_limit() -> usize {
    50
}

async fn list_row_history(
    State(state): State<AppState>,
    Path((table, row_id)): Path<(String, RowId)>,
    Query(query): Query<RowHistoryQueryParams>,
) -> AppResult<Json<AuditEntriesResponse>> {
    let entries = state
        .core
        .list_row_history(&table, row_id, query.limit, query.offset)
        .await?;
    Ok(Json(AuditEntriesResponse { entries }))
}

async fn list_table_recent_audit(
    State(state): State<AppState>,
    Path(table): Path<String>,
    Query(query): Query<TableAuditQueryParams>,
) -> AppResult<Json<AuditEntriesResponse>> {
    let entries = state
        .core
        .list_table_recent_audit(&table, query.actor_filter, query.limit, query.offset)
        .await?;
    Ok(Json(AuditEntriesResponse { entries }))
}

async fn get_audit_entry(
    State(state): State<AppState>,
    Path(audit_id): Path<i64>,
) -> AppResult<Json<AuditEntryResponse>> {
    let entry = state.core.get_audit_entry(audit_id).await?;
    Ok(Json(AuditEntryResponse { entry }))
}

async fn rollback_row(
    State(state): State<AppState>,
    Path(audit_id): Path<i64>,
    Json(req): Json<RollbackRowRequest>,
) -> AppResult<Json<RollbackRowResponse>> {
    let res = state
        .core
        .rollback_row_to_audit(audit_id, req.detail.as_deref())
        .await?;
    Ok(Json(res))
}

// ===========================================================================
// Seeding
// ===========================================================================

async fn seed_sample_tables(
    State(state): State<AppState>,
) -> AppResult<Json<SeedSampleTablesResponse>> {
    let created_tables = state.core.seed_sample_tables().await?;
    Ok(Json(SeedSampleTablesResponse { created_tables }))
}

async fn seed_stress_table(
    State(state): State<AppState>,
    Json(req): Json<SeedStressTableRequest>,
) -> AppResult<Json<SeedStressTableResponse>> {
    let inserted_rows = state
        .core
        .seed_stress_table(&req.table_name, req.total_rows)
        .await?;
    Ok(Json(SeedStressTableResponse { inserted_rows }))
}
