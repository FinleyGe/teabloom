//! Cross-platform HTTP JSON + SSE [`WorkspaceStore`] implementation (`RemoteHttpStore`).
//!
//! Enables [`crate::CoreService`] and GPUI UI (both native desktop and `wasm32-unknown-unknown`
//! browser builds) to talk to `teabloom-server` using the shared Wire DTOs in [`crate::protocol`].
//!
//! - On `wasm32` (`cfg(target_family = "wasm")`): uses browser `fetch` with
//!   `credentials: "include"` (for `HttpOnly` session cookies) and `EventSource` on
//!   `/api/v1/events`.
//! - On native (`cfg(feature = "native")`): reuses workspace `hyper` + `hyper-rustls` + `tokio`
//!   with exponential-backoff SSE reconnection.
//! - Custom / mock transports can be injected via [`RemoteHttpStore::with_transport`] for
//!   deterministic unit and contract testing on any target.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::{Url, form_urlencoded};

use crate::error::{CoreError, Result};
use crate::formula::FormulaClock;
use crate::import_export::{
    ImportCommitPlan, ImportCommitResult, PasteCommitPlan, PasteCommitResult, PasteUndoRedoResult,
};
use crate::model::{
    ActorSource, AuditContext, BatchRowOp, BatchWriteResult, CellValue, ChildDeletePolicy,
    ColumnSchema, ColumnUpdatePatch, NewColumnDef, NewTableDef, PageLayout, RollbackResult,
    RowAuditEntry, RowData, RowId, TableSchema, TableSummary, ViewConfig, ViewDef, ViewType,
    WidgetLink,
};
use crate::protocol::{
    API_PREFIX, AddColumnRequest, AdjustNumericRequest, ApiError, ApplyPasteUndoRedoRequest,
    AuditEntriesResponse, AuditEntryResponse, BatchWriteRowsRequest, CreateRowRequest,
    CreateTableRequest, CreateViewRequest, DeleteFormulaColumnResponse, DeleteRowsByIdsRequest,
    DeleteRowsResponse, EVENTS_PATH, EvaluateFilterFormulaRequest, EvaluateFilterFormulaResponse,
    EvaluateFormulasRequest, EvaluateFormulasResponse,
    FetchRowResponse, FetchRowsByIdsRequest, FetchRowsResponse, HEADER_ACTOR_DETAIL,
    HEADER_ACTOR_SOURCE, HEADER_REQUEST_ID, HEALTH_PATH, HealthResponse, ImportRowsAtomicRequest,
    ListTablesResponse, ListViewsResponse, ListWidgetLinksResponse, LoadPageLayoutResponse,
    MoveNodeRequest, PasteRowsAtomicRequest, PreviewDefaultFormulaRequest,
    PreviewDefaultFormulaResponse, PreviewFormulaRequest, PreviewFormulaResponse,
    PreviewTriggerFormulaRequest, PreviewTriggerFormulaResponse,
    QuerySubtreeIdsResponse, ReorderViewsRequest, ReplaceWidgetLinksRequest, RestoreRowsRequest,
    RollbackRowRequest, SavePageLayoutRequest, SeedSampleTablesResponse, SeedStressTableRequest,
    SeedStressTableResponse, SseEvent, TableSchemaResponse, TableSnapshotResponse,
    UpdateColumnRequest, UpdateRowRequest, UpdateTableMetaRequest, UpdateViewRequest,
    UpsertFormulaColumnRequest,
};
use crate::realtime::RealtimeEvent;
use crate::store::{ChangeReceiver, ChangeSubscriber, MaybeSendSync, StoreKind, WorkspaceStore};
use crate::tree::TableSnapshot;

/// Default per-request HTTP timeout in milliseconds.
pub const DEFAULT_REMOTE_TIMEOUT_MS: u64 = 30_000;
/// Default initial SSE reconnect backoff in milliseconds.
pub const DEFAULT_SSE_RECONNECT_INITIAL_MS: u64 = 250;
/// Default maximum SSE reconnect backoff in milliseconds.
pub const DEFAULT_SSE_RECONNECT_MAX_MS: u64 = 5_000;

/// HTTP method subset used by [`RemoteHttpStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// Transport-agnostic outgoing HTTP JSON request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// Transport-agnostic HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

/// Minimal cross-platform HTTP + SSE transport abstraction.
///
/// Implemented by `BrowserFetchTransport` on `wasm32` and `HyperHttpTransport` on `native`.
/// Callers and tests may supply custom implementations via [`RemoteHttpStore::with_transport`].
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
pub trait HttpTransport: MaybeSendSync {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse>;

    fn subscribe_sse(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
    ) -> Result<Option<ChangeReceiver>>;
}

/// Configuration for [`RemoteHttpStore`].
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteStoreConfig {
    /// Normalized server origin (e.g. `https://teabloom.example.com`, `http://127.0.0.1:8080`,
    /// or `""` / `"/prefix"` for same-origin browser requests). Never ends with `/`.
    pub base_url: String,
    /// Audit attribution forwarded via headers and write request bodies.
    pub audit_context: AuditContext,
    /// Optional Bearer token for non-cookie clients (native desktop / CLI / automation).
    pub bearer_token: Option<String>,
    /// Per-request timeout in milliseconds (enforced on native transport).
    pub request_timeout_ms: u64,
    /// Whether `ChangeSubscriber::subscribe_changes` opens an SSE stream to `/api/v1/events`.
    pub sse_enabled: bool,
    /// Initial reconnect backoff for SSE streams (native transport).
    pub sse_reconnect_initial_ms: u64,
    /// Maximum reconnect backoff for SSE streams (native transport).
    pub sse_reconnect_max_ms: u64,
}

impl fmt::Debug for RemoteStoreConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteStoreConfig")
            .field("base_url", &self.base_url)
            .field("audit_context", &self.audit_context)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("sse_enabled", &self.sse_enabled)
            .field("sse_reconnect_initial_ms", &self.sse_reconnect_initial_ms)
            .field("sse_reconnect_max_ms", &self.sse_reconnect_max_ms)
            .finish()
    }
}

impl RemoteStoreConfig {
    /// Validate and normalize a remote `teabloom-server` base URL.
    ///
    /// Accepts:
    /// - Absolute `http://` or `https://` URLs without embedded credentials, query, or fragment.
    /// - Empty string `""` or root-relative prefix `"/..."` (for same-origin WASM deployments).
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        let normalized = normalize_base_url(&base_url.into())?;
        Ok(Self {
            base_url: normalized,
            audit_context: AuditContext::desktop(),
            bearer_token: None,
            request_timeout_ms: DEFAULT_REMOTE_TIMEOUT_MS,
            sse_enabled: true,
            sse_reconnect_initial_ms: DEFAULT_SSE_RECONNECT_INITIAL_MS,
            sse_reconnect_max_ms: DEFAULT_SSE_RECONNECT_MAX_MS,
        })
    }

    /// Create a same-origin configuration (`base_url = ""`) for browser WASM builds where
    /// `/api/v1/...` and `/api/v1/events` are served from the current origin.
    pub fn same_origin() -> Self {
        Self {
            base_url: String::new(),
            audit_context: AuditContext::desktop(),
            bearer_token: None,
            request_timeout_ms: DEFAULT_REMOTE_TIMEOUT_MS,
            sse_enabled: true,
            sse_reconnect_initial_ms: DEFAULT_SSE_RECONNECT_INITIAL_MS,
            sse_reconnect_max_ms: DEFAULT_SSE_RECONNECT_MAX_MS,
        }
    }

    pub fn with_audit_context(mut self, audit_context: AuditContext) -> Self {
        self.audit_context = audit_context;
        self
    }

    pub fn with_bearer_token(mut self, token: Option<String>) -> Self {
        self.bearer_token = token.and_then(|t| {
            let trimmed = t.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });
        self
    }

    pub fn with_request_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.request_timeout_ms = timeout_ms.max(100);
        self
    }

    pub fn with_sse_enabled(mut self, enabled: bool) -> Self {
        self.sse_enabled = enabled;
        self
    }

    pub fn with_sse_reconnect_backoff(mut self, initial_ms: u64, max_ms: u64) -> Self {
        let init = initial_ms.max(50);
        self.sse_reconnect_initial_ms = init;
        self.sse_reconnect_max_ms = max_ms.max(init);
        self
    }
}

/// Normalize and validate `base_url` for [`RemoteStoreConfig`].
pub fn normalize_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.starts_with('/') {
        if trimmed.contains('?') || trimmed.contains('#') || trimmed.contains('\r') || trimmed.contains('\n') {
            return Err(CoreError::ConfigMissing(
                "relative remote base URL must not contain query, fragment, or control chars"
                    .to_string(),
            ));
        }
        return Ok(trimmed.trim_end_matches('/').to_string());
    }

    let parsed = Url::parse(trimmed)
        .map_err(|e| CoreError::ConfigMissing(format!("invalid remote server URL: {e}")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(CoreError::ConfigMissing(format!(
                "unsupported remote server scheme `{other}` (expected http or https)"
            )));
        }
    }
    if parsed.host_str().is_none() {
        return Err(CoreError::ConfigMissing(
            "remote server URL is missing host".to_string(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CoreError::ConfigMissing(
            "remote server URL must not embed credentials; use cookie session or bearer token"
                .to_string(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(CoreError::ConfigMissing(
            "remote server URL must not include query parameters or fragments".to_string(),
        ));
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// Cross-platform remote [`WorkspaceStore`] talking to `teabloom-server` over HTTP JSON + SSE.
#[derive(Clone)]
pub struct RemoteHttpStore {
    config: RemoteStoreConfig,
    transport: Arc<dyn HttpTransport>,
    request_seq: Arc<AtomicU64>,
}

impl fmt::Debug for RemoteHttpStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteHttpStore")
            .field("config", &self.config)
            .finish()
    }
}

impl RemoteHttpStore {
    /// Construct a [`RemoteHttpStore`] using the default platform transport
    /// (`BrowserFetchTransport` on `wasm32`, `HyperHttpTransport` on `native`).
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        let config = RemoteStoreConfig::new(base_url)?;
        Self::from_config(config)
    }

    /// Construct a same-origin [`RemoteHttpStore`] (`base_url = ""`) for browser WASM builds.
    pub fn same_origin() -> Result<Self> {
        Self::from_config(RemoteStoreConfig::same_origin())
    }

    /// Construct a [`RemoteHttpStore`] from a validated [`RemoteStoreConfig`].
    pub fn from_config(config: RemoteStoreConfig) -> Result<Self> {
        let transport = build_default_transport(&config)?;
        Ok(Self::with_transport(config, transport))
    }

    /// Construct a [`RemoteHttpStore`] with an explicit [`HttpTransport`] implementation
    /// (ideal for deterministic mock tests or custom proxies).
    pub fn with_transport(config: RemoteStoreConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            config,
            transport,
            request_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn config(&self) -> &RemoteStoreConfig {
        &self.config
    }

    pub fn with_audit_context(&self, audit_context: AuditContext) -> Self {
        let mut cfg = self.config.clone();
        cfg.audit_context = audit_context;
        Self {
            config: cfg,
            transport: Arc::clone(&self.transport),
            request_seq: Arc::clone(&self.request_seq),
        }
    }

    pub fn with_bearer_token(&self, token: Option<String>) -> Self {
        let cfg = self.config.clone().with_bearer_token(token);
        Self {
            config: cfg,
            transport: Arc::clone(&self.transport),
            request_seq: Arc::clone(&self.request_seq),
        }
    }

    // -----------------------------------------------------------------------
    // Remote-only protocol helpers (health & server-side formula evaluation)
    // -----------------------------------------------------------------------

    /// Probe `GET /healthz` to verify server reachability, version, and backing store kind.
    pub async fn health(&self) -> Result<HealthResponse> {
        self.request_json(HttpMethod::Get, HEALTH_PATH, None::<&()>, None)
            .await
    }

    /// Request server-side QuickJS formula evaluation (`POST /api/v1/tables/{table}/formulas/evaluate`).
    ///
    /// Pass an empty `row_ids` slice to evaluate all rows in the table, or specific row IDs for
    /// incremental recalculation.
    pub async fn evaluate_formulas(
        &self,
        table_name: &str,
        row_ids: &[RowId],
    ) -> Result<EvaluateFormulasResponse> {
        let path = format!(
            "{API_PREFIX}/tables/{}/formulas/evaluate",
            encode_segment(table_name)
        );
        let req = EvaluateFormulasRequest {
            row_ids: row_ids.to_vec(),
        };
        self.request_json(HttpMethod::Post, &path, Some(&req), None)
            .await
    }

    /// Request server-side formula syntax/DAG validation & sample dry-run
    /// (`POST /api/v1/tables/{table}/formulas/preview`).
    pub async fn preview_formula(
        &self,
        table_name: &str,
        req: &PreviewFormulaRequest,
    ) -> Result<PreviewFormulaResponse> {
        let path = format!(
            "{API_PREFIX}/tables/{}/formulas/preview",
            encode_segment(table_name)
        );
        self.request_json(HttpMethod::Post, &path, Some(req), None)
            .await
    }

    /// Request server-side QuickJS validation & preview for a column `default_formula`
    /// (`POST /api/v1/tables/{table}/formulas/preview-default`).
    pub async fn preview_default_formula_remote(
        &self,
        table_name: &str,
        req: &PreviewDefaultFormulaRequest,
    ) -> Result<PreviewDefaultFormulaResponse> {
        let path = format!(
            "{API_PREFIX}/tables/{}/formulas/preview-default",
            encode_segment(table_name)
        );
        let mut req_with_date = req.clone();
        if req_with_date.local_date.is_none() {
            req_with_date.local_date = Some(FormulaClock::now().local_date_string());
        }
        self.request_json(HttpMethod::Post, &path, Some(&req_with_date), None)
            .await
    }

    /// Request server-side QuickJS validation & preview for a column `trigger_formula`
    /// (`POST /api/v1/tables/{table}/formulas/preview-trigger`).
    pub async fn preview_trigger_formula_remote(
        &self,
        table_name: &str,
        req: &PreviewTriggerFormulaRequest,
    ) -> Result<PreviewTriggerFormulaResponse> {
        let path = format!(
            "{API_PREFIX}/tables/{}/formulas/preview-trigger",
            encode_segment(table_name)
        );
        let mut req_with_date = req.clone();
        if req_with_date.local_date.is_none() {
            req_with_date.local_date = Some(FormulaClock::now().local_date_string());
        }
        self.request_json(HttpMethod::Post, &path, Some(&req_with_date), None)
            .await
    }

    /// Request server-side authoritative QuickJS filter formula evaluation
    /// (`POST /api/v1/tables/{table}/evaluate-filter`).
    pub async fn evaluate_filter_formula_remote(
        &self,
        table_name: &str,
        req: &EvaluateFilterFormulaRequest,
    ) -> Result<EvaluateFilterFormulaResponse> {
        let path = format!(
            "{API_PREFIX}/tables/{}/evaluate-filter",
            encode_segment(table_name)
        );
        let mut req_with_date = req.clone();
        if req_with_date.local_date.is_none() {
            req_with_date.local_date = Some(FormulaClock::now().local_date_string());
        }
        self.request_json(HttpMethod::Post, &path, Some(&req_with_date), None)
            .await
    }

    // -----------------------------------------------------------------------
    // Internal request / response pipeline
    // -----------------------------------------------------------------------

    fn build_url(&self, path_and_query: &str) -> String {
        if self.config.base_url.is_empty() {
            path_and_query.to_string()
        } else {
            format!("{}{}", self.config.base_url, path_and_query)
        }
    }

    fn build_headers(
        &self,
        has_body: bool,
        audit_override: Option<&AuditContext>,
    ) -> Vec<(String, String)> {
        let audit = audit_override.unwrap_or(&self.config.audit_context);
        let seq = self.request_seq.fetch_add(1, Ordering::Relaxed);
        let mut headers = Vec::with_capacity(6);
        headers.push(("accept".to_string(), "application/json".to_string()));
        if has_body {
            headers.push(("content-type".to_string(), "application/json".to_string()));
        }
        headers.push((
            HEADER_ACTOR_SOURCE.to_string(),
            audit.source.as_str().to_string(),
        ));
        if let Some(detail) = audit.detail.as_deref() {
            let clean = sanitize_header_value(detail);
            if !clean.is_empty() {
                headers.push((HEADER_ACTOR_DETAIL.to_string(), clean));
            }
        }
        headers.push((HEADER_REQUEST_ID.to_string(), format!("tb-{seq}")));
        if let Some(token) = self.config.bearer_token.as_deref() {
            let clean = sanitize_header_value(token);
            if !clean.is_empty() {
                headers.push(("authorization".to_string(), format!("Bearer {clean}")));
            }
        }
        headers
    }

    fn build_sse_headers(&self) -> Vec<(String, String)> {
        let mut headers = Vec::with_capacity(5);
        headers.push(("accept".to_string(), "text/event-stream".to_string()));
        headers.push(("cache-control".to_string(), "no-cache".to_string()));
        headers.push((
            HEADER_ACTOR_SOURCE.to_string(),
            self.config.audit_context.source.as_str().to_string(),
        ));
        if let Some(detail) = self.config.audit_context.detail.as_deref() {
            let clean = sanitize_header_value(detail);
            if !clean.is_empty() {
                headers.push((HEADER_ACTOR_DETAIL.to_string(), clean));
            }
        }
        if let Some(token) = self.config.bearer_token.as_deref() {
            let clean = sanitize_header_value(token);
            if !clean.is_empty() {
                headers.push(("authorization".to_string(), format!("Bearer {clean}")));
            }
        }
        headers
    }

    async fn send_raw<B: Serialize>(
        &self,
        method: HttpMethod,
        path_and_query: &str,
        body: Option<&B>,
        audit_override: Option<&AuditContext>,
    ) -> Result<HttpResponse> {
        let encoded_body = match body {
            Some(payload) => Some(serde_json::to_string(payload)?),
            None => None,
        };
        let req = HttpRequest {
            method,
            url: self.build_url(path_and_query),
            headers: self.build_headers(encoded_body.is_some(), audit_override),
            body: encoded_body,
        };
        let resp = self.transport.send(req).await?;
        if (200..=299).contains(&resp.status) {
            Ok(resp)
        } else {
            Err(decode_http_error(resp.status, &resp.body))
        }
    }

    async fn request_json<B: Serialize, R: DeserializeOwned>(
        &self,
        method: HttpMethod,
        path_and_query: &str,
        body: Option<&B>,
        audit_override: Option<&AuditContext>,
    ) -> Result<R> {
        let resp = self
            .send_raw(method, path_and_query, body, audit_override)
            .await?;
        serde_json::from_str(&resp.body).map_err(CoreError::Json)
    }

    async fn request_empty<B: Serialize>(
        &self,
        method: HttpMethod,
        path_and_query: &str,
        body: Option<&B>,
        audit_override: Option<&AuditContext>,
    ) -> Result<()> {
        let _ = self
            .send_raw(method, path_and_query, body, audit_override)
            .await?;
        Ok(())
    }

    fn effective_audit(&self, override_ctx: Option<&AuditContext>) -> AuditContext {
        override_ctx
            .cloned()
            .unwrap_or_else(|| self.config.audit_context.clone())
    }
}

impl ChangeSubscriber for RemoteHttpStore {
    fn subscribe_changes(&self) -> Result<Option<ChangeReceiver>> {
        if !self.config.sse_enabled {
            return Ok(None);
        }
        let url = self.build_url(EVENTS_PATH);
        let headers = self.build_sse_headers();
        self.transport.subscribe_sse(&url, headers)
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
impl WorkspaceStore for RemoteHttpStore {
    fn kind(&self) -> StoreKind {
        StoreKind::Remote
    }

    fn connection_uri(&self) -> Option<&str> {
        if self.config.base_url.is_empty() {
            None
        } else {
            Some(self.config.base_url.as_str())
        }
    }

    fn audit_context(&self) -> &AuditContext {
        &self.config.audit_context
    }

    // -----------------------------------------------------------------------
    // Table & Column DDL
    // -----------------------------------------------------------------------

    async fn create_table(&self, def: &NewTableDef) -> Result<TableSchema> {
        let path = format!("{API_PREFIX}/tables");
        let req = CreateTableRequest { def: def.clone() };
        let resp: TableSchemaResponse = self
            .request_json(HttpMethod::Post, &path, Some(&req), None)
            .await?;
        Ok(resp.schema)
    }

    async fn list_tables(&self) -> Result<Vec<TableSummary>> {
        let path = format!("{API_PREFIX}/tables");
        let resp: ListTablesResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp.tables)
    }

    async fn load_table_schema(&self, table_name: &str) -> Result<TableSchema> {
        let path = format!("{API_PREFIX}/tables/{}/schema", encode_segment(table_name));
        let resp: TableSchemaResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp.schema)
    }

    async fn load_table_snapshot(&self, table_name: &str) -> Result<TableSnapshot> {
        let path = format!(
            "{API_PREFIX}/tables/{}/snapshot",
            encode_segment(table_name)
        );
        let resp: TableSnapshotResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp.into_snapshot())
    }

    async fn add_column(&self, table_name: &str, def: &NewColumnDef) -> Result<ColumnSchema> {
        let path = format!("{API_PREFIX}/tables/{}/columns", encode_segment(table_name));
        let req = AddColumnRequest { def: def.clone() };
        self.request_json(HttpMethod::Post, &path, Some(&req), None)
            .await
    }

    async fn update_column(
        &self,
        table_name: &str,
        col_name: &str,
        patch: &ColumnUpdatePatch,
    ) -> Result<ColumnSchema> {
        let path = format!(
            "{API_PREFIX}/tables/{}/columns/{}",
            encode_segment(table_name),
            encode_segment(col_name)
        );
        let req = UpdateColumnRequest {
            patch: patch.clone(),
        };
        self.request_json(HttpMethod::Patch, &path, Some(&req), None)
            .await
    }

    async fn drop_column(&self, table_name: &str, col_name: &str) -> Result<()> {
        let path = format!(
            "{API_PREFIX}/tables/{}/columns/{}",
            encode_segment(table_name),
            encode_segment(col_name)
        );
        self.request_empty(HttpMethod::Delete, &path, None::<&()>, None)
            .await
    }

    async fn drop_table(&self, table_name: &str) -> Result<()> {
        let path = format!("{API_PREFIX}/tables/{}", encode_segment(table_name));
        self.request_empty(HttpMethod::Delete, &path, None::<&()>, None)
            .await
    }

    async fn update_table_meta(
        &self,
        table_name: &str,
        display_name: &str,
        tree_enabled: bool,
    ) -> Result<()> {
        let path = format!("{API_PREFIX}/tables/{}", encode_segment(table_name));
        let req = UpdateTableMetaRequest {
            display_name: display_name.to_string(),
            tree_enabled,
        };
        self.request_empty(HttpMethod::Patch, &path, Some(&req), None)
            .await
    }

    async fn upsert_formula_column(
        &self,
        table_name: &str,
        col_name: &str,
        display_name: &str,
        formula_expr: &str,
        unit: Option<String>,
    ) -> Result<ColumnSchema> {
        let path = format!(
            "{API_PREFIX}/tables/{}/formulas/{}",
            encode_segment(table_name),
            encode_segment(col_name)
        );
        let req = UpsertFormulaColumnRequest {
            col_name: col_name.to_string(),
            display_name: display_name.to_string(),
            formula_expr: formula_expr.to_string(),
            unit,
        };
        self.request_json(HttpMethod::Put, &path, Some(&req), None)
            .await
    }

    async fn delete_formula_column(&self, table_name: &str, col_name: &str) -> Result<bool> {
        let path = format!(
            "{API_PREFIX}/tables/{}/formulas/{}",
            encode_segment(table_name),
            encode_segment(col_name)
        );
        let resp: DeleteFormulaColumnResponse = self
            .request_json(HttpMethod::Delete, &path, None::<&()>, None)
            .await?;
        Ok(resp.deleted)
    }

    // -----------------------------------------------------------------------
    // Row CRUD & Tree Operations
    // -----------------------------------------------------------------------

    async fn create_row(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
    ) -> Result<RowData> {
        self.create_row_with_options(schema, values, parent_id, sort_order, false)
            .await
    }

    async fn create_row_with_options(
        &self,
        schema: &TableSchema,
        values: &BTreeMap<String, CellValue>,
        parent_id: Option<RowId>,
        sort_order: f64,
        skip_triggers: bool,
    ) -> Result<RowData> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows",
            encode_segment(&schema.name)
        );
        let req = CreateRowRequest {
            values: values.clone(),
            parent_id,
            sort_order,
            audit: Some(self.config.audit_context.clone()),
            local_date: Some(FormulaClock::now().local_date_string()),
            skip_triggers,
        };
        self.request_json(HttpMethod::Post, &path, Some(&req), None)
            .await
    }

    async fn update_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
    ) -> Result<RowData> {
        self.update_row_with_options(schema, row_id, patch, expected_row_version, false)
            .await
    }

    async fn update_row_with_options(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        patch: &BTreeMap<String, CellValue>,
        expected_row_version: i64,
        skip_triggers: bool,
    ) -> Result<RowData> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/{row_id}",
            encode_segment(&schema.name)
        );
        let req = UpdateRowRequest {
            patch: patch.clone(),
            expected_row_version,
            audit: Some(self.config.audit_context.clone()),
            local_date: Some(FormulaClock::now().local_date_string()),
            skip_triggers,
        };
        self.request_json(HttpMethod::Patch, &path, Some(&req), None)
            .await
    }

    async fn adjust_numeric(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        column_name: &str,
        delta: f64,
        min_value: Option<f64>,
        max_value: Option<f64>,
    ) -> Result<RowData> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/{row_id}/adjust-numeric",
            encode_segment(&schema.name)
        );
        let req = AdjustNumericRequest {
            column_name: column_name.to_string(),
            delta,
            min_value,
            max_value,
            audit: Some(self.config.audit_context.clone()),
            local_date: Some(FormulaClock::now().local_date_string()),
        };
        self.request_json(HttpMethod::Post, &path, Some(&req), None)
            .await
    }

    async fn move_node(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
    ) -> Result<RowData> {
        self.move_node_with_rebalance(schema, row_id, new_parent_id, new_sort_order, &[])
            .await
    }

    async fn move_node_with_rebalance(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        new_parent_id: Option<RowId>,
        new_sort_order: f64,
        sibling_rebalance: &[(RowId, f64)],
    ) -> Result<RowData> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/{row_id}/move",
            encode_segment(&schema.name)
        );
        let req = MoveNodeRequest {
            new_parent_id,
            new_sort_order,
            sibling_rebalance: sibling_rebalance.to_vec(),
            audit: Some(self.config.audit_context.clone()),
        };
        self.request_json(HttpMethod::Post, &path, Some(&req), None)
            .await
    }

    async fn delete_row(
        &self,
        schema: &TableSchema,
        row_id: RowId,
        policy: ChildDeletePolicy,
    ) -> Result<u64> {
        let policy_str = match policy {
            ChildDeletePolicy::Reject => "reject",
            ChildDeletePolicy::Reparent => "reparent",
            ChildDeletePolicy::Cascade => "cascade",
        };
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/{row_id}?policy={policy_str}",
            encode_segment(&schema.name)
        );
        let resp: DeleteRowsResponse = self
            .request_json(HttpMethod::Delete, &path, None::<&()>, None)
            .await?;
        Ok(resp.deleted_count)
    }

    async fn fetch_row_by_id(
        &self,
        schema: &TableSchema,
        row_id: RowId,
    ) -> Result<Option<RowData>> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/{row_id}",
            encode_segment(&schema.name)
        );
        let resp: FetchRowResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp.row)
    }

    async fn fetch_rows_by_ids(
        &self,
        schema: &TableSchema,
        row_ids: &[RowId],
    ) -> Result<Vec<RowData>> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/by-ids",
            encode_segment(&schema.name)
        );
        let req = FetchRowsByIdsRequest {
            row_ids: row_ids.to_vec(),
        };
        let resp: FetchRowsResponse = self
            .request_json(HttpMethod::Post, &path, Some(&req), None)
            .await?;
        Ok(resp.rows)
    }

    async fn query_subtree_ids(
        &self,
        table_name: &str,
        root_id: Option<RowId>,
        max_depth: Option<u32>,
    ) -> Result<Vec<(RowId, u32)>> {
        let query = {
            let mut ser = form_urlencoded::Serializer::new(String::new());
            if let Some(rid) = root_id {
                ser.append_pair("root_id", &rid.to_string());
            }
            if let Some(depth) = max_depth {
                ser.append_pair("max_depth", &depth.to_string());
            }
            ser.finish()
        };
        let path = if query.is_empty() {
            format!(
                "{API_PREFIX}/tables/{}/subtree-ids",
                encode_segment(table_name)
            )
        } else {
            format!(
                "{API_PREFIX}/tables/{}/subtree-ids?{query}",
                encode_segment(table_name)
            )
        };
        let resp: QuerySubtreeIdsResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp
            .entries
            .into_iter()
            .map(|e| (e.row_id, e.depth))
            .collect())
    }

    async fn restore_rows(
        &self,
        schema: &TableSchema,
        rows: &[RowData],
        reparented_children: &[(RowId, Option<RowId>, Option<RowId>)],
    ) -> Result<Vec<RowData>> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/restore",
            encode_segment(&schema.name)
        );
        let req = RestoreRowsRequest {
            rows: rows.to_vec(),
            reparented_children: reparented_children.to_vec(),
            audit: Some(self.config.audit_context.clone()),
        };
        let resp: FetchRowsResponse = self
            .request_json(HttpMethod::Post, &path, Some(&req), None)
            .await?;
        Ok(resp.rows)
    }

    // -----------------------------------------------------------------------
    // Atomic Batch, Import & Paste Operations
    // -----------------------------------------------------------------------

    async fn batch_write_rows(
        &self,
        table_name: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
    ) -> Result<BatchWriteResult> {
        self.batch_write_rows_with_options(table_name, ops, audit_override, false)
            .await
    }

    async fn batch_write_rows_with_options(
        &self,
        table_name: &str,
        ops: &[BatchRowOp],
        audit_override: Option<&AuditContext>,
        skip_triggers: bool,
    ) -> Result<BatchWriteResult> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/batch",
            encode_segment(table_name)
        );
        let audit = self.effective_audit(audit_override);
        let req = BatchWriteRowsRequest {
            ops: ops.to_vec(),
            audit_override: Some(audit.clone()),
            local_date: Some(FormulaClock::now().local_date_string()),
            skip_triggers,
        };
        self.request_json(HttpMethod::Post, &path, Some(&req), Some(&audit))
            .await
    }

    async fn import_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &ImportCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<ImportCommitResult> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/import",
            encode_segment(&schema.name)
        );
        let audit = self.effective_audit(audit_override);
        let req = ImportRowsAtomicRequest {
            plan: plan.clone(),
            audit_override: Some(audit.clone()),
            local_date: Some(FormulaClock::now().local_date_string()),
        };
        self.request_json(HttpMethod::Post, &path, Some(&req), Some(&audit))
            .await
    }

    async fn delete_rows_by_ids(
        &self,
        schema: &TableSchema,
        root_ids: &[RowId],
        policy: ChildDeletePolicy,
        audit_override: Option<&AuditContext>,
    ) -> Result<u64> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/delete-batch",
            encode_segment(&schema.name)
        );
        let audit = self.effective_audit(audit_override);
        let req = DeleteRowsByIdsRequest {
            root_ids: root_ids.to_vec(),
            policy,
            audit_override: Some(audit.clone()),
        };
        let resp: DeleteRowsResponse = self
            .request_json(HttpMethod::Post, &path, Some(&req), Some(&audit))
            .await?;
        Ok(resp.deleted_count)
    }

    async fn paste_rows_atomic(
        &self,
        schema: &TableSchema,
        plan: &PasteCommitPlan,
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteCommitResult> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/paste",
            encode_segment(&schema.name)
        );
        let audit = self.effective_audit(audit_override);
        let req = PasteRowsAtomicRequest {
            plan: plan.clone(),
            audit_override: Some(audit.clone()),
            local_date: Some(FormulaClock::now().local_date_string()),
        };
        self.request_json(HttpMethod::Post, &path, Some(&req), Some(&audit))
            .await
    }

    async fn apply_paste_undo_redo_atomic(
        &self,
        schema: &TableSchema,
        updates: &[(RowId, BTreeMap<String, CellValue>)],
        delete_ids: &[RowId],
        restore_rows: &[RowData],
        audit_override: Option<&AuditContext>,
    ) -> Result<PasteUndoRedoResult> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/paste-undo-redo",
            encode_segment(&schema.name)
        );
        let audit = self.effective_audit(audit_override);
        let req = ApplyPasteUndoRedoRequest {
            updates: updates.to_vec(),
            delete_ids: delete_ids.to_vec(),
            restore_rows: restore_rows.to_vec(),
            audit_override: Some(audit.clone()),
        };
        self.request_json(HttpMethod::Post, &path, Some(&req), Some(&audit))
            .await
    }

    // -----------------------------------------------------------------------
    // Views
    // -----------------------------------------------------------------------

    async fn list_views(&self, table_name: &str) -> Result<Vec<ViewDef>> {
        let path = format!("{API_PREFIX}/tables/{}/views", encode_segment(table_name));
        let resp: ListViewsResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp.views)
    }

    async fn get_view(&self, view_id: i64) -> Result<ViewDef> {
        let path = format!("{API_PREFIX}/views/{view_id}");
        self.request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await
    }

    async fn create_view(
        &self,
        table_name: &str,
        name: &str,
        view_type: ViewType,
        config: &ViewConfig,
    ) -> Result<ViewDef> {
        let path = format!("{API_PREFIX}/tables/{}/views", encode_segment(table_name));
        let req = CreateViewRequest {
            name: name.to_string(),
            view_type,
            config: config.clone(),
        };
        self.request_json(HttpMethod::Post, &path, Some(&req), None)
            .await
    }

    async fn update_view(
        &self,
        view_id: i64,
        name: Option<&str>,
        view_type: Option<ViewType>,
        config: Option<&ViewConfig>,
    ) -> Result<ViewDef> {
        let path = format!("{API_PREFIX}/views/{view_id}");
        let req = UpdateViewRequest {
            name: name.map(str::to_string),
            view_type,
            config: config.cloned(),
        };
        self.request_json(HttpMethod::Patch, &path, Some(&req), None)
            .await
    }

    async fn delete_view(&self, view_id: i64) -> Result<()> {
        let path = format!("{API_PREFIX}/views/{view_id}");
        self.request_empty(HttpMethod::Delete, &path, None::<&()>, None)
            .await
    }

    async fn reorder_views(&self, table_name: &str, view_ids: &[i64]) -> Result<Vec<ViewDef>> {
        let path = format!(
            "{API_PREFIX}/tables/{}/views/reorder",
            encode_segment(table_name)
        );
        let req = ReorderViewsRequest {
            view_ids: view_ids.to_vec(),
        };
        let resp: ListViewsResponse = self
            .request_json(HttpMethod::Put, &path, Some(&req), None)
            .await?;
        Ok(resp.views)
    }

    // -----------------------------------------------------------------------
    // Page Layouts & Widget Links
    // -----------------------------------------------------------------------

    async fn save_page_layout(
        &self,
        name: &str,
        dock_state_json: &serde_json::Value,
    ) -> Result<PageLayout> {
        let path = format!("{API_PREFIX}/layouts/{}", encode_segment(name));
        let req = SavePageLayoutRequest {
            dock_state_json: dock_state_json.clone(),
        };
        self.request_json(HttpMethod::Put, &path, Some(&req), None)
            .await
    }

    async fn load_page_layout(&self, name: &str) -> Result<Option<PageLayout>> {
        let path = format!("{API_PREFIX}/layouts/{}", encode_segment(name));
        let resp: LoadPageLayoutResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp.layout)
    }

    async fn list_widget_links(&self, page_id: i64) -> Result<Vec<WidgetLink>> {
        let path = format!("{API_PREFIX}/pages/{page_id}/widget-links");
        let resp: ListWidgetLinksResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp.links)
    }

    async fn replace_widget_links(
        &self,
        page_id: i64,
        links: &[WidgetLink],
    ) -> Result<Vec<WidgetLink>> {
        let path = format!("{API_PREFIX}/pages/{page_id}/widget-links");
        let req = ReplaceWidgetLinksRequest {
            links: links.to_vec(),
        };
        let resp: ListWidgetLinksResponse = self
            .request_json(HttpMethod::Put, &path, Some(&req), None)
            .await?;
        Ok(resp.links)
    }

    // -----------------------------------------------------------------------
    // Row-Level Audit & Rollback
    // -----------------------------------------------------------------------

    async fn list_row_history(
        &self,
        table_name: &str,
        row_id: RowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        let path = format!(
            "{API_PREFIX}/tables/{}/rows/{row_id}/history?limit={limit}&offset={offset}",
            encode_segment(table_name)
        );
        let resp: AuditEntriesResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp.entries)
    }

    async fn list_table_recent_audit(
        &self,
        table_name: &str,
        actor_filter: Option<ActorSource>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<RowAuditEntry>> {
        let query = {
            let mut ser = form_urlencoded::Serializer::new(String::new());
            if let Some(actor) = actor_filter {
                ser.append_pair("actor_filter", actor.as_str());
            }
            ser.append_pair("limit", &limit.to_string());
            ser.append_pair("offset", &offset.to_string());
            ser.finish()
        };
        let path = format!(
            "{API_PREFIX}/tables/{}/audit?{query}",
            encode_segment(table_name)
        );
        let resp: AuditEntriesResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp.entries)
    }

    async fn get_audit_entry(&self, audit_id: i64) -> Result<Option<RowAuditEntry>> {
        let path = format!("{API_PREFIX}/audit/{audit_id}");
        let resp: AuditEntryResponse = self
            .request_json(HttpMethod::Get, &path, None::<&()>, None)
            .await?;
        Ok(resp.entry)
    }

    async fn rollback_row_to_audit(
        &self,
        audit_id: i64,
        detail: Option<&str>,
    ) -> Result<RollbackResult> {
        let path = format!("{API_PREFIX}/audit/{audit_id}/rollback");
        let req = RollbackRowRequest {
            detail: detail.map(str::to_string),
            audit: Some(self.config.audit_context.clone()),
        };
        self.request_json(HttpMethod::Post, &path, Some(&req), None)
            .await
    }

    // -----------------------------------------------------------------------
    // Seeding
    // -----------------------------------------------------------------------

    async fn seed_sample_tables(&self) -> Result<Vec<String>> {
        let path = format!("{API_PREFIX}/seed/samples");
        let resp: SeedSampleTablesResponse = self
            .request_json(HttpMethod::Post, &path, None::<&()>, None)
            .await?;
        Ok(resp.created_tables)
    }

    async fn seed_stress_table(&self, table_name: &str, total_rows: usize) -> Result<usize> {
        let path = format!("{API_PREFIX}/seed/stress");
        let req = SeedStressTableRequest {
            table_name: table_name.to_string(),
            total_rows,
        };
        let resp: SeedStressTableResponse = self
            .request_json(HttpMethod::Post, &path, Some(&req), None)
            .await?;
        Ok(resp.inserted_rows)
    }

    async fn preview_default_formula(
        &self,
        table_name: &str,
        req: &PreviewDefaultFormulaRequest,
    ) -> Result<Option<CellValue>> {
        let resp = self.preview_default_formula_remote(table_name, req).await?;
        Ok(Some(resp.value))
    }

    async fn preview_trigger_formula(
        &self,
        table_name: &str,
        req: &PreviewTriggerFormulaRequest,
    ) -> Result<Option<crate::formula::TriggerEvalOutcome>> {
        let resp = self.preview_trigger_formula_remote(table_name, req).await?;
        Ok(Some(resp.into_outcome()))
    }

    async fn evaluate_filter_formula(
        &self,
        table_name: &str,
        req: &EvaluateFilterFormulaRequest,
    ) -> Result<Option<crate::formula::EvaluateFilterFormulaResult>> {
        let resp = self.evaluate_filter_formula_remote(table_name, req).await?;
        Ok(Some(resp))
    }
}

// ===========================================================================
// URL Encoding, Header Sanitization & Error Decoding
// ===========================================================================

fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        let b = *byte;
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

/// Reconstruct a domain [`CoreError`] from a non-2xx HTTP status and response body.
///
/// Prefers lossless [`ApiError`] JSON decoding when the body conforms to `teabloom-server`'s
/// unified error envelope, falling back to semantic HTTP status mapping for proxy/gateway errors.
pub fn decode_http_error(status: u16, body: &str) -> CoreError {
    if let Ok(api_err) = serde_json::from_str::<ApiError>(body) {
        return api_err.into_core_error();
    }
    let trimmed = body.trim();
    let msg = if trimmed.is_empty() {
        format!("HTTP {status}")
    } else if trimmed.len() > 256 {
        let truncated: String = trimmed.chars().take(256).collect();
        format!("HTTP {status}: {truncated}...")
    } else {
        format!("HTTP {status}: {trimmed}")
    };
    match status {
        401 => CoreError::Unauthorized(msg),
        403 => CoreError::Forbidden(msg),
        404 => CoreError::NotFound(msg),
        409 => CoreError::ConstraintViolation(msg),
        _ => CoreError::Remote(msg),
    }
}

// ===========================================================================
// Pure-Rust Incremental SSE Frame Parser
// ===========================================================================

/// Parse a single SSE `data` payload JSON string into a domain [`RealtimeEvent`].
///
/// Returns `None` for keep-alive [`SseEvent::Heartbeat`] frames or unrecognized payloads.
pub fn parse_sse_event_data(data: &str) -> Option<RealtimeEvent> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str::<SseEvent>(trimmed)
        .ok()
        .and_then(SseEvent::into_realtime_event)
}

/// Incremental, chunk-safe Server-Sent Events parser producing [`RealtimeEvent`]s.
///
/// Handles `\r\n` and `\n` line breaks, multi-line `data:` fields, comments (`: ...`),
/// and arbitrary UTF-8 chunk boundaries.
#[derive(Debug, Default)]
pub struct SseParser {
    pending_bytes: Vec<u8>,
    line_buf: String,
    data_lines: Vec<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes from a streaming HTTP body and collect all complete [`RealtimeEvent`]s.
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<RealtimeEvent> {
        self.pending_bytes.extend_from_slice(bytes);
        let mut events = Vec::new();
        loop {
            match std::str::from_utf8(&self.pending_bytes) {
                Ok(valid) => {
                    let owned = valid.to_string();
                    self.pending_bytes.clear();
                    events.extend(self.push_str(&owned));
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        let valid = std::str::from_utf8(&self.pending_bytes[..valid_len])
                            .unwrap_or_default()
                            .to_string();
                        self.pending_bytes.drain(..valid_len);
                        events.extend(self.push_str(&valid));
                    }
                    if let Some(error_len) = err.error_len() {
                        // Skip invalid UTF-8 bytes so a corrupted byte cannot wedge the stream.
                        self.pending_bytes.drain(..error_len);
                    } else {
                        // Incomplete multi-byte UTF-8 sequence at chunk boundary; wait for more bytes.
                        break;
                    }
                }
            }
        }
        events
    }

    /// Feed a UTF-8 text chunk and collect all complete [`RealtimeEvent`]s.
    pub fn push_str(&mut self, chunk: &str) -> Vec<RealtimeEvent> {
        self.line_buf.push_str(chunk);
        let mut events = Vec::new();
        while let Some(pos) = self.line_buf.find('\n') {
            let mut line: String = self.line_buf.drain(..=pos).collect();
            if line.ends_with('\n') {
                line.pop();
            }
            if line.ends_with('\r') {
                line.pop();
            }
            if let Some(ev) = self.process_line(&line) {
                events.push(ev);
            }
        }
        events
    }

    /// Flush any buffered trailing event (e.g. if stream closed right after `data:` without
    /// a final blank line).
    pub fn finish(&mut self) -> Vec<RealtimeEvent> {
        let mut events = Vec::new();
        if !self.line_buf.is_empty() {
            let mut line = std::mem::take(&mut self.line_buf);
            if line.ends_with('\r') {
                line.pop();
            }
            if let Some(ev) = self.process_line(&line) {
                events.push(ev);
            }
        }
        if let Some(ev) = self.dispatch_event() {
            events.push(ev);
        }
        events
    }

    fn process_line(&mut self, line: &str) -> Option<RealtimeEvent> {
        if line.is_empty() {
            return self.dispatch_event();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, raw_value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        if field == "data" {
            self.data_lines.push(raw_value.to_string());
        }
        None
    }

    fn dispatch_event(&mut self) -> Option<RealtimeEvent> {
        if self.data_lines.is_empty() {
            return None;
        }
        let payload = self.data_lines.join("\n");
        self.data_lines.clear();
        parse_sse_event_data(&payload)
    }
}

// ===========================================================================
// Platform Transport Selection
// ===========================================================================

fn build_default_transport(config: &RemoteStoreConfig) -> Result<Arc<dyn HttpTransport>> {
    #[cfg(target_family = "wasm")]
    {
        let _ = config;
        Ok(Arc::new(wasm_transport::BrowserFetchTransport::new()))
    }
    #[cfg(all(feature = "native", not(target_family = "wasm")))]
    {
        Ok(Arc::new(native_transport::HyperHttpTransport::new(config)?))
    }
    #[cfg(all(not(feature = "native"), not(target_family = "wasm")))]
    {
        let _ = config;
        Ok(Arc::new(unavailable_transport::UnavailableTransport))
    }
}

// ===========================================================================
// Native Transport (hyper + hyper-rustls + tokio)
// ===========================================================================

#[cfg(all(feature = "native", not(target_family = "wasm")))]
mod native_transport {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use bytes::Bytes;
    use http::{HeaderName, HeaderValue, Method, Request, Uri};
    use http_body_util::{BodyExt as _, Full};
    use hyper_rustls::HttpsConnectorBuilder;
    use hyper_util::client::legacy::Client;
    use hyper_util::rt::TokioExecutor;

    use super::{
        HttpMethod, HttpRequest, HttpResponse, HttpTransport, RemoteStoreConfig, SseParser,
    };
    use crate::error::{CoreError, Result};
    use crate::realtime::RealtimeEvent;
    use crate::store::{ChangeReceiver, ChangeSender, change_channel};

    type HyperClient = Client<
        hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
        Full<Bytes>,
    >;

    pub(super) struct HyperHttpTransport {
        client: HyperClient,
        timeout: Duration,
        sse_reconnect_initial: Duration,
        sse_reconnect_max: Duration,
    }

    impl HyperHttpTransport {
        pub(super) fn new(config: &RemoteStoreConfig) -> Result<Self> {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            let https = HttpsConnectorBuilder::new()
                .with_native_roots()
                .map_err(|e| {
                    CoreError::Remote(format!("failed to load native TLS roots: {e}"))
                })?
                .https_or_http()
                .enable_http1()
                .enable_http2()
                .build();
            let client = Client::builder(TokioExecutor::new()).build(https);
            Ok(Self {
                client,
                timeout: Duration::from_millis(config.request_timeout_ms),
                sse_reconnect_initial: Duration::from_millis(config.sse_reconnect_initial_ms),
                sse_reconnect_max: Duration::from_millis(config.sse_reconnect_max_ms),
            })
        }
    }

    fn to_hyper_method(method: HttpMethod) -> Method {
        match method {
            HttpMethod::Get => Method::GET,
            HttpMethod::Post => Method::POST,
            HttpMethod::Put => Method::PUT,
            HttpMethod::Patch => Method::PATCH,
            HttpMethod::Delete => Method::DELETE,
        }
    }

    fn build_hyper_request(
        method: Method,
        url: &str,
        headers: &[(String, String)],
        body: Option<String>,
    ) -> Result<Request<Full<Bytes>>> {
        let uri: Uri = url
            .parse()
            .map_err(|e| CoreError::Remote(format!("invalid remote request URI `{url}`: {e}")))?;
        if uri.scheme().is_none() || uri.authority().is_none() {
            return Err(CoreError::ConfigMissing(format!(
                "native RemoteHttpStore requires an absolute http(s) base_url, got `{url}`"
            )));
        }
        let mut builder = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            let hname = HeaderName::from_bytes(name.as_bytes()).map_err(|e| {
                CoreError::Remote(format!("invalid HTTP header name `{name}`: {e}"))
            })?;
            let hval = HeaderValue::from_str(value).map_err(|e| {
                CoreError::Remote(format!("invalid HTTP header value for `{name}`: {e}"))
            })?;
            builder = builder.header(hname, hval);
        }
        let payload = body.map(Bytes::from).unwrap_or_default();
        builder
            .body(Full::new(payload))
            .map_err(|e| CoreError::Remote(format!("failed to build HTTP request: {e}")))
    }

    #[async_trait]
    impl HttpTransport for HyperHttpTransport {
        async fn send(&self, req: HttpRequest) -> Result<HttpResponse> {
            let hyper_req = build_hyper_request(
                to_hyper_method(req.method),
                &req.url,
                &req.headers,
                req.body,
            )?;
            let timeout = self.timeout;
            let client = self.client.clone();
            let resp = tokio::time::timeout(timeout, async move {
                let response = client
                    .request(hyper_req)
                    .await
                    .map_err(|e| CoreError::Remote(format!("HTTP request failed: {e}")))?;
                let status = response.status().as_u16();
                let collected = response
                    .into_body()
                    .collect()
                    .await
                    .map_err(|e| CoreError::Remote(format!("failed to read HTTP body: {e}")))?;
                let body = String::from_utf8_lossy(&collected.to_bytes()).into_owned();
                Ok::<HttpResponse, CoreError>(HttpResponse { status, body })
            })
            .await
            .map_err(|_| {
                CoreError::Remote(format!(
                    "HTTP request timed out after {}ms",
                    timeout.as_millis()
                ))
            })??;
            Ok(resp)
        }

        fn subscribe_sse(
            &self,
            url: &str,
            headers: Vec<(String, String)>,
        ) -> Result<Option<ChangeReceiver>> {
            // Validate URI eagerly so callers get an immediate error on bad URLs.
            let _ = build_hyper_request(Method::GET, url, &headers, None)?;
            let (tx, rx) = change_channel(128);
            let client = self.client.clone();
            let url = Arc::new(url.to_string());
            let initial_backoff = self.sse_reconnect_initial;
            let max_backoff = self.sse_reconnect_max;
            tokio::spawn(async move {
                run_native_sse_loop(client, url, headers, initial_backoff, max_backoff, tx).await;
            });
            Ok(Some(rx))
        }
    }

    async fn run_native_sse_loop(
        client: HyperClient,
        url: Arc<String>,
        headers: Vec<(String, String)>,
        initial_backoff: Duration,
        max_backoff: Duration,
        tx: ChangeSender,
    ) {
        let mut connected_once = false;
        let mut backoff = initial_backoff;

        loop {
            if tx.is_closed() {
                return;
            }

            let req = match build_hyper_request(Method::GET, &url, &headers, None) {
                Ok(r) => r,
                Err(err) => {
                    tracing::warn!("RemoteHttpStore SSE request build failed: {err}");
                    return;
                }
            };

            let resp = tokio::select! {
                _ = tx.closed() => return,
                res = client.request(req) => res,
            };

            let response = match resp {
                Ok(r) => r,
                Err(err) => {
                    tracing::warn!(
                        "RemoteHttpStore SSE connect failed: {err}; retrying in {}ms",
                        backoff.as_millis()
                    );
                    tokio::select! {
                        _ = tx.closed() => return,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(max_backoff);
                    continue;
                }
            };

            let status = response.status().as_u16();
            if status == 401 || status == 403 {
                tracing::warn!(
                    "RemoteHttpStore SSE rejected with HTTP {status}; stopping subscription"
                );
                return;
            }
            if !(200..=299).contains(&status) {
                tracing::warn!(
                    "RemoteHttpStore SSE unexpected HTTP {status}; retrying in {}ms",
                    backoff.as_millis()
                );
                tokio::select! {
                    _ = tx.closed() => return,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(max_backoff);
                continue;
            }

            backoff = initial_backoff;
            if connected_once {
                if tx.send(RealtimeEvent::Reconnected).await.is_err() {
                    return;
                }
            } else {
                connected_once = true;
            }

            let mut body = response.into_body();
            let mut parser = SseParser::new();

            loop {
                let next_frame = tokio::select! {
                    _ = tx.closed() => return,
                    frame = body.frame() => frame,
                };
                match next_frame {
                    Some(Ok(frame)) => {
                        if let Some(data) = frame.data_ref() {
                            for ev in parser.push_bytes(data) {
                                if tx.send(ev).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                    Some(Err(err)) => {
                        tracing::warn!("RemoteHttpStore SSE stream error: {err}; reconnecting...");
                        break;
                    }
                    None => {
                        for ev in parser.finish() {
                            if tx.send(ev).await.is_err() {
                                return;
                            }
                        }
                        tracing::debug!("RemoteHttpStore SSE stream ended; reconnecting...");
                        break;
                    }
                }
            }

            tokio::select! {
                _ = tx.closed() => return,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(max_backoff);
        }
    }
}

// ===========================================================================
// Browser WASM Transport (fetch with credentials: "include" + EventSource)
// ===========================================================================

#[cfg(target_family = "wasm")]
mod wasm_transport {
    use std::cell::Cell;
    use std::rc::Rc;

    use async_trait::async_trait;
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::JsValue;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen_futures::JsFuture;
    use web_sys::{
        Event, EventSource, EventSourceInit, Headers, MessageEvent, Request, RequestCredentials,
        RequestInit, Response,
    };

    use super::{HttpRequest, HttpResponse, HttpTransport, parse_sse_event_data};
    use crate::error::{CoreError, Result};
    use crate::realtime::RealtimeEvent;
    use crate::store::{ChangeReceiver, change_channel};

    /// Browser `fetch` + `EventSource` transport for `wasm32-unknown-unknown`.
    pub(super) struct BrowserFetchTransport;

    impl BrowserFetchTransport {
        pub(super) fn new() -> Self {
            Self
        }
    }

    fn js_err(context: &str, err: JsValue) -> CoreError {
        let detail = err
            .as_string()
            .or_else(|| {
                js_sys::JSON::stringify(&err)
                    .ok()
                    .and_then(|s| s.as_string())
            })
            .unwrap_or_else(|| format!("{err:?}"));
        CoreError::Remote(format!("{context}: {detail}"))
    }

    #[async_trait(?Send)]
    impl HttpTransport for BrowserFetchTransport {
        async fn send(&self, req: HttpRequest) -> Result<HttpResponse> {
            let window = web_sys::window().ok_or_else(|| {
                CoreError::Remote("browser `window` object is unavailable".to_string())
            })?;

            let init = RequestInit::new();
            init.set_method(req.method.as_str());
            init.set_credentials(RequestCredentials::Include);

            let headers = Headers::new().map_err(|e| js_err("Headers::new", e))?;
            for (name, value) in &req.headers {
                headers
                    .set(name, value)
                    .map_err(|e| js_err(&format!("Headers::set({name})"), e))?;
            }
            init.set_headers(headers.as_ref());

            if let Some(body) = &req.body {
                let js_body = JsValue::from_str(body);
                init.set_body(&js_body);
            }

            let request = Request::new_with_str_and_init(&req.url, &init)
                .map_err(|e| js_err("Request::new", e))?;

            let resp_val = JsFuture::from(window.fetch_with_request(&request))
                .await
                .map_err(|e| js_err("fetch failed", e))?;
            let resp: Response = resp_val
                .dyn_into()
                .map_err(|e| js_err("fetch response cast failed", e))?;
            let status = resp.status();

            let text_promise = resp
                .text()
                .map_err(|e| js_err("Response::text failed", e))?;
            let text_val = JsFuture::from(text_promise)
                .await
                .map_err(|e| js_err("reading response text failed", e))?;
            let body = text_val.as_string().unwrap_or_default();

            Ok(HttpResponse { status, body })
        }

        fn subscribe_sse(
            &self,
            url: &str,
            _headers: Vec<(String, String)>,
        ) -> Result<Option<ChangeReceiver>> {
            let (tx, rx) = change_channel(128);
            let init = EventSourceInit::new();
            init.set_with_credentials(true);

            let es = Rc::new(
                EventSource::new_with_event_source_init_dict(url, &init)
                    .map_err(|e| js_err("EventSource::new", e))?,
            );

            // Reconnect detection: EventSource fires `open` again after automatic reconnection.
            let opened_once = Rc::new(Cell::new(false));
            {
                let tx_open = tx.clone();
                let es_open = Rc::clone(&es);
                let opened_flag = Rc::clone(&opened_once);
                let on_open = Closure::<dyn FnMut(Event)>::new(move |_ev: Event| {
                    if tx_open.is_closed() {
                        es_open.close();
                        return;
                    }
                    if opened_flag.replace(true) {
                        let _ = tx_open.try_send(RealtimeEvent::Reconnected);
                    }
                });
                es.set_onopen(Some(on_open.as_ref().unchecked_ref()));
                on_open.forget();
            }

            {
                let tx_err = tx.clone();
                let es_err = Rc::clone(&es);
                let on_err = Closure::<dyn FnMut(Event)>::new(move |_ev: Event| {
                    if tx_err.is_closed() {
                        es_err.close();
                    }
                });
                es.set_onerror(Some(on_err.as_ref().unchecked_ref()));
                on_err.forget();
            }

            // Listen on both unnamed `message` events and all named `SseEvent` types.
            for event_name in [
                "message",
                "row_changes",
                "schema_changed",
                "views_changed",
                "tables_changed",
                "reconnected",
                "heartbeat",
            ] {
                let tx_msg = tx.clone();
                let es_msg = Rc::clone(&es);
                let on_msg = Closure::<dyn FnMut(MessageEvent)>::new(move |ev: MessageEvent| {
                    if tx_msg.is_closed() {
                        es_msg.close();
                        return;
                    }
                    if let Some(text) = ev.data().as_string()
                        && let Some(rt_event) = parse_sse_event_data(&text)
                    {
                        let _ = tx_msg.try_send(rt_event);
                    }
                });
                es.add_event_listener_with_callback(event_name, on_msg.as_ref().unchecked_ref())
                    .map_err(|e| js_err(&format!("EventSource addEventListener({event_name})"), e))?;
                on_msg.forget();
            }

            Ok(Some(rx))
        }
    }
}

// ===========================================================================
// Fallback Transport when neither `native` nor `wasm` is enabled
// ===========================================================================

#[cfg(all(not(feature = "native"), not(target_family = "wasm")))]
mod unavailable_transport {
    use async_trait::async_trait;

    use super::{HttpRequest, HttpResponse, HttpTransport};
    use crate::error::{CoreError, Result};
    use crate::store::ChangeReceiver;

    pub(super) struct UnavailableTransport;

    #[async_trait]
    impl HttpTransport for UnavailableTransport {
        async fn send(&self, _req: HttpRequest) -> Result<HttpResponse> {
            Err(CoreError::Remote(
                "no default HTTP transport compiled (enable `native` feature, target `wasm32`, or inject a custom `HttpTransport`)"
                    .to_string(),
            ))
        }

        fn subscribe_sse(
            &self,
            _url: &str,
            _headers: Vec<(String, String)>,
        ) -> Result<Option<ChangeReceiver>> {
            Ok(None)
        }
    }
}

// ===========================================================================
// Unit & Protocol Mapping Tests (run on both --no-default-features and native)
// ===========================================================================

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::import_export::{
        ImportCommitResult, PasteCommitResult, PasteUndoRedoResult, PlannedImportRow,
        PlannedPasteInsert, PlannedPasteUpdate,
    };
    use crate::model::WidgetLinkKind;
    use crate::protocol::{ApiErrorCode, ApiErrorDetail, SubtreeIdEntry};
    use crate::seed::build_sample_todos_snapshot;
    use crate::store::change_channel;

    /// Deterministic mock HTTP + SSE transport capturing every outgoing request.
    struct MockTransport {
        requests: Mutex<Vec<HttpRequest>>,
        responses: Mutex<std::collections::VecDeque<Result<HttpResponse>>>,
        sse_events: Mutex<Vec<RealtimeEvent>>,
    }

    impl MockTransport {
        fn new(responses: Vec<Result<HttpResponse>>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
                sse_events: Mutex::new(Vec::new()),
            }
        }

        fn with_sse_events(self, events: Vec<RealtimeEvent>) -> Self {
            *self.sse_events.lock().unwrap() = events;
            self
        }

        fn recorded_requests(&self) -> Vec<HttpRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
    #[cfg_attr(not(target_arch = "wasm32"), async_trait)]
    impl HttpTransport for MockTransport {
        async fn send(&self, req: HttpRequest) -> Result<HttpResponse> {
            self.requests.lock().unwrap().push(req);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(CoreError::Remote("no mock response queued".into())))
        }

        fn subscribe_sse(
            &self,
            url: &str,
            headers: Vec<(String, String)>,
        ) -> Result<Option<ChangeReceiver>> {
            self.requests.lock().unwrap().push(HttpRequest {
                method: HttpMethod::Get,
                url: url.to_string(),
                headers,
                body: None,
            });
            let events = self.sse_events.lock().unwrap().clone();
            let (tx, rx) = change_channel(events.len().max(4));
            for ev in events {
                let _ = tx.try_send(ev);
            }
            Ok(Some(rx))
        }
    }

    fn json_ok<T: Serialize>(value: &T) -> Result<HttpResponse> {
        Ok(HttpResponse {
            status: 200,
            body: serde_json::to_string(value).unwrap(),
        })
    }

    fn no_content() -> Result<HttpResponse> {
        Ok(HttpResponse {
            status: 204,
            body: String::new(),
        })
    }

    fn api_err_resp(err: &CoreError) -> Result<HttpResponse> {
        let wire = ApiError::from_core_error(err);
        Ok(HttpResponse {
            status: wire.http_status_code(),
            body: serde_json::to_string(&wire).unwrap(),
        })
    }

    fn sample_row() -> RowData {
        let ts = Utc.with_ymd_and_hms(2026, 12, 22, 12, 0, 0).unwrap();
        let mut values = BTreeMap::new();
        values.insert("title".to_string(), CellValue::Text("Ship 1B".into()));
        values.insert("qty".to_string(), CellValue::Integer(10));
        RowData {
            id: 42,
            parent_id: Some(1),
            sort_order: 1500.0,
            row_version: 3,
            values,
            created_at: ts,
            updated_at: ts,
        }
    }

    fn sample_schema() -> TableSchema {
        build_sample_todos_snapshot().schema
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        // Minimal single-threaded poll helper so tests run cleanly under `--no-default-features`
        // (without tokio) as well as with `native`.
        use std::pin::pin;
        use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

        fn noop_clone(_: *const ()) -> RawWaker {
            noop_raw_waker()
        }
        fn noop(_: *const ()) {}
        fn noop_raw_waker() -> RawWaker {
            static VTABLE: RawWakerVTable = RawWakerVTable::new(noop_clone, noop, noop, noop);
            RawWaker::new(std::ptr::null(), &VTABLE)
        }

        let waker = unsafe { Waker::from_raw(noop_raw_waker()) };
        let mut cx = Context::from_waker(&waker);
        let mut pinned = pin!(fut);
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("mock future unexpectedly returned Pending"),
        }
    }

    #[test]
    fn base_url_normalization_and_config_redaction() {
        assert_eq!(normalize_base_url("").unwrap(), "");
        assert_eq!(normalize_base_url("   ").unwrap(), "");
        assert_eq!(normalize_base_url("/teabloom/").unwrap(), "/teabloom");
        assert_eq!(
            normalize_base_url("https://api.teabloom.dev/").unwrap(),
            "https://api.teabloom.dev"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:8080/sub/").unwrap(),
            "http://127.0.0.1:8080/sub"
        );

        // Reject invalid schemes, embedded credentials, and query strings.
        assert!(normalize_base_url("ftp://example.com").is_err());
        assert!(normalize_base_url("https://user:secret@example.com").is_err());
        assert!(normalize_base_url("https://example.com?foo=bar").is_err());
        assert!(normalize_base_url("https://example.com#frag").is_err());
        assert!(normalize_base_url("/bad?x=1").is_err());

        // Debug must redact bearer token.
        let cfg = RemoteStoreConfig::new("https://api.teabloom.dev")
            .unwrap()
            .with_bearer_token(Some("super-secret-token".into()));
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-token"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn store_kind_remote_persistence_and_uri_semantics() {
        assert!(StoreKind::Postgres.is_persistent_backend());
        assert!(StoreKind::Sqlite.is_persistent_backend());
        assert!(StoreKind::Remote.is_persistent_backend());
        assert!(!StoreKind::InMemory.is_persistent_backend());
        assert!(StoreKind::Remote.is_remote());
        assert!(!StoreKind::Postgres.is_remote());

        let mock = Arc::new(MockTransport::new(vec![]));
        let store = RemoteHttpStore::with_transport(
            RemoteStoreConfig::new("https://srv.example.com").unwrap(),
            mock.clone(),
        );
        assert_eq!(store.kind(), StoreKind::Remote);
        assert_eq!(store.connection_uri(), Some("https://srv.example.com"));

        let same_origin =
            RemoteHttpStore::with_transport(RemoteStoreConfig::same_origin(), mock);
        assert_eq!(same_origin.kind(), StoreKind::Remote);
        assert_eq!(same_origin.connection_uri(), None);

        // Disabling SSE cleanly returns Ok(None) without opening a stream.
        let sse_off = RemoteHttpStore::with_transport(
            RemoteStoreConfig::same_origin().with_sse_enabled(false),
            Arc::new(MockTransport::new(vec![])),
        );
        assert!(sse_off.subscribe_changes().unwrap().is_none());
    }

    #[test]
    fn ddl_and_view_endpoints_encode_segments_and_methods_correctly() {
        let schema = sample_schema();
        let col = schema.columns[0].clone();
        let view = ViewDef {
            id: 21,
            table_id: schema.id,
            name: "Main".into(),
            view_type: ViewType::TreeGrid,
            config: ViewConfig::default(),
            position: 0,
        };
        let mock = Arc::new(MockTransport::new(vec![
            json_ok(&TableSchemaResponse {
                schema: schema.clone(),
            }),
            json_ok(&TableSchemaResponse {
                schema: schema.clone(),
            }),
            json_ok(&col),
            json_ok(&col),
            no_content(),
            no_content(),
            no_content(),
            json_ok(&view),
        ]));
        let store = RemoteHttpStore::with_transport(
            RemoteStoreConfig::new("https://api.example.com").unwrap(),
            Arc::clone(&mock) as Arc<dyn HttpTransport>,
        );

        block_on(async {
            let def = NewTableDef {
                name: "todos".into(),
                display_name: "Todos".into(),
                tree_enabled: true,
                primary_column_name: None,
                columns: vec![],
            };
            assert_eq!(store.create_table(&def).await.unwrap().name, "todos");
            assert_eq!(store.load_table_schema("todos").await.unwrap().name, "todos");
            let new_col = NewColumnDef {
                name: "notes".into(),
                display_name: "Notes".into(),
                col_type: crate::model::ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: crate::model::ColumnOptions::default(),
                width_px: 200.0,
            };
            let _ = store.add_column("todos", &new_col).await.unwrap();
            let _ = store
                .update_column("todos", "notes", &ColumnUpdatePatch::default())
                .await
                .unwrap();
            store.drop_column("todos", "notes").await.unwrap();
            store.update_table_meta("todos", "Tasks", false).await.unwrap();
            store.drop_table("todos").await.unwrap();
            assert_eq!(store.get_view(21).await.unwrap().id, 21);
        });

        let reqs = mock.recorded_requests();
        assert_eq!(reqs.len(), 8);
        assert_eq!(reqs[0].method, HttpMethod::Post);
        assert_eq!(reqs[0].url, "https://api.example.com/api/v1/tables");
        assert_eq!(reqs[1].method, HttpMethod::Get);
        assert_eq!(reqs[1].url, "https://api.example.com/api/v1/tables/todos/schema");
        assert_eq!(reqs[2].method, HttpMethod::Post);
        assert_eq!(reqs[2].url, "https://api.example.com/api/v1/tables/todos/columns");
        assert_eq!(reqs[3].method, HttpMethod::Patch);
        assert_eq!(
            reqs[3].url,
            "https://api.example.com/api/v1/tables/todos/columns/notes"
        );
        assert_eq!(reqs[4].method, HttpMethod::Delete);
        assert_eq!(
            reqs[4].url,
            "https://api.example.com/api/v1/tables/todos/columns/notes"
        );
        assert_eq!(reqs[5].method, HttpMethod::Patch);
        assert_eq!(reqs[5].url, "https://api.example.com/api/v1/tables/todos");
        assert_eq!(reqs[6].method, HttpMethod::Delete);
        assert_eq!(reqs[6].url, "https://api.example.com/api/v1/tables/todos");
        assert_eq!(reqs[7].method, HttpMethod::Get);
        assert_eq!(reqs[7].url, "https://api.example.com/api/v1/views/21");
    }

    #[test]
    fn decode_http_error_reconstructs_api_errors_and_proxy_fallbacks() {
        // 409 VersionConflict with full current_row
        let conflict = CoreError::VersionConflict {
            row_id: 42,
            expected_version: 2,
            current_row: Some(Box::new(sample_row())),
        };
        let wire = ApiError::from_core_error(&conflict);
        let decoded = decode_http_error(409, &serde_json::to_string(&wire).unwrap());
        match decoded {
            CoreError::VersionConflict {
                row_id,
                expected_version,
                current_row,
            } => {
                assert_eq!(row_id, 42);
                assert_eq!(expected_version, 2);
                assert_eq!(current_row.unwrap().row_version, 3);
            }
            other => panic!("expected VersionConflict, got {other:?}"),
        }

        // 409 ConstraintViolation
        let constraint = ApiError::new(ApiErrorCode::ConstraintViolation, "view is locked");
        assert!(matches!(
            decode_http_error(409, &serde_json::to_string(&constraint).unwrap()),
            CoreError::ConstraintViolation(ref m) if m == "view is locked"
        ));

        // 401 Unauthorized
        let unauth = ApiError::new(ApiErrorCode::Unauthorized, "session expired");
        assert!(matches!(
            decode_http_error(401, &serde_json::to_string(&unauth).unwrap()),
            CoreError::Unauthorized(ref m) if m == "session expired"
        ));

        // 409 HasChildren with detail
        let has_children = ApiError::with_detail(
            ApiErrorCode::HasChildren,
            "has children",
            ApiErrorDetail::HasChildren {
                row_id: 9,
                child_count: 4,
            },
        );
        assert!(matches!(
            decode_http_error(409, &serde_json::to_string(&has_children).unwrap()),
            CoreError::HasChildren {
                row_id: 9,
                child_count: 4
            }
        ));

        // Non-JSON reverse-proxy fallback responses
        assert!(matches!(
            decode_http_error(401, "<html>401 Unauthorized</html>"),
            CoreError::Unauthorized(_)
        ));
        assert!(matches!(
            decode_http_error(403, "Forbidden"),
            CoreError::Forbidden(_)
        ));
        assert!(matches!(
            decode_http_error(404, "Not Found"),
            CoreError::NotFound(_)
        ));
        assert!(matches!(
            decode_http_error(409, "Conflict"),
            CoreError::ConstraintViolation(_)
        ));
        assert!(matches!(
            decode_http_error(502, "Bad Gateway"),
            CoreError::Remote(_)
        ));
    }

    #[test]
    fn sse_parser_handles_chunked_frames_heartbeats_comments_and_utf8_splits() {
        let mut versions = HashMap::new();
        versions.insert(7, 4);
        let row_ev = SseEvent::RowChanges {
            table: "待办_todos".into(),
            upserted_ids: vec![7],
            deleted_ids: vec![8],
            versions: versions.clone(),
        };
        let hb = SseEvent::Heartbeat {
            server_time_ms: 1_797_950_200_000,
        };
        let schema_ev = SseEvent::SchemaChanged {
            table: "todos".into(),
        };

        let raw_stream = format!(
            ": keep-alive comment\r\n\
             event: heartbeat\r\n\
             data: {}\r\n\r\n\
             event: row_changes\n\
             data: {}\n\n\
             data: not-valid-json\n\n\
             event: schema_changed\n\
             data: {}\n\n",
            serde_json::to_string(&hb).unwrap(),
            serde_json::to_string(&row_ev).unwrap(),
            serde_json::to_string(&schema_ev).unwrap(),
        );

        // Feed byte-by-byte to stress UTF-8 multi-byte CJK boundaries and line splits!
        let mut parser = SseParser::new();
        let mut received = Vec::new();
        for chunk in raw_stream.as_bytes().chunks(3) {
            received.extend(parser.push_bytes(chunk));
        }
        received.extend(parser.finish());

        assert_eq!(
            received,
            vec![
                RealtimeEvent::RowChanges {
                    table: "待办_todos".into(),
                    upserted_ids: vec![7],
                    deleted_ids: vec![8],
                    versions,
                },
                RealtimeEvent::SchemaChanged {
                    table: "todos".into(),
                },
            ]
        );
    }

    #[test]
    fn mock_transport_exercises_full_workspace_store_protocol_and_audit_headers() {
        let mut snap = build_sample_todos_snapshot();
        let first_row_id = *snap.rows.keys().next().unwrap();
        let formula_col_id = snap
            .schema
            .columns
            .iter()
            .find(|c| c.is_formula)
            .map(|c| c.id)
            .unwrap_or_else(|| snap.schema.columns[0].id);
        snap.computed
            .insert((first_row_id, formula_col_id), CellValue::Number(99.5));

        let schema = sample_schema();
        let col = schema.columns[0].clone();
        let row = sample_row();
        let view = ViewDef {
            id: 11,
            table_id: schema.id,
            name: "Kanban".into(),
            view_type: ViewType::Kanban,
            config: ViewConfig::default(),
            position: 1,
        };
        let ts = Utc.with_ymd_and_hms(2026, 12, 22, 12, 0, 0).unwrap();
        let layout = PageLayout {
            id: 5,
            name: "default".into(),
            dock_state_json: serde_json::json!({"version": 2}),
            updated_at: ts,
        };
        let link = WidgetLink {
            id: 1,
            page_id: 5,
            source_widget_id: "grid".into(),
            target_widget_id: "detail".into(),
            link_kind: WidgetLinkKind::DetailOfSelected,
            target_column_name: None,
        };
        let mut after_data = serde_json::Map::new();
        after_data.insert("title".into(), serde_json::json!("Ship 1B"));
        let audit_entry = RowAuditEntry {
            id: 77,
            table_name: "todos".into(),
            row_id: 42,
            op: "UPDATE".into(),
            actor_source: ActorSource::Desktop,
            actor_detail: Some("Finley (desktop)".into()),
            batch_id: None,
            row_version: Some(3),
            before_data: None,
            after_data: Some(after_data),
            changed_fields: vec!["title".into()],
            created_at: ts,
        };

        let mock = Arc::new(
            MockTransport::new(vec![
                // 1. health
                json_ok(&HealthResponse {
                    status: "ok".into(),
                    version: "0.2.0".into(),
                    store_kind: StoreKind::Postgres,
                }),
                // 2. list_tables
                json_ok(&ListTablesResponse { tables: vec![] }),
                // 3. load_table_snapshot (with server-evaluated computed formula!)
                json_ok(&TableSnapshotResponse::from_snapshot(&snap)),
                // 4. create_row
                json_ok(&row),
                // 5. update_row -> 409 VersionConflict
                api_err_resp(&CoreError::VersionConflict {
                    row_id: 42,
                    expected_version: 2,
                    current_row: Some(Box::new(row.clone())),
                }),
                // 6. adjust_numeric
                json_ok(&row),
                // 7. move_node_with_rebalance
                json_ok(&row),
                // 8. delete_row
                json_ok(&DeleteRowsResponse { deleted_count: 1 }),
                // 9. fetch_row_by_id
                json_ok(&FetchRowResponse {
                    row: Some(row.clone()),
                }),
                // 10. fetch_rows_by_ids
                json_ok(&FetchRowsResponse {
                    rows: vec![row.clone()],
                }),
                // 11. query_subtree_ids
                json_ok(&QuerySubtreeIdsResponse {
                    entries: vec![SubtreeIdEntry {
                        row_id: 42,
                        depth: 1,
                    }],
                }),
                // 12. restore_rows
                json_ok(&FetchRowsResponse {
                    rows: vec![row.clone()],
                }),
                // 13. batch_write_rows
                json_ok(&BatchWriteResult {
                    table: "todos".into(),
                    batch_id: "b-1".into(),
                    applied_count: 1,
                    ref_map: BTreeMap::new(),
                    results: vec![],
                    trigger_warnings: Vec::new(),
                }),
                // 14. import_rows_atomic
                json_ok(&ImportCommitResult {
                    table: "todos".into(),
                    batch_id: "imp-1".into(),
                    inserted_count: 1,
                    inserted_rows: vec![row.clone()],
                    trigger_warnings: Vec::new(),
                }),
                // 15. delete_rows_by_ids
                json_ok(&DeleteRowsResponse { deleted_count: 2 }),
                // 16. paste_rows_atomic
                json_ok(&PasteCommitResult {
                    table: "todos".into(),
                    batch_id: "paste-1".into(),
                    updated_rows: vec![row.clone()],
                    inserted_rows: vec![],
                    trigger_warnings: Vec::new(),
                }),
                // 17. apply_paste_undo_redo_atomic
                json_ok(&PasteUndoRedoResult {
                    updated_rows: vec![row.clone()],
                    restored_rows: vec![],
                    deleted_count: 1,
                }),
                // 18. list_views / create_view / update_view / delete_view
                json_ok(&ListViewsResponse {
                    views: vec![view.clone()],
                }),
                json_ok(&view),
                json_ok(&view),
                no_content(),
                // 22. save_page_layout / load_page_layout / widget_links
                json_ok(&layout),
                json_ok(&LoadPageLayoutResponse {
                    layout: Some(layout.clone()),
                }),
                json_ok(&ListWidgetLinksResponse {
                    links: vec![link.clone()],
                }),
                json_ok(&ListWidgetLinksResponse {
                    links: vec![link.clone()],
                }),
                // 26. audit history / recent / get / rollback
                json_ok(&AuditEntriesResponse {
                    entries: vec![audit_entry.clone()],
                }),
                json_ok(&AuditEntriesResponse {
                    entries: vec![audit_entry.clone()],
                }),
                json_ok(&AuditEntryResponse {
                    entry: Some(audit_entry.clone()),
                }),
                json_ok(&RollbackResult {
                    audit_id: 77,
                    table_name: "todos".into(),
                    row_id: 42,
                    action: "updated".into(),
                    restored_row: Some(row.clone()),
                    deleted_row_id: None,
                    skipped_columns: vec![],
                    parent_reset_to_root: false,
                }),
                // 30. evaluate_formulas & preview_formula & upsert_formula_column & delete_formula_column
                json_ok(&EvaluateFormulasResponse {
                    table: "todos".into(),
                    computed: BTreeMap::new(),
                }),
                json_ok(&PreviewFormulaResponse {
                    samples: vec![(42, CellValue::Number(99.5))],
                }),
                json_ok(&col),
                json_ok(&DeleteFormulaColumnResponse { deleted: true }),
                // 34. seed_sample_tables & seed_stress_table
                json_ok(&SeedSampleTablesResponse {
                    created_tables: vec!["todos".into()],
                }),
                json_ok(&SeedStressTableResponse { inserted_rows: 100 }),
            ])
            .with_sse_events(vec![RealtimeEvent::TablesChanged]),
        );

        let cfg = RemoteStoreConfig::new("https://demo.teabloom.dev")
            .unwrap()
            .with_audit_context(AuditContext::desktop_with_actor(Some("Finley")))
            .with_bearer_token(Some("tok_123".into()));
        let store = RemoteHttpStore::with_transport(cfg, Arc::clone(&mock) as Arc<dyn HttpTransport>);

        block_on(async {
            let health = store.health().await.unwrap();
            assert_eq!(health.store_kind, StoreKind::Postgres);

            assert!(store.list_tables().await.unwrap().is_empty());

            // Snapshot preserves server-computed formula cells!
            let loaded = store.load_table_snapshot("todos").await.unwrap();
            assert_eq!(
                loaded.computed.get(&(first_row_id, formula_col_id)),
                Some(&CellValue::Number(99.5))
            );

            let created = store
                .create_row(&schema, &row.values, Some(1), 1500.0)
                .await
                .unwrap();
            assert_eq!(created.id, 42);

            let conflict = store
                .update_row(&schema, 42, &row.values, 2)
                .await
                .unwrap_err();
            assert!(matches!(
                conflict,
                CoreError::VersionConflict {
                    row_id: 42,
                    expected_version: 2,
                    ..
                }
            ));

            assert_eq!(
                store
                    .adjust_numeric(&schema, 42, "qty", 5.0, Some(0.0), None)
                    .await
                    .unwrap()
                    .id,
                42
            );
            assert_eq!(
                store
                    .move_node_with_rebalance(&schema, 42, None, 1000.0, &[(43, 2000.0)])
                    .await
                    .unwrap()
                    .id,
                42
            );
            assert_eq!(
                store
                    .delete_row(&schema, 42, ChildDeletePolicy::Reparent)
                    .await
                    .unwrap(),
                1
            );
            assert!(store.fetch_row_by_id(&schema, 42).await.unwrap().is_some());
            assert_eq!(store.fetch_rows_by_ids(&schema, &[42]).await.unwrap().len(), 1);
            assert_eq!(
                store
                    .query_subtree_ids("todos", Some(1), Some(3))
                    .await
                    .unwrap(),
                vec![(42, 1)]
            );
            assert_eq!(
                store
                    .restore_rows(&schema, std::slice::from_ref(&row), &[])
                    .await
                    .unwrap()
                    .len(),
                1
            );

            let mcp_audit = AuditContext::mcp_with_actor(Some("agent"));
            assert_eq!(
                store
                    .batch_write_rows("todos", &[], Some(&mcp_audit))
                    .await
                    .unwrap()
                    .applied_count,
                1
            );
            assert_eq!(
                store
                    .import_rows_atomic(
                        &schema,
                        &ImportCommitPlan {
                            restore_hierarchy: false,
                            rows: vec![PlannedImportRow {
                                source_line: 1,
                                source_key: None,
                                parent_source_key: None,
                                depth: 0,
                                values: row.values.clone(),
                            }],
                        },
                        None,
                    )
                    .await
                    .unwrap()
                    .inserted_count,
                1
            );
            assert_eq!(
                store
                    .delete_rows_by_ids(&schema, &[42], ChildDeletePolicy::Cascade, None)
                    .await
                    .unwrap(),
                2
            );
            assert_eq!(
                store
                    .paste_rows_atomic(
                        &schema,
                        &PasteCommitPlan {
                            updates: vec![PlannedPasteUpdate {
                                row_id: 42,
                                expected_row_version: 3,
                                patch: row.values.clone(),
                                old_values: BTreeMap::new(),
                            }],
                            inserts: vec![PlannedPasteInsert {
                                source_line: 1,
                                values: row.values.clone(),
                            }],
                            skipped_header: false,
                            skipped_formula_cells: 0,
                            ignored_overflow_columns: 0,
                            target_cell_count: 2,
                        },
                        None,
                    )
                    .await
                    .unwrap()
                    .updated_rows
                    .len(),
                1
            );
            assert_eq!(
                store
                    .apply_paste_undo_redo_atomic(&schema, &[], &[42], &[], None)
                    .await
                    .unwrap()
                    .deleted_count,
                1
            );

            assert_eq!(store.list_views("todos").await.unwrap().len(), 1);
            assert_eq!(
                store
                    .create_view("todos", "Kanban", ViewType::Kanban, &ViewConfig::default())
                    .await
                    .unwrap()
                    .id,
                11
            );
            assert_eq!(
                store.update_view(11, Some("Board"), None, None).await.unwrap().id,
                11
            );
            store.delete_view(11).await.unwrap();

            assert_eq!(
                store
                    .save_page_layout("default", &serde_json::json!({"version": 2}))
                    .await
                    .unwrap()
                    .id,
                5
            );
            assert!(store.load_page_layout("default").await.unwrap().is_some());
            assert_eq!(store.list_widget_links(5).await.unwrap().len(), 1);
            assert_eq!(store.replace_widget_links(5, &[link]).await.unwrap().len(), 1);

            assert_eq!(store.list_row_history("todos", 42, 20, 0).await.unwrap().len(), 1);
            assert_eq!(
                store
                    .list_table_recent_audit("todos", Some(ActorSource::Desktop), 10, 0)
                    .await
                    .unwrap()
                    .len(),
                1
            );
            assert!(store.get_audit_entry(77).await.unwrap().is_some());
            assert_eq!(
                store
                    .rollback_row_to_audit(77, Some("revert"))
                    .await
                    .unwrap()
                    .row_id,
                42
            );

            let _ = store.evaluate_formulas("todos", &[42]).await.unwrap();
            let preview = store
                .preview_formula(
                    "todos",
                    &PreviewFormulaRequest {
                        col_name: "total".into(),
                        display_name: "Total".into(),
                        formula_expr: "row.qty * 2".into(),
                        unit: None,
                        sample_limit: Some(5),
                    },
                )
                .await
                .unwrap();
            assert_eq!(preview.samples.len(), 1);
            let _ = store
                .upsert_formula_column("todos", "total", "Total", "row.qty * 2", None)
                .await
                .unwrap();
            assert!(store.delete_formula_column("todos", "total").await.unwrap());

            assert_eq!(store.seed_sample_tables().await.unwrap(), vec!["todos"]);
            assert_eq!(store.seed_stress_table("stress", 100).await.unwrap(), 100);
        });

        // Subscribe SSE via mock transport
        let mut rx = store.subscribe_changes().unwrap().expect("sse receiver");
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev, RealtimeEvent::TablesChanged);

        // Verify AuditContext headers, Authorization header, and audit_override forwarding
        let reqs = mock.recorded_requests();
        assert!(reqs[0].url.ends_with("/healthz"));
        assert!(reqs[0]
            .headers
            .iter()
            .any(|(k, v)| k == HEADER_ACTOR_SOURCE && v == "desktop"));
        assert!(reqs[0]
            .headers
            .iter()
            .any(|(k, v)| k == HEADER_ACTOR_DETAIL && v == "Finley (desktop)"));
        assert!(reqs[0]
            .headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer tok_123"));

        // batch_write_rows (request index 12) forwarded mcp audit_override in both header and body
        let batch_req = &reqs[12];
        assert!(batch_req.url.ends_with("/api/v1/tables/todos/rows/batch"));
        assert!(batch_req
            .headers
            .iter()
            .any(|(k, v)| k == HEADER_ACTOR_SOURCE && v == "mcp"));
        assert!(batch_req
            .headers
            .iter()
            .any(|(k, v)| k == HEADER_ACTOR_DETAIL && v == "agent (mcp)"));

        // SSE subscription hit /api/v1/events with text/event-stream
        let sse_req = reqs.last().unwrap();
        assert_eq!(sse_req.url, "https://demo.teabloom.dev/api/v1/events");
        assert!(sse_req
            .headers
            .iter()
            .any(|(k, v)| k == "accept" && v == "text/event-stream"));
    }

    #[test]
    fn core_service_preserves_server_computed_formulas_for_remote_store() {
        let mut snap = build_sample_todos_snapshot();
        let first_row_id = *snap.rows.keys().next().unwrap();
        let formula_col_id = snap
            .schema
            .columns
            .iter()
            .find(|c| c.is_formula)
            .map(|c| c.id)
            .unwrap_or_else(|| snap.schema.columns[0].id);
        snap.computed
            .insert((first_row_id, formula_col_id), CellValue::Number(777.25));

        let mock = Arc::new(MockTransport::new(vec![json_ok(
            &TableSnapshotResponse::from_snapshot(&snap),
        )]));
        let store = RemoteHttpStore::with_transport(RemoteStoreConfig::same_origin(), mock);
        let core = crate::service::CoreService::from_store(store, crate::formula::FormulaEngine::new());
        assert_eq!(core.backend_kind(), StoreKind::Remote);
        assert!(core.backend_kind().is_persistent_backend());

        let (loaded, _, _) = block_on(core.load_evaluated_snapshot("todos")).unwrap();
        assert_eq!(
            loaded.computed.get(&(first_row_id, formula_col_id)),
            Some(&CellValue::Number(777.25))
        );
    }

    /// Real loopback TCP/HTTP + SSE integration test exercising `HyperHttpTransport` end-to-end.
    #[cfg(feature = "native")]
    #[tokio::test]
    async fn native_hyper_transport_roundtrips_json_errors_and_sse_reconnect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut sse_connections = 0usize;
            for _ in 0..5 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_text.lines().next().unwrap_or("");

                if first_line.starts_with("GET /healthz ") {
                    let body = serde_json::to_string(&HealthResponse {
                        status: "ok".into(),
                        version: "0.2.0".into(),
                        store_kind: StoreKind::Sqlite,
                    })
                    .unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                } else if first_line.starts_with("GET /api/v1/tables ") {
                    let err = ApiError::new(ApiErrorCode::Unauthorized, "login required");
                    let body = serde_json::to_string(&err).unwrap();
                    let resp = format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                } else if first_line.starts_with("GET /api/v1/events ") {
                    sse_connections += 1;
                    let sse_payload = if sse_connections == 1 {
                        serde_json::to_string(&SseEvent::TablesChanged).unwrap()
                    } else {
                        serde_json::to_string(&SseEvent::SchemaChanged {
                            table: "todos".into(),
                        })
                        .unwrap()
                    };
                    let chunk = format!("event: update\ndata: {sse_payload}\n\n");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{chunk}"
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                }
            }
        });

        let cfg = RemoteStoreConfig::new(format!("http://{addr}"))
            .unwrap()
            .with_sse_reconnect_backoff(50, 100);
        let store = RemoteHttpStore::from_config(cfg).unwrap();

        // 1. Health check succeeds over real HTTP
        let health = store.health().await.unwrap();
        assert_eq!(health.status, "ok");
        assert_eq!(health.store_kind, StoreKind::Sqlite);

        // 2. 401 Unauthorized is losslessly reconstructed
        let err = store.list_tables().await.unwrap_err();
        assert!(matches!(err, CoreError::Unauthorized(ref m) if m == "login required"));

        // 3. SSE stream receives first event, then reconnects after EOF and emits Reconnected + second event
        let mut rx = store.subscribe_changes().unwrap().expect("native sse rx");
        let first = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("first sse event timeout")
            .expect("first sse event");
        assert_eq!(first, RealtimeEvent::TablesChanged);

        let reconnected = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("reconnected event timeout")
            .expect("reconnected event");
        assert_eq!(reconnected, RealtimeEvent::Reconnected);

        let second = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("second sse event timeout")
            .expect("second sse event");
        assert_eq!(
            second,
            RealtimeEvent::SchemaChanged {
                table: "todos".into()
            }
        );

        drop(rx);
        server.abort();
    }
}
