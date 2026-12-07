//! Teabloom MCP Server (`teabloom-mcp`)
//!
//! Exposes Teabloom's PostgreSQL-backed TreeGrid & QuickJS formula workspace to AI agents
//! over the Model Context Protocol (`rmcp 3.12`):
//! - Default: `stdio` transport (zero open ports, ready for Claude Code / Delta)
//! - Optional: `--http [addr]` Streamable HTTP transport (default `127.0.0.1:8787`),
//!   protected by `TEABLOOM_MCP_TOKEN` Bearer authentication.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig,
};
use rmcp::transport::io::stdio;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use teabloom_core::{
    ChildDeletePolicy, ColType, ColumnOptions, CoreError, CoreService, FormulaEngine, NewColumnDef,
    NewTableDef, PgStore, RowId, SelectOption, SortDirection, SortSpec, TeabloomConfig,
};
use tokio::net::TcpListener;

const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:8787";

#[derive(Debug, Clone, PartialEq, Eq)]
enum TransportMode {
    Stdio,
    Http(SocketAddr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliArgs {
    transport: TransportMode,
    database_url: Option<String>,
}

fn parse_cli_args<I: IntoIterator<Item = String>>(args: I) -> Result<CliArgs, String> {
    let mut transport = TransportMode::Stdio;
    let mut database_url = None;
    let mut iter = args.into_iter().skip(1).peekable();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--http" => {
                let addr_str = match iter.peek() {
                    Some(next) if !next.starts_with("--") => iter.next().unwrap(),
                    _ => DEFAULT_HTTP_ADDR.to_string(),
                };
                let addr: SocketAddr = addr_str
                    .parse()
                    .map_err(|e| format!("invalid --http bind address `{addr_str}`: {e}"))?;
                transport = TransportMode::Http(addr);
            }
            "--database-url" => {
                let url = iter
                    .next()
                    .ok_or_else(|| "--database-url requires a PostgreSQL URL argument".to_string())?;
                database_url = Some(url);
            }
            "--help" | "-h" => {
                return Err(help_text());
            }
            "--version" | "-V" => {
                return Err(version_text());
            }
            other => {
                return Err(format!("unknown argument `{other}`\n\n{}", help_text()));
            }
        }
    }

    Ok(CliArgs {
        transport,
        database_url,
    })
}

fn version_text() -> String {
    format!("teabloom-mcp {}", env!("CARGO_PKG_VERSION"))
}

fn help_text() -> String {
    format!(
        "teabloom-mcp {} — Teabloom Model Context Protocol Server\n\n\
         USAGE:\n  \
           teabloom-mcp [--http [ADDR]] [--database-url URL]\n\n\
         OPTIONS:\n  \
           --http [ADDR]         Serve Streamable HTTP instead of stdio (default: {DEFAULT_HTTP_ADDR})\n  \
           --database-url URL    Override DATABASE_URL / ~/.config/teabloom/config.toml\n  \
           -V, --version         Print version\n  \
           -h, --help            Print this help\n\n\
         ENVIRONMENT:\n  \
           DATABASE_URL          PostgreSQL connection string\n  \
           TEABLOOM_MCP_TOKEN    Bearer token required by --http mode\n",
        env!("CARGO_PKG_VERSION")
    )
}

/// Constant-time comparison to avoid timing side channels on Bearer tokens.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn verify_bearer_header(auth_header: Option<&str>, expected_token: &str) -> bool {
    let Some(raw) = auth_header else {
        return false;
    };
    let Some(token) = raw.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(token.as_bytes(), expected_token.as_bytes())
}

// ---------------------------------------------------------------------------
// MCP Tool Parameter Schemas (10 tools matching docs/design.md §7.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
struct DescribeTableParams {
    /// Registered table name (e.g. `todos`, `inventory`, `suppliers`).
    table: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SortParam {
    /// Column name to sort by (physical or formula column).
    column: String,
    /// Sort direction: `"asc"` (default) or `"desc"`.
    #[serde(default)]
    direction: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct QueryRowsParams {
    /// Registered table name.
    table: String,
    /// Optional structured filters keyed by column name (supports exact values, substring text match,
    /// `parent_id`, or operator objects like `{"gt": 10, "lte": 100}` / `{"contains": "foo"}`).
    #[serde(default)]
    filters: Option<Map<String, Value>>,
    /// Optional sibling sort specification.
    #[serde(default)]
    sort: Option<SortParam>,
    /// Maximum rows to return (default 100, capped at 500).
    #[serde(default)]
    limit: Option<usize>,
    /// Pagination offset (default 0).
    #[serde(default)]
    offset: Option<usize>,
    /// Include QuickJS computed formula columns (default true).
    #[serde(default = "default_true")]
    include_formulas: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GetTreeParams {
    /// Registered table name.
    table: String,
    /// Optional root row ID; omit to return all top-level trees.
    #[serde(default)]
    root_id: Option<RowId>,
    /// Optional maximum depth relative to the requested root(s) (0 = roots only).
    #[serde(default)]
    max_depth: Option<u32>,
    /// Include bottom-up QuickJS tree rollup formula columns (default true).
    #[serde(default = "default_true")]
    include_formulas: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateRowParams {
    /// Registered table name.
    table: String,
    /// Column name -> JSON value map (formula columns are rejected).
    values: Map<String, Value>,
    /// Optional parent row ID for tree nesting.
    #[serde(default)]
    parent_id: Option<RowId>,
    /// Optional explicit sibling sort order.
    #[serde(default)]
    sort_order: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpdateRowParams {
    /// Registered table name.
    table: String,
    /// Row ID to update.
    id: RowId,
    /// Partial column name -> JSON value patch.
    patch: Map<String, Value>,
    /// Optional optimistic locking version; if mismatched, returns conflict details with the latest row.
    #[serde(default)]
    expected_row_version: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DeleteRowParams {
    /// Registered table name.
    table: String,
    /// Row ID to delete.
    id: RowId,
    /// Explicit policy for child rows: `"reject"` | `"reparent"` | `"cascade"`.
    child_policy: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MoveNodeParams {
    /// Registered table name.
    table: String,
    /// Row ID to move.
    id: RowId,
    /// New parent row ID (`null` / omitted moves the node to top-level).
    #[serde(default)]
    new_parent_id: Option<RowId>,
    /// Optional explicit sibling sort order at the destination.
    #[serde(default)]
    new_sort_order: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AdjustNumericParams {
    /// Registered table name.
    table: String,
    /// Row ID to adjust.
    id: RowId,
    /// Integer or Number column name.
    column: String,
    /// Signed delta to add atomically (`col = col + delta`).
    delta: f64,
    /// Optional lower bound check (e.g. `0` to prevent negative inventory).
    #[serde(default)]
    min_value: Option<f64>,
    /// Optional upper bound check.
    #[serde(default)]
    max_value: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct UpsertFormulaColumnParams {
    /// Registered table name.
    table: String,
    /// Formula column identifier (`[a-z][a-z0-9_]*`).
    name: String,
    /// Human-readable column title.
    display_name: String,
    /// JavaScript expression evaluated in QuickJS with `row`, `children`, `parent`, and `ref(col)`.
    formula_expr: String,
    /// Optional display unit suffix (e.g. `"%"`, `"¥"`).
    #[serde(default)]
    unit: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct McpSelectChoiceParam {
    /// Allowed choice string value.
    value: String,
    /// Optional badge color (`"slate"`, `"blue"`, `"green"`, `"amber"`, `"red"`, `"purple"`).
    #[serde(default)]
    color: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct McpColumnDefParam {
    /// Physical column identifier (`[a-z][a-z0-9_]*`, non-reserved).
    name: String,
    /// Human-readable column title (defaults to `name` if omitted).
    #[serde(default)]
    display_name: Option<String>,
    /// Column type: `"text"`, `"number"`, `"integer"`, `"boolean"`, `"date"`, `"single_select"`, `"multi_select"`, `"reference"`, or `"formula"`.
    col_type: String,
    /// Formula JS expression (only when `col_type` is `"formula"`).
    #[serde(default)]
    formula_expr: Option<String>,
    /// Allowed choices for `"single_select"` or `"multi_select"` columns.
    #[serde(default)]
    choices: Vec<McpSelectChoiceParam>,
    /// Target table name for `"reference"` columns.
    #[serde(default)]
    ref_table: Option<String>,
    /// Optional display column in the referenced table.
    #[serde(default)]
    ref_display_col: Option<String>,
    /// Optional display unit suffix (e.g. `"%"`, `"¥"`).
    #[serde(default)]
    unit: Option<String>,
    /// Show inline `- / +` atomic stepper buttons on numeric/integer cells.
    #[serde(default)]
    stepper: bool,
    /// Optional initial column width in pixels (defaults to 160).
    #[serde(default)]
    width_px: Option<f32>,
}

impl McpColumnDefParam {
    fn into_new_column_def(self) -> Result<NewColumnDef, McpError> {
        let col_type = ColType::parse(&self.col_type).map_err(map_core_error)?;
        let is_formula = col_type == ColType::Formula;
        let display_name = self
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.name)
            .to_string();
        let choices = self
            .choices
            .into_iter()
            .map(|c| SelectOption {
                value: c.value,
                color: c.color,
            })
            .collect();
        Ok(NewColumnDef {
            name: self.name,
            display_name,
            col_type,
            is_formula,
            formula_expr: self.formula_expr,
            options: ColumnOptions {
                choices,
                ref_table: self.ref_table,
                ref_display_col: self.ref_display_col,
                unit: self.unit,
                stepper: self.stepper,
                ..Default::default()
            },
            width_px: self.width_px.unwrap_or(160.0),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateTableParams {
    /// Physical table identifier (`[a-z][a-z0-9_]*`).
    name: String,
    /// Human-readable display title (defaults to `name` if omitted).
    #[serde(default)]
    display_name: Option<String>,
    /// Enable parent-child TreeGrid hierarchy (default true).
    #[serde(default = "default_true")]
    tree_enabled: bool,
    /// Optional primary display column name (defaults to first column).
    #[serde(default)]
    primary_column_name: Option<String>,
    /// Initial column definitions (at least one column required).
    columns: Vec<McpColumnDefParam>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AddColumnParams {
    /// Registered table name.
    table: String,
    /// Physical column definition to add (for formulas, use `upsert_formula_column`).
    column: McpColumnDefParam,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DropColumnParams {
    /// Registered table name.
    table: String,
    /// Physical or formula column name to drop (cannot drop the last remaining column).
    column: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DropTableParams {
    /// Registered table name to permanently delete.
    table: String,
    /// Safety guard: must be explicitly `true` to confirm irreversible table deletion.
    confirm: bool,
}

fn default_true() -> bool {
    true
}

// ---------------------------------------------------------------------------
// MCP Server Implementation
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TeabloomMcpServer {
    core: Arc<CoreService>,
    tool_router: ToolRouter<Self>,
}

impl TeabloomMcpServer {
    fn new(core: Arc<CoreService>) -> Self {
        Self {
            core,
            tool_router: Self::tool_router(),
        }
    }
}

fn json_ok<T: Serialize>(value: &T) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| McpError::internal_error(format!("JSON serialization failed: {e}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn map_core_error(err: CoreError) -> McpError {
    match err {
        CoreError::InvalidIdentifier(_)
        | CoreError::UnknownTable(_)
        | CoreError::UnknownColumn { .. }
        | CoreError::InvalidValue { .. }
        | CoreError::ConstraintViolation(_)
        | CoreError::CycleDetected { .. }
        | CoreError::HasChildren { .. }
        | CoreError::FormulaCycle(_)
        | CoreError::FormulaError { .. } => McpError::invalid_params(err.to_string(), None),
        CoreError::VersionConflict {
            row_id,
            expected_version,
            current_row,
        } => {
            let detail = json!({
                "error": "version_conflict",
                "row_id": row_id,
                "expected_row_version": expected_version,
                "current_row": current_row,
            });
            McpError::invalid_params(
                format!(
                    "optimistic lock conflict on row {row_id}: expected version {expected_version}; latest row included in data"
                ),
                Some(detail),
            )
        }
        other => McpError::internal_error(other.to_string(), None),
    }
}

#[tool_router]
impl TeabloomMcpServer {
    #[tool(
        name = "list_tables",
        description = "List all registered Teabloom tables with display names, row counts, and tree view configuration."
    )]
    async fn list_tables(&self) -> Result<CallToolResult, McpError> {
        let tables = self.core.list_tables().await.map_err(map_core_error)?;
        json_ok(&json!({ "tables": tables }))
    }

    #[tool(
        name = "describe_table",
        description = "Describe a table's full schema including physical columns, reference foreign keys, select choices, QuickJS formula expressions, and tree settings."
    )]
    async fn describe_table(
        &self,
        Parameters(params): Parameters<DescribeTableParams>,
    ) -> Result<CallToolResult, McpError> {
        let schema = self
            .core
            .describe_table(&params.table)
            .await
            .map_err(map_core_error)?;
        json_ok(&schema)
    }

    #[tool(
        name = "query_rows",
        description = "Query rows from a table with optional structured filters, sibling sorting, pagination, and QuickJS formula evaluation."
    )]
    async fn query_rows(
        &self,
        Parameters(params): Parameters<QueryRowsParams>,
    ) -> Result<CallToolResult, McpError> {
        let sort = match params.sort {
            Some(s) => {
                let direction = match s.direction.as_deref().unwrap_or("asc").to_lowercase().as_str()
                {
                    "asc" | "ascending" => SortDirection::Ascending,
                    "desc" | "descending" => SortDirection::Descending,
                    other => {
                        return Err(McpError::invalid_params(
                            format!("invalid sort direction `{other}`; expected `asc` or `desc`"),
                            None,
                        ));
                    }
                };
                Some(SortSpec {
                    column_name: s.column,
                    direction,
                })
            }
            None => None,
        };

        let result = self
            .core
            .query_rows(
                &params.table,
                params.filters.as_ref(),
                sort,
                params.limit.unwrap_or(100),
                params.offset.unwrap_or(0),
                params.include_formulas,
            )
            .await
            .map_err(map_core_error)?;
        json_ok(&result)
    }

    #[tool(
        name = "get_tree",
        description = "Fetch a hierarchical subtree via PostgreSQL recursive CTE with bottom-up QuickJS tree rollup formulas evaluated."
    )]
    async fn get_tree(
        &self,
        Parameters(params): Parameters<GetTreeParams>,
    ) -> Result<CallToolResult, McpError> {
        let roots = self
            .core
            .get_tree(
                &params.table,
                params.root_id,
                params.max_depth,
                params.include_formulas,
            )
            .await
            .map_err(map_core_error)?;
        json_ok(&json!({
            "table": params.table,
            "root_id": params.root_id,
            "roots": roots,
        }))
    }

    #[tool(
        name = "create_row",
        description = "Insert a new row with schema type validation and optional tree parent_id / sort_order. Broadcasts live updates to open Teabloom windows."
    )]
    async fn create_row(
        &self,
        Parameters(params): Parameters<CreateRowParams>,
    ) -> Result<CallToolResult, McpError> {
        let row = self
            .core
            .create_row_json(&params.table, &params.values, params.parent_id, params.sort_order)
            .await
            .map_err(map_core_error)?;
        json_ok(&row)
    }

    #[tool(
        name = "update_row",
        description = "Partially update a row by ID. Pass expected_row_version for strict optimistic locking; on conflict, returns the latest row so you can reconcile."
    )]
    async fn update_row(
        &self,
        Parameters(params): Parameters<UpdateRowParams>,
    ) -> Result<CallToolResult, McpError> {
        match self
            .core
            .update_row_json(
                &params.table,
                params.id,
                &params.patch,
                params.expected_row_version,
            )
            .await
        {
            Ok(row) => json_ok(&row),
            Err(CoreError::VersionConflict {
                row_id,
                expected_version,
                current_row,
            }) => {
                // Return structured conflict payload so agents can inspect current_row directly.
                let payload = json!({
                    "conflict": true,
                    "row_id": row_id,
                    "expected_row_version": expected_version,
                    "current_row": current_row,
                });
                let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
                Ok(CallToolResult::error(vec![ContentBlock::text(text)]))
            }
            Err(err) => Err(map_core_error(err)),
        }
    }

    #[tool(
        name = "delete_row",
        description = "Delete a row with an explicit child_policy (`reject`, `reparent`, or `cascade`) to prevent accidental subtree deletion."
    )]
    async fn delete_row(
        &self,
        Parameters(params): Parameters<DeleteRowParams>,
    ) -> Result<CallToolResult, McpError> {
        let policy = match params.child_policy.to_lowercase().as_str() {
            "reject" => ChildDeletePolicy::Reject,
            "reparent" => ChildDeletePolicy::Reparent,
            "cascade" => ChildDeletePolicy::Cascade,
            other => {
                return Err(McpError::invalid_params(
                    format!(
                        "invalid child_policy `{other}`; expected `reject`, `reparent`, or `cascade`"
                    ),
                    None,
                ));
            }
        };
        let deleted = self
            .core
            .delete_row(&params.table, params.id, policy)
            .await
            .map_err(map_core_error)?;
        json_ok(&json!({
            "table": params.table,
            "deleted_count": deleted,
        }))
    }

    #[tool(
        name = "move_node",
        description = "Move a tree node to a new parent_id and/or sibling sort_order inside a PostgreSQL transaction with recursive CTE cycle protection."
    )]
    async fn move_node(
        &self,
        Parameters(params): Parameters<MoveNodeParams>,
    ) -> Result<CallToolResult, McpError> {
        let row = self
            .core
            .move_node(
                &params.table,
                params.id,
                params.new_parent_id,
                params.new_sort_order,
            )
            .await
            .map_err(map_core_error)?;
        json_ok(&row)
    }

    #[tool(
        name = "adjust_numeric",
        description = "Atomically adjust an Integer or Number column (`col = col + delta`) with optional min_value / max_value bounds (ideal for inventory stock updates)."
    )]
    async fn adjust_numeric(
        &self,
        Parameters(params): Parameters<AdjustNumericParams>,
    ) -> Result<CallToolResult, McpError> {
        let row = self
            .core
            .adjust_numeric(
                &params.table,
                params.id,
                &params.column,
                params.delta,
                params.min_value,
                params.max_value,
            )
            .await
            .map_err(map_core_error)?;
        json_ok(&row)
    }

    #[tool(
        name = "upsert_formula_column",
        description = "Create or update a QuickJS virtual formula column after verifying JS syntax, dependency DAG acyclicity, and dry-run evaluation on sample rows."
    )]
    async fn upsert_formula_column(
        &self,
        Parameters(params): Parameters<UpsertFormulaColumnParams>,
    ) -> Result<CallToolResult, McpError> {
        let result = self
            .core
            .upsert_formula_column(
                &params.table,
                &params.name,
                &params.display_name,
                &params.formula_expr,
                params.unit,
            )
            .await
            .map_err(map_core_error)?;
        json_ok(&result)
    }

    #[tool(
        name = "create_table",
        description = "Create a new Teabloom table atomically across teabloom_data and teabloom_meta with typed physical and optional formula columns."
    )]
    async fn create_table(
        &self,
        Parameters(params): Parameters<CreateTableParams>,
    ) -> Result<CallToolResult, McpError> {
        let display_name = params
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&params.name)
            .to_string();
        let mut columns = Vec::with_capacity(params.columns.len());
        for col in params.columns {
            columns.push(col.into_new_column_def()?);
        }
        let def = NewTableDef {
            name: params.name,
            display_name,
            tree_enabled: params.tree_enabled,
            primary_column_name: params.primary_column_name,
            columns,
        };
        let schema = self
            .core
            .create_table(&def)
            .await
            .map_err(map_core_error)?;
        json_ok(&schema)
    }

    #[tool(
        name = "add_column",
        description = "Add a new physical column (text, number, integer, boolean, date, single_select, multi_select, or reference) to an existing Teabloom table."
    )]
    async fn add_column(
        &self,
        Parameters(params): Parameters<AddColumnParams>,
    ) -> Result<CallToolResult, McpError> {
        let def = params.column.into_new_column_def()?;
        let col = self
            .core
            .add_column(&params.table, &def)
            .await
            .map_err(map_core_error)?;
        json_ok(&col)
    }

    #[tool(
        name = "drop_column",
        description = "Drop a physical or formula column from an existing Teabloom table. Refuses to drop the last remaining column."
    )]
    async fn drop_column(
        &self,
        Parameters(params): Parameters<DropColumnParams>,
    ) -> Result<CallToolResult, McpError> {
        self.core
            .drop_column(&params.table, &params.column)
            .await
            .map_err(map_core_error)?;
        json_ok(&json!({
            "table": params.table,
            "dropped_column": params.column,
        }))
    }

    #[tool(
        name = "drop_table",
        description = "Permanently delete a Teabloom table and its metadata. Requires `confirm: true`."
    )]
    async fn drop_table(
        &self,
        Parameters(params): Parameters<DropTableParams>,
    ) -> Result<CallToolResult, McpError> {
        if !params.confirm {
            return Err(McpError::invalid_params(
                "drop_table requires `confirm: true` to permanently delete a table",
                None,
            ));
        }
        self.core
            .drop_table(&params.table)
            .await
            .map_err(map_core_error)?;
        json_ok(&json!({
            "dropped_table": params.table,
        }))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for TeabloomMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("teabloom-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Teabloom PostgreSQL TreeGrid & QuickJS formula workspace. \
                 Call list_tables / describe_table first to inspect schemas, reference columns, \
                 and existing formulas before querying or mutating rows.",
            )
    }
}

// ---------------------------------------------------------------------------
// HTTP Server (StreamableHttpService + Bearer Auth)
// ---------------------------------------------------------------------------

fn unauthorized_response() -> Response<BoxBody<Bytes, Infallible>> {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::WWW_AUTHENTICATE, "Bearer realm=\"teabloom-mcp\"")
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            Full::new(Bytes::from_static(
                br#"{"error":"unauthorized","message":"Missing or invalid Bearer token"}"#,
            ))
            .boxed(),
        )
        .expect("valid unauthorized response")
}

async fn run_http_server(
    addr: SocketAddr,
    core: Arc<CoreService>,
    bearer_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    if !addr.ip().is_loopback() && bearer_token.is_none() {
        return Err(format!(
            "refusing to bind non-loopback address {addr} without TEABLOOM_MCP_TOKEN set"
        )
        .into());
    }
    if bearer_token.is_none() {
        tracing::warn!(
            "TEABLOOM_MCP_TOKEN is not set; HTTP MCP endpoint on {addr} is accepting unauthenticated loopback requests"
        );
    }

    let session_manager = Arc::new(LocalSessionManager::default());
    let mut config = StreamableHttpServerConfig::default();
    if !addr.ip().is_loopback() {
        config.allowed_hosts.push(addr.ip().to_string());
        config.allowed_hosts.push(addr.to_string());
    }
    let cancel_token = config.cancellation_token.clone();

    let mcp_service = Arc::new(StreamableHttpService::new(
        move || Ok(TeabloomMcpServer::new(core.clone())),
        session_manager,
        config,
    ));

    let listener = TcpListener::bind(addr).await?;
    tracing::info!(
        "teabloom-mcp Streamable HTTP listening on http://{addr}/mcp (auth: {})",
        if bearer_token.is_some() {
            "Bearer token"
        } else {
            "loopback-only (no token)"
        }
    );

    let bearer_token = Arc::new(bearer_token);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                tracing::info!("Shutting down teabloom-mcp HTTP server...");
                cancel_token.cancel();
                break;
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::warn!("TCP accept error: {err}");
                        continue;
                    }
                };
                let service = mcp_service.clone();
                let token = bearer_token.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let service = service.clone();
                        let token = token.clone();
                        async move {
                            if let Some(expected) = token.as_deref() {
                                let auth = req
                                    .headers()
                                    .get(header::AUTHORIZATION)
                                    .and_then(|v| v.to_str().ok());
                                if !verify_bearer_header(auth, expected) {
                                    return Ok::<_, Infallible>(unauthorized_response());
                                }
                            }
                            Ok::<_, Infallible>(service.handle(req).await)
                        }
                    });
                    if let Err(err) = http1::Builder::new().serve_connection(io, svc).await {
                        tracing::debug!("HTTP connection {peer} closed: {err}");
                    }
                });
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Main Entrypoint
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    // IMPORTANT: Always write logs to stderr so stdio JSON-RPC framing stays clean.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = match parse_cli_args(std::env::args()) {
        Ok(a) => a,
        Err(msg) => {
            if msg.starts_with("teabloom-mcp") {
                println!("{msg}");
                std::process::exit(0);
            } else {
                eprintln!("{msg}");
                std::process::exit(2);
            }
        }
    };

    let db_url = match args.database_url {
        Some(url) => url,
        None => match TeabloomConfig::load() {
            Ok((cfg, source)) => {
                tracing::info!("Loaded database config from {source:?}");
                cfg.database_url
            }
            Err(err) => {
                eprintln!("Error loading Teabloom config: {err}");
                std::process::exit(1);
            }
        },
    };

    let store = match PgStore::connect(&db_url).await {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Error connecting to PostgreSQL: {err}");
            std::process::exit(1);
        }
    };
    if let Err(err) = store.run_migrations().await {
        eprintln!("Error running database migrations: {err}");
        std::process::exit(1);
    }

    let formula = FormulaEngine::new();

    let core = Arc::new(CoreService::new(store, formula));

    match args.transport {
        TransportMode::Stdio => {
            tracing::info!("Starting teabloom-mcp over stdio");
            let server = TeabloomMcpServer::new(core);
            let running = match server.serve(stdio()).await {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("MCP stdio serve error: {err}");
                    std::process::exit(1);
                }
            };
            if let Err(err) = running.waiting().await {
                eprintln!("MCP stdio transport error: {err}");
                std::process::exit(1);
            }
        }
        TransportMode::Http(addr) => {
            let bearer_token = std::env::var("TEABLOOM_MCP_TOKEN")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if let Err(err) = run_http_server(addr, core, bearer_token).await {
                eprintln!("MCP HTTP server error: {err}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_stdio_and_http_modes() {
        let stdio = parse_cli_args(["teabloom-mcp".to_string()]).unwrap();
        assert_eq!(stdio.transport, TransportMode::Stdio);
        assert_eq!(stdio.database_url, None);

        let http_default =
            parse_cli_args(["teabloom-mcp".to_string(), "--http".to_string()]).unwrap();
        assert_eq!(
            http_default.transport,
            TransportMode::Http(DEFAULT_HTTP_ADDR.parse().unwrap())
        );

        let http_custom = parse_cli_args([
            "teabloom-mcp".to_string(),
            "--http".to_string(),
            "127.0.0.1:9999".to_string(),
            "--database-url".to_string(),
            "postgres://localhost/teabloom".to_string(),
        ])
        .unwrap();
        assert_eq!(
            http_custom.transport,
            TransportMode::Http("127.0.0.1:9999".parse().unwrap())
        );
        assert_eq!(
            http_custom.database_url.as_deref(),
            Some("postgres://localhost/teabloom")
        );

        let ver = parse_cli_args(["teabloom-mcp".to_string(), "--version".to_string()])
            .unwrap_err();
        assert_eq!(ver, format!("teabloom-mcp {}", env!("CARGO_PKG_VERSION")));
        let short_ver =
            parse_cli_args(["teabloom-mcp".to_string(), "-V".to_string()]).unwrap_err();
        assert_eq!(short_ver, ver);
    }

    #[test]
    fn bearer_auth_verifies_exact_token() {
        assert!(verify_bearer_header(Some("Bearer secret-123"), "secret-123"));
        assert!(!verify_bearer_header(Some("Bearer secret-124"), "secret-123"));
        assert!(!verify_bearer_header(Some("Basic secret-123"), "secret-123"));
        assert!(!verify_bearer_header(None, "secret-123"));
        assert!(!verify_bearer_header(Some("Bearer "), "secret-123"));
    }

    #[test]
    fn tool_router_registers_all_fourteen_tools() {
        let router = TeabloomMcpServer::tool_router();
        let mut names: Vec<String> = router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();

        let mut expected = vec![
            "list_tables",
            "describe_table",
            "create_table",
            "add_column",
            "drop_column",
            "drop_table",
            "query_rows",
            "get_tree",
            "create_row",
            "update_row",
            "delete_row",
            "move_node",
            "adjust_numeric",
            "upsert_formula_column",
        ];
        expected.sort();

        assert_eq!(names, expected);
    }
}
