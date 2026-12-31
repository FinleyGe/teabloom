use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig,
};
use rmcp::{ErrorData as McpError, ServerHandler, tool, tool_handler, tool_router};
use serde::Serialize;
use serde_json::json;
use teabloom_core::{
    ColType, ColumnUpdatePatch, CoreError, CoreService, GanttViewConfig, GetTreeOptions,
    KanbanViewConfig, NewTableDef, QueryRowsOptions, SelectOption, TableSchema, ViewConfig,
    ViewType, available_gantt_color_columns, available_gantt_date_columns,
    available_kanban_group_columns,
};

use crate::params::{
    AddColumnParams, AdjustNumericParams, BatchWriteRowsParams, CreateRowParams, CreateTableParams,
    CreateViewParams, DeleteRowParams, DeleteViewParams, DescribeTableParams, DropColumnParams,
    DropTableParams, GetTreeParams, ListRowHistoryParams, ListViewsParams, MoveNodeParams,
    QueryRowsParams, SortParam, UpdateColumnParams, UpdateRowParams, UpdateTableMetaParams,
    UpdateViewParams, UpsertFormulaColumnParams, parse_actor_source, parse_child_policy,
    parse_view_type,
};

#[derive(Clone)]
pub struct TeabloomMcpServer {
    core: Arc<CoreService>,
    tool_router: ToolRouter<Self>,
}

impl TeabloomMcpServer {
    pub fn new(core: Arc<CoreService>) -> Self {
        Self {
            core,
            tool_router: Self::tool_router(),
        }
    }
}

/// Compact JSON serialization for token-efficient AI agent consumption.
fn json_ok<T: Serialize>(value: &T) -> Result<CallToolResult, McpError> {
    let text = serde_json::to_string(value)
        .map_err(|e| McpError::internal_error(format!("JSON serialization failed: {e}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

pub(crate) fn map_core_error(err: CoreError) -> McpError {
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
    // -----------------------------------------------------------------------
    // Schema & Table Management
    // -----------------------------------------------------------------------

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
        name = "update_table_meta",
        description = "Update a table's display_name and/or tree_enabled flag without altering columns or rows."
    )]
    async fn update_table_meta(
        &self,
        Parameters(params): Parameters<UpdateTableMetaParams>,
    ) -> Result<CallToolResult, McpError> {
        let schema = self
            .core
            .update_table_meta_partial(
                &params.table,
                params.display_name.as_deref(),
                params.tree_enabled,
            )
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
        name = "update_column",
        description = "Partially update an existing column's display_name, col_type, select choices, reference options, unit, stepper, markdown, default_value, default_formula, trigger_formula, trigger_watch_columns, trigger_on_create, or width_px."
    )]
    async fn update_column(
        &self,
        Parameters(params): Parameters<UpdateColumnParams>,
    ) -> Result<CallToolResult, McpError> {
        let col_type = params
            .col_type
            .as_deref()
            .map(ColType::parse)
            .transpose()
            .map_err(map_core_error)?;

        let has_option_changes = params.choices.is_some()
            || params.ref_table.is_some()
            || params.ref_display_col.is_some()
            || params.unit.is_some()
            || params.stepper.is_some()
            || params.markdown.is_some()
            || params.default_value.is_some()
            || params.default_formula.is_some()
            || params.trigger_formula.is_some()
            || params.trigger_watch_columns.is_some()
            || params.trigger_on_create.is_some();

        let merged_options = if has_option_changes {
            let schema = self
                .core
                .describe_table(&params.table)
                .await
                .map_err(map_core_error)?;
            let existing = schema.column_by_name(&params.column).ok_or_else(|| {
                map_core_error(CoreError::UnknownColumn {
                    table: params.table.clone(),
                    column: params.column.clone(),
                })
            })?;
            let next_type = col_type.unwrap_or(existing.col_type);
            let mut opts = existing.options.clone();
            if let Some(choices) = params.choices {
                opts.choices = choices
                    .into_iter()
                    .map(|c| SelectOption::new(c.value, c.color.as_deref()))
                    .collect();
            }
            if let Some(ref_table) = params.ref_table {
                let trimmed = ref_table.trim().to_string();
                opts.ref_table = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                };
            }
            if let Some(ref_display_col) = params.ref_display_col {
                let trimmed = ref_display_col.trim().to_string();
                opts.ref_display_col = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                };
            }
            if let Some(unit) = params.unit {
                let trimmed = unit.trim().to_string();
                opts.unit = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                };
            }
            if let Some(stepper) = params.stepper {
                opts.stepper = stepper;
            }
            if let Some(markdown) = params.markdown {
                opts.markdown = markdown;
            } else if next_type != ColType::Text {
                opts.markdown = false;
            }
            let setting_non_null_default_val = params
                .default_value
                .as_ref()
                .is_some_and(|v| !v.is_null());
            let setting_non_empty_formula = params
                .default_formula
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty());

            if let Some(raw_default) = params.default_value {
                let parsed = crate::params::parse_default_value_json(
                    &params.column,
                    next_type,
                    &opts,
                    &raw_default,
                )?;
                opts.default_value = parsed;
                if opts.default_value.is_some() && !setting_non_empty_formula {
                    opts.default_formula = None;
                }
            }
            if let Some(raw_formula) = params.default_formula {
                let trimmed = raw_formula.trim().to_string();
                if trimmed.is_empty() {
                    opts.default_formula = None;
                } else {
                    opts.default_formula = Some(trimmed);
                    if !setting_non_null_default_val {
                        opts.default_value = None;
                    }
                }
            } else if col_type.is_some()
                && let Some(expr) = opts.default_formula.as_deref()
                && self
                    .core
                    .formula()
                    .validate_default_formula(&params.column, next_type, &opts, expr)
                    .is_err()
            {
                opts.default_formula = None;
            }
            if let Some(raw_trigger) = params.trigger_formula {
                let trimmed = raw_trigger.trim().to_string();
                if trimmed.is_empty() {
                    opts.trigger_formula = None;
                    if params.trigger_watch_columns.is_none() {
                        opts.trigger_watch_columns.clear();
                    }
                    if params.trigger_on_create.is_none() {
                        opts.trigger_on_create = false;
                    }
                } else {
                    opts.trigger_formula = Some(trimmed);
                }
            }
            if let Some(watch_cols) = params.trigger_watch_columns {
                opts.trigger_watch_columns = watch_cols;
            }
            if let Some(on_create) = params.trigger_on_create {
                opts.trigger_on_create = on_create;
            }
            if col_type.is_some() && !teabloom_core::supports_trigger_formula(next_type) {
                opts.trigger_formula = None;
                opts.trigger_watch_columns.clear();
                opts.trigger_on_create = false;
            }
            Some(opts)
        } else {
            None
        };

        let patch = ColumnUpdatePatch {
            display_name: params.display_name,
            col_type,
            options: merged_options,
            width_px: params.width_px,
        };
        let col = self
            .core
            .update_column(&params.table, &params.column, &patch)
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

    // -----------------------------------------------------------------------
    // Saved Views
    // -----------------------------------------------------------------------

    #[tool(
        name = "list_views",
        description = "List all saved views (TreeGrid / Grid / Kanban / Gantt) for a table including their filter_query, structured filters, group_by, default sort, hidden_columns, column_order, and locked status."
    )]
    async fn list_views(
        &self,
        Parameters(params): Parameters<ListViewsParams>,
    ) -> Result<CallToolResult, McpError> {
        let views = self
            .core
            .list_views(&params.table)
            .await
            .map_err(map_core_error)?;
        json_ok(&json!({
            "table": params.table,
            "views": views,
        }))
    }

    #[tool(
        name = "create_view",
        description = "Create a new saved view (`tree_grid`, `grid`, `kanban`, or `gantt`) on a table with optional filter_query, structured filters, filter_formula, group_by, default sort, hidden_columns, column_order, locked, kanban, and gantt settings."
    )]
    async fn create_view(
        &self,
        Parameters(params): Parameters<CreateViewParams>,
    ) -> Result<CallToolResult, McpError> {
        let view_type = match params.view_type.as_deref() {
            Some(vt) => parse_view_type(vt)?,
            None => ViewType::TreeGrid,
        };
        let mut config = match params.config {
            Some(c) => c.into_view_config()?,
            None => ViewConfig::default(),
        };
        if view_type == ViewType::Kanban {
            let schema = self
                .core
                .describe_table(&params.table)
                .await
                .map_err(map_core_error)?;
            validate_or_default_kanban_config(&schema, &mut config).map_err(map_core_error)?;
        } else if view_type == ViewType::Gantt {
            let schema = self
                .core
                .describe_table(&params.table)
                .await
                .map_err(map_core_error)?;
            validate_or_default_gantt_config(&schema, &mut config).map_err(map_core_error)?;
        }
        let view = self
            .core
            .create_view(&params.table, &params.name, view_type, &config)
            .await
            .map_err(map_core_error)?;
        json_ok(&view)
    }

    #[tool(
        name = "update_view",
        description = "Partially update a saved view's name, view_type (`tree_grid` | `grid` | `kanban` | `gantt`), or configuration (filter_query, structured filters, filter_formula, group_by, sort, hidden_columns, column_order, locked, kanban, gantt) while preserving untouched namespaces. Locked views reject updates unless `config.locked` is set to `false`."
    )]
    async fn update_view(
        &self,
        Parameters(params): Parameters<UpdateViewParams>,
    ) -> Result<CallToolResult, McpError> {
        let view_type = params
            .view_type
            .as_deref()
            .map(parse_view_type)
            .transpose()?;
        let existing = self
            .core
            .get_view(params.view_id)
            .await
            .map_err(map_core_error)?;
        let effective_type = view_type.unwrap_or(existing.view_type);
        let config_updated = params.config.is_some();
        let mut merged_config = existing.config.clone();
        if let Some(patch) = params.config {
            patch.apply_to(&mut merged_config)?;
        }
        if existing.config.locked && merged_config.locked {
            let name_changed = params
                .name
                .as_deref()
                .is_some_and(|n| n.trim() != existing.name);
            let type_changed = view_type.is_some_and(|vt| vt != existing.view_type);
            let config_changed = merged_config != existing.config;
            if name_changed || type_changed || config_changed {
                return Err(McpError::invalid_params(
                    format!(
                        "View '{}' is locked; unlock it (set config.locked=false) before modifying its settings.",
                        existing.name
                    ),
                    None,
                ));
            }
        }
        let needs_kanban_validation = effective_type == ViewType::Kanban
            && (view_type == Some(ViewType::Kanban) || config_updated);
        let needs_gantt_validation = effective_type == ViewType::Gantt
            && (view_type == Some(ViewType::Gantt) || config_updated);
        if (needs_kanban_validation || needs_gantt_validation)
            && let Some(table_summary) = self
                .core
                .list_tables()
                .await
                .map_err(map_core_error)?
                .into_iter()
                .find(|t| t.id == existing.table_id)
        {
            let schema = self
                .core
                .describe_table(&table_summary.name)
                .await
                .map_err(map_core_error)?;
            if needs_kanban_validation {
                validate_or_default_kanban_config(&schema, &mut merged_config)
                    .map_err(map_core_error)?;
            }
            if needs_gantt_validation {
                validate_or_default_gantt_config(&schema, &mut merged_config)
                    .map_err(map_core_error)?;
            }
        }
        let next_config =
            if config_updated || matches!(view_type, Some(ViewType::Kanban | ViewType::Gantt)) {
                Some(&merged_config)
            } else {
                None
            };
        let view = self
            .core
            .update_view(
                params.view_id,
                params.name.as_deref(),
                view_type,
                next_config,
            )
            .await
            .map_err(map_core_error)?;
        json_ok(&view)
    }

    #[tool(
        name = "delete_view",
        description = "Delete a saved view by ID. Refuses to delete the last remaining view on a table."
    )]
    async fn delete_view(
        &self,
        Parameters(params): Parameters<DeleteViewParams>,
    ) -> Result<CallToolResult, McpError> {
        self.core
            .delete_view(params.view_id)
            .await
            .map_err(map_core_error)?;
        json_ok(&json!({
            "deleted_view_id": params.view_id,
        }))
    }

    // -----------------------------------------------------------------------
    // Queries & Tree Retrieval
    // -----------------------------------------------------------------------

    #[tool(
        name = "query_rows",
        description = "Query rows from a table with structured filters (eq/ne/contains/starts_with/gt/gte/lt/lte/in/not_in/is_null), sibling sort, column projection, omit_nulls, optional saved view_id reuse, pagination, and QuickJS formula evaluation."
    )]
    async fn query_rows(
        &self,
        Parameters(params): Parameters<QueryRowsParams>,
    ) -> Result<CallToolResult, McpError> {
        let sort = params.sort.map(SortParam::into_sort_spec).transpose()?;
        let sorts = params
            .sorts
            .map(crate::params::parse_sort_params)
            .transpose()?;
        let options = QueryRowsOptions {
            filters: params.filters,
            sort,
            sorts,
            limit: params.limit.unwrap_or(100),
            offset: params.offset.unwrap_or(0),
            include_formulas: params.include_formulas,
            columns: params.columns,
            omit_nulls: params.omit_nulls,
            view_id: params.view_id,
        };
        let result = self
            .core
            .query_rows_with_options(&params.table, &options)
            .await
            .map_err(map_core_error)?;
        json_ok(&result)
    }

    #[tool(
        name = "get_tree",
        description = "Fetch a hierarchical subtree via PostgreSQL recursive CTE with optional column projection, omit_nulls, max_depth, and bottom-up QuickJS tree rollup formulas."
    )]
    async fn get_tree(
        &self,
        Parameters(params): Parameters<GetTreeParams>,
    ) -> Result<CallToolResult, McpError> {
        let options = GetTreeOptions {
            root_id: params.root_id,
            max_depth: params.max_depth,
            include_formulas: params.include_formulas,
            columns: params.columns,
            omit_nulls: params.omit_nulls,
        };
        let roots = self
            .core
            .get_tree_with_options(&params.table, &options)
            .await
            .map_err(map_core_error)?;
        json_ok(&json!({
            "table": params.table,
            "root_id": params.root_id,
            "roots": roots,
        }))
    }

    // -----------------------------------------------------------------------
    // Row Mutations & Transactional Batch
    // -----------------------------------------------------------------------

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
            .create_row_json_detailed(
                &params.table,
                &params.values,
                params.parent_id,
                params.sort_order,
            )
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
            .update_row_json_detailed(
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
                let payload = json!({
                    "conflict": true,
                    "row_id": row_id,
                    "expected_row_version": expected_version,
                    "current_row": current_row,
                });
                let text = serde_json::to_string(&payload).unwrap_or_default();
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
        let policy = parse_child_policy(&params.child_policy)?;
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
            .adjust_numeric_with_clock_detailed(
                &params.table,
                params.id,
                &params.column,
                params.delta,
                params.min_value,
                params.max_value,
                None,
            )
            .await
            .map_err(map_core_error)?;
        json_ok(&row)
    }

    #[tool(
        name = "batch_write_rows",
        description = "Atomically execute 1..=200 ordered row operations (`create`, `update`, `delete`, `move_node`, `adjust_numeric`) in one PostgreSQL transaction sharing a single audit batch_id. Supports forward-only `client_ref` / `parent_ref` linking to insert multi-level trees in one call."
    )]
    async fn batch_write_rows(
        &self,
        Parameters(params): Parameters<BatchWriteRowsParams>,
    ) -> Result<CallToolResult, McpError> {
        let mut ops = Vec::with_capacity(params.ops.len());
        for op in params.ops {
            ops.push(op.into_core()?);
        }
        let result = self
            .core
            .batch_write_rows(&params.table, &ops, None)
            .await
            .map_err(map_core_error)?;
        json_ok(&result)
    }

    // -----------------------------------------------------------------------
    // Read-Only Row Change Audit History
    // -----------------------------------------------------------------------

    #[tool(
        name = "list_row_history",
        description = "Read-only audit history of row changes (actor_source: desktop/mcp/rollback/external, op, changed_fields, before_data, after_data, batch_id). Pass `row_id` for a single row or omit `row_id` for recent table-wide activity."
    )]
    async fn list_row_history(
        &self,
        Parameters(params): Parameters<ListRowHistoryParams>,
    ) -> Result<CallToolResult, McpError> {
        let limit = params.limit.unwrap_or(50);
        let offset = params.offset.unwrap_or(0);
        let entries = match params.row_id {
            Some(rid) => self
                .core
                .list_row_history(&params.table, rid, limit, offset)
                .await
                .map_err(map_core_error)?,
            None => {
                let actor = params
                    .actor_source
                    .as_deref()
                    .map(parse_actor_source)
                    .transpose()?;
                self.core
                    .list_table_recent_audit(&params.table, actor, limit, offset)
                    .await
                    .map_err(map_core_error)?
            }
        };
        json_ok(&json!({
            "table": params.table,
            "row_id": params.row_id,
            "entries": entries,
        }))
    }
}

fn validate_or_default_kanban_config(
    schema: &TableSchema,
    config: &mut ViewConfig,
) -> std::result::Result<(), CoreError> {
    let available = available_kanban_group_columns(schema);
    let kb = config
        .kanban
        .get_or_insert_with(KanbanViewConfig::default);
    let configured = kb.group_by_column.trim().to_string();
    if configured.is_empty() {
        let Some(first) = available.first() else {
            return Err(CoreError::InvalidValue {
                column: "kanban.group_by_column".to_string(),
                expected: "a single_select column on the table".to_string(),
                detail: format!(
                    "table `{}` has no single_select column for a kanban view",
                    schema.name
                ),
            });
        };
        kb.group_by_column = first.name.clone();
        return Ok(());
    }
    let valid = available.iter().any(|c| c.name == configured);
    if !valid {
        return Err(CoreError::InvalidValue {
            column: "kanban.group_by_column".to_string(),
            expected: "an existing non-formula single_select column".to_string(),
            detail: format!(
                "column `{configured}` on table `{}` is missing or not a single_select column",
                schema.name
            ),
        });
    }
    kb.group_by_column = configured;
    Ok(())
}

fn validate_or_default_gantt_config(
    schema: &TableSchema,
    config: &mut ViewConfig,
) -> std::result::Result<(), CoreError> {
    let available_dates = available_gantt_date_columns(schema);
    let available_colors = available_gantt_color_columns(schema);
    let gt = config.gantt.get_or_insert_with(GanttViewConfig::default);

    let configured_start = gt.start_date_col.trim().to_string();
    if configured_start.is_empty() {
        let Some(first) = available_dates.first() else {
            return Err(CoreError::InvalidValue {
                column: "gantt.start_date_col".to_string(),
                expected: "a date column on the table".to_string(),
                detail: format!(
                    "table `{}` has no date column for a gantt view",
                    schema.name
                ),
            });
        };
        gt.start_date_col = first.name.clone();
        if gt.end_date_col.is_none()
            && let Some(second) = available_dates.get(1)
        {
            gt.end_date_col = Some(second.name.clone());
        }
    } else {
        if !available_dates.iter().any(|c| c.name == configured_start) {
            return Err(CoreError::InvalidValue {
                column: "gantt.start_date_col".to_string(),
                expected: "an existing non-formula date column".to_string(),
                detail: format!(
                    "column `{configured_start}` on table `{}` is missing or not a date column",
                    schema.name
                ),
            });
        }
        gt.start_date_col = configured_start;
    }

    if let Some(ref end_name) = gt.end_date_col.clone() {
        let trimmed = end_name.trim();
        if trimmed.is_empty() {
            gt.end_date_col = None;
        } else if !available_dates.iter().any(|c| c.name == trimmed) {
            return Err(CoreError::InvalidValue {
                column: "gantt.end_date_col".to_string(),
                expected: "an existing non-formula date column".to_string(),
                detail: format!(
                    "column `{trimmed}` on table `{}` is missing or not a date column",
                    schema.name
                ),
            });
        } else {
            gt.end_date_col = Some(trimmed.to_string());
        }
    }

    if let Some(ref color_name) = gt.color_by_column.clone() {
        let trimmed = color_name.trim();
        if trimmed.is_empty() {
            gt.color_by_column = None;
        } else if !available_colors.iter().any(|c| c.name == trimmed) {
            return Err(CoreError::InvalidValue {
                column: "gantt.color_by_column".to_string(),
                expected: "an existing non-formula single_select column".to_string(),
                detail: format!(
                    "column `{trimmed}` on table `{}` is missing or not a single_select column",
                    schema.name
                ),
            });
        } else {
            gt.color_by_column = Some(trimmed.to_string());
        }
    }

    Ok(())
}

fn build_server_info() -> ServerConfig {
    ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
        .with_server_info(Implementation::new(
            "teabloom-mcp",
            teabloom_core::current_app_version(),
        ))
        .with_instructions(
            "Teabloom PostgreSQL TreeGrid & QuickJS formula workspace.\n\
             - Always call list_tables / describe_table first to inspect schemas, choices, reference columns, and formulas.\n\
             - Save tokens on large tables by passing `columns` and `omit_nulls: true` (or reusing a saved `view_id`) on query_rows / get_tree.\n\
             - Structured filters support exact `eq`/`ne`, `contains`, `starts_with`, `gt`/`gte`/`lt`/`lte` (numbers & YYYY-MM-DD dates), `in`, `not_in`, and `is_null`.\n\
             - Use `batch_write_rows` (with `client_ref` / `parent_ref`) for multi-row imports or multi-level trees so writes commit atomically under one audit `batch_id`.\n\
             - All formulas (virtual formula columns, `default_formula`, and `trigger_formula`) run on the single unified QuickJS `FormulaEngine` with shared built-ins: sum, count, avg, min, max, round, floor, ceil, abs, clamp, concat, upper, lower, trim, today, now, addDays, dateAdd, startOfWeek, endOfWeek, startOfMonth, endOfMonth, startOfYear, endOfYear, year, month, day, weekday, daysBetween, formatDate.\n\
             - Virtual formula columns receive `(row, children, parent, ref, descendants)` (`descendants` is a read-only preorder array of all subtree descendants with `_depth` and `_is_leaf`); `default_formula` has no row context; `trigger_formula` receives read-only `(row, old, value)`.\n\
             - All mutations are audited in `teabloom_meta.row_audit_log` (inspect via `list_row_history`; rollbacks are performed only in the desktop UI).",
        )
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for TeabloomMcpServer {
    fn get_info(&self) -> ServerConfig {
        build_server_info()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_info_version_matches_current_app_version() {
        let info = build_server_info();
        assert_eq!(info.server_info.name, "teabloom-mcp");
        assert_eq!(
            info.server_info.version,
            teabloom_core::current_app_version()
        );
    }

    #[test]
    fn tool_router_registers_all_twenty_two_tools_without_rollback() {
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
            "update_table_meta",
            "add_column",
            "update_column",
            "drop_column",
            "drop_table",
            "upsert_formula_column",
            "list_views",
            "create_view",
            "update_view",
            "delete_view",
            "query_rows",
            "get_tree",
            "create_row",
            "update_row",
            "delete_row",
            "move_node",
            "adjust_numeric",
            "batch_write_rows",
            "list_row_history",
        ];
        expected.sort();

        assert_eq!(names, expected);
        assert!(!names.iter().any(|n| n.contains("rollback")));
    }

    #[test]
    fn query_rows_params_defaults_omit_nulls_false_and_parses_projection() {
        let p: QueryRowsParams = serde_json::from_value(json!({
            "table": "todos",
            "columns": ["title", "status"],
            "view_id": 7
        }))
        .unwrap();
        assert_eq!(p.table, "todos");
        assert!(p.include_formulas);
        assert!(!p.omit_nulls);
        assert_eq!(
            p.columns,
            Some(vec!["title".to_string(), "status".to_string()])
        );
        assert_eq!(p.view_id, Some(7));
    }

    #[test]
    fn mcp_view_config_partial_merge_preserves_parallel_namespaces() {
        use crate::params::McpViewConfigParam;

        let mut existing: ViewConfig = serde_json::from_value(json!({
            "filter_query": "tea",
            "show_row_numbers": false,
            "filters": {
                "combinator": "and",
                "rules": [{"column": "priority", "op": "eq", "value": "High"}]
            },
            "group_by": {"column": "status"},
            "kanban": {
                "group_by_column": "status",
                "card_columns": ["priority"],
                "hide_empty_lanes": false
            },
            "future_view": {"zoom": "week"}
        }))
        .unwrap();

        let patch: McpViewConfigParam = serde_json::from_value(json!({
            "kanban": {
                "hide_empty_lanes": true
            }
        }))
        .unwrap();
        patch.apply_to(&mut existing).unwrap();

        assert_eq!(existing.filter_query, "tea");
        assert!(!existing.show_row_numbers);
        assert_eq!(
            existing.kanban,
            Some(KanbanViewConfig {
                group_by_column: "status".to_string(),
                card_columns: vec!["priority".to_string()],
                hide_empty_lanes: true,
            })
        );
        assert!(existing.filters.is_some());
        assert_eq!(
            existing.group_by.as_ref().map(|g| g.column.as_str()),
            Some("status")
        );
        assert!(existing.extra.contains_key("future_view"));
    }

    #[test]
    fn mcp_kanban_config_validation_auto_defaults_and_rejects_invalid_column() {
        let snap = teabloom_core::build_sample_todos_snapshot();
        let mut cfg = ViewConfig::default();
        validate_or_default_kanban_config(&snap.schema, &mut cfg).unwrap();
        assert_eq!(
            cfg.kanban.as_ref().map(|k| k.group_by_column.as_str()),
            Some("status")
        );

        let mut bad_cfg = ViewConfig {
            kanban: Some(KanbanViewConfig {
                group_by_column: "title".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(validate_or_default_kanban_config(&snap.schema, &mut bad_cfg).is_err());
    }

    #[test]
    fn batch_write_params_deserialize_all_op_variants() {
        let p: BatchWriteRowsParams = serde_json::from_value(json!({
            "table": "todos",
            "ops": [
                {"op": "create", "client_ref": "root", "values": {"title": "Epic"}},
                {"op": "create", "client_ref": "child", "parent_ref": "root", "values": {"title": "Task"}},
                {"op": "update", "client_ref": "child", "patch": {"status": "Doing"}},
                {"op": "adjust_numeric", "client_ref": "child", "column": "est_hours", "delta": 2.0, "min_value": 0.0},
                {"op": "move_node", "client_ref": "child", "new_parent_id": null},
                {"op": "delete", "id": 99, "child_policy": "reparent"}
            ]
        }))
        .unwrap();
        assert_eq!(p.ops.len(), 6);
        for op in p.ops {
            assert!(op.into_core().is_ok());
        }
    }

    #[test]
    fn mcp_view_config_param_parses_structured_filters_and_group_by() {
        use crate::params::McpViewConfigParam;
        let param: McpViewConfigParam = serde_json::from_value(json!({
            "filter_query": "sprint",
            "filters": {
                "combinator": "or",
                "rules": [
                    { "column": "status", "op": "eq", "value": "Doing" },
                    { "column": "est_hours", "op": "between", "value": 1, "value_end": 8 }
                ]
            },
            "group_by": {
                "column": "status",
                "aggregations": {
                    "est_hours": "sum",
                    "title": "count_non_empty"
                }
            }
        }))
        .unwrap();
        let cfg = param.into_view_config().unwrap();
        let fg = cfg.filters.expect("filters should be present");
        assert_eq!(fg.combinator, teabloom_core::FilterCombinator::Or);
        assert_eq!(fg.rules.len(), 2);
        let gb = cfg.group_by.expect("group_by should be present");
        assert_eq!(gb.column, "status");
        assert_eq!(
            gb.aggregations.get("est_hours"),
            Some(&teabloom_core::GroupAggOp::Sum)
        );
        assert_eq!(
            gb.aggregations.get("title"),
            Some(&teabloom_core::GroupAggOp::CountNonEmpty)
        );

        let bad_op: McpViewConfigParam = serde_json::from_value(json!({
            "filters": { "rules": [{ "column": "status", "op": "regex", "value": ".*" }] }
        }))
        .unwrap();
        assert!(bad_op.into_view_config().is_err());

        let bad_agg: McpViewConfigParam = serde_json::from_value(json!({
            "group_by": { "column": "status", "aggregations": { "est_hours": "median" } }
        }))
        .unwrap();
        assert!(bad_agg.into_view_config().is_err());
    }

    #[test]
    fn mcp_gantt_config_partial_merge_and_validation() {
        use crate::params::McpViewConfigParam;

        let mut existing: ViewConfig = serde_json::from_value(json!({
            "filter_query": "milestone",
            "kanban": { "group_by_column": "status" },
            "gantt": {
                "start_date_col": "due_date",
                "color_by_column": "status",
                "scale": "week"
            },
            "future_ext": { "v": 1 }
        }))
        .unwrap();

        let patch: McpViewConfigParam = serde_json::from_value(json!({
            "gantt": {
                "scale": "month",
                "color_by_column": ""
            }
        }))
        .unwrap();
        patch.apply_to(&mut existing).unwrap();

        assert_eq!(existing.filter_query, "milestone");
        assert!(existing.kanban.is_some());
        assert!(existing.extra.contains_key("future_ext"));
        let gt = existing.gantt.as_ref().unwrap();
        assert_eq!(gt.start_date_col, "due_date");
        assert_eq!(gt.color_by_column, None);
        assert_eq!(gt.scale, teabloom_core::GanttScale::Month);

        let snap = teabloom_core::build_sample_todos_snapshot();
        let mut auto_cfg = ViewConfig::default();
        validate_or_default_gantt_config(&snap.schema, &mut auto_cfg).unwrap();
        assert_eq!(
            auto_cfg.gantt.as_ref().map(|g| g.start_date_col.as_str()),
            Some("due_date")
        );

        let mut bad_start = ViewConfig {
            gantt: Some(GanttViewConfig {
                start_date_col: "title".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(validate_or_default_gantt_config(&snap.schema, &mut bad_start).is_err());

        let mut bad_color = ViewConfig {
            gantt: Some(GanttViewConfig {
                start_date_col: "due_date".to_string(),
                color_by_column: "title".to_string().into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(validate_or_default_gantt_config(&snap.schema, &mut bad_color).is_err());
    }

    #[test]
    fn mcp_view_config_freeze_and_column_widths_merge_clamp_and_validate() {
        use crate::params::McpViewConfigParam;

        let mut cfg: ViewConfig = serde_json::from_value(json!({
            "filter_query": "tea",
            "freeze_first_column": true,
            "column_widths": { "title": 240.0, "status": 130.0 },
            "future_view": { "zoom": "week" }
        }))
        .unwrap();

        // Partial update merges column_widths, clamps bounds, and preserves untouched keys + extra.
        let patch: McpViewConfigParam = serde_json::from_value(json!({
            "freeze_first_column": false,
            "column_widths": { "title": 30.0, "notes": 1500.0 }
        }))
        .unwrap();
        patch.apply_to(&mut cfg).unwrap();

        assert!(!cfg.freeze_first_column);
        assert_eq!(cfg.filter_query, "tea");
        assert_eq!(
            cfg.column_widths.get("title"),
            Some(&teabloom_core::MIN_COLUMN_WIDTH_PX)
        );
        assert_eq!(cfg.column_widths.get("status"), Some(&130.0));
        assert_eq!(
            cfg.column_widths.get("notes"),
            Some(&teabloom_core::MAX_COLUMN_WIDTH_PX)
        );
        assert!(cfg.extra.contains_key("future_view"));

        // clear_column_widths resets all widths while preserving freeze_first_column and extra.
        let clear_patch: McpViewConfigParam = serde_json::from_value(json!({
            "clear_column_widths": true
        }))
        .unwrap();
        clear_patch.apply_to(&mut cfg).unwrap();
        assert!(cfg.column_widths.is_empty());
        assert!(!cfg.freeze_first_column);
        assert!(cfg.extra.contains_key("future_view"));

        // Invalid widths and synthetic column keys are rejected.
        let bad_width: McpViewConfigParam = serde_json::from_value(json!({
            "column_widths": { "title": 0.0 }
        }))
        .unwrap();
        assert!(bad_width.into_view_config().is_err());

        let bad_key: McpViewConfigParam = serde_json::from_value(json!({
            "column_widths": { "__select__": 40.0 }
        }))
        .unwrap();
        assert!(bad_key.into_view_config().is_err());
    }

    #[test]
    fn mcp_view_config_multi_sort_compat_clear_and_validation() {
        use crate::params::{McpViewConfigParam, SortParam, parse_sort_params};

        // 1. Legacy single `sort` sets both `sort` and `sorts`, preserving `extra`.
        let mut cfg: ViewConfig = serde_json::from_value(json!({
            "filter_query": "ops",
            "future_ns": { "v": 1 }
        }))
        .unwrap();
        let legacy_patch: McpViewConfigParam = serde_json::from_value(json!({
            "sort": { "column": "status", "direction": "asc" }
        }))
        .unwrap();
        legacy_patch.apply_to(&mut cfg).unwrap();
        assert_eq!(cfg.sorts.len(), 1);
        assert_eq!(cfg.sorts[0].column_name, "status");
        assert_eq!(cfg.sort.as_ref(), cfg.sorts.first());
        assert!(cfg.extra.contains_key("future_ns"));

        // 2. `sorts` overwrites with multi-level order and dual-writes `sort`.
        let multi_patch: McpViewConfigParam = serde_json::from_value(json!({
            "sorts": [
                { "column": "priority", "direction": "desc" },
                { "column": "due_date", "direction": "asc" }
            ]
        }))
        .unwrap();
        multi_patch.apply_to(&mut cfg).unwrap();
        assert_eq!(cfg.sorts.len(), 2);
        assert_eq!(cfg.sorts[0].column_name, "priority");
        assert_eq!(cfg.sorts[1].column_name, "due_date");
        assert_eq!(
            cfg.sort.as_ref().map(|s| s.column_name.as_str()),
            Some("priority")
        );
        assert_eq!(cfg.filter_query, "ops");
        assert!(cfg.extra.contains_key("future_ns"));

        // 3. `sorts: []` clears all sorts.
        let empty_sorts_patch: McpViewConfigParam = serde_json::from_value(json!({
            "sorts": []
        }))
        .unwrap();
        empty_sorts_patch.apply_to(&mut cfg).unwrap();
        assert!(cfg.sorts.is_empty());
        assert!(cfg.sort.is_none());

        // 4. `clear_sort: true` clears all sorts.
        cfg.set_sorts(vec![teabloom_core::SortSpec {
            column_name: "title".into(),
            direction: teabloom_core::SortDirection::Ascending,
        }]);
        let clear_patch: McpViewConfigParam = serde_json::from_value(json!({
            "clear_sort": true
        }))
        .unwrap();
        clear_patch.apply_to(&mut cfg).unwrap();
        assert!(cfg.sorts.is_empty());
        assert!(cfg.sort.is_none());

        // 5. Rejects > 8 sort rules and invalid direction.
        let too_many: Vec<SortParam> = (0..9)
            .map(|i| SortParam {
                column: format!("c{i}"),
                direction: Some("asc".into()),
            })
            .collect();
        assert!(parse_sort_params(too_many).is_err());

        let bad_dir = vec![SortParam {
            column: "title".into(),
            direction: Some("sideways".into()),
        }];
        assert!(parse_sort_params(bad_dir).is_err());
    }

    #[test]
    fn mcp_view_config_locked_patch_and_preserve() {
        use crate::params::McpViewConfigParam;

        let mut cfg = teabloom_core::ViewConfig::default();
        assert!(!cfg.locked);

        let lock_patch: McpViewConfigParam = serde_json::from_value(json!({
            "locked": true
        }))
        .unwrap();
        lock_patch.apply_to(&mut cfg).unwrap();
        assert!(cfg.locked);

        // Omitting `locked` preserves existing lock state.
        let keep_patch: McpViewConfigParam = serde_json::from_value(json!({
            "filter_query": "alpha"
        }))
        .unwrap();
        keep_patch.apply_to(&mut cfg).unwrap();
        assert!(cfg.locked);
        assert_eq!(cfg.filter_query, "alpha");

        // Passing `locked: false` unlocks.
        let unlock_patch: McpViewConfigParam = serde_json::from_value(json!({
            "locked": false
        }))
        .unwrap();
        unlock_patch.apply_to(&mut cfg).unwrap();
        assert!(!cfg.locked);
    }

    #[tokio::test]
    async fn mcp_view_lock_end_to_end_lifecycle() {
        use teabloom_core::{CoreService, FormulaEngine, InMemoryStore};

        let store = InMemoryStore::with_sample_tables();
        let core = std::sync::Arc::new(CoreService::from_store(store, FormulaEngine::new()));
        let server = TeabloomMcpServer::new(core);

        // Create locked view via MCP.
        let create_params: crate::params::CreateViewParams = serde_json::from_value(json!({
            "table": "todos",
            "name": "Locked MCP View",
            "view_type": "grid",
            "config": { "locked": true, "filter_query": "v1" }
        }))
        .unwrap();
        let created_res = server
            .create_view(Parameters(create_params))
            .await
            .expect("create_view");
        let created_json: serde_json::Value =
            serde_json::from_str(created_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        let view_id = created_json["id"].as_i64().unwrap();
        assert_eq!(created_json["config"]["locked"], json!(true));

        // `list_views` exposes `locked`.
        let list_params: crate::params::ListViewsParams =
            serde_json::from_value(json!({ "table": "todos" })).unwrap();
        let list_res = server
            .list_views(Parameters(list_params))
            .await
            .expect("list_views");
        let list_json: serde_json::Value =
            serde_json::from_str(list_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        let listed = list_json["views"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == json!(view_id))
            .expect("created view in list");
        assert_eq!(listed["config"]["locked"], json!(true));

        // `delete_view` on locked view fails.
        let del_params: crate::params::DeleteViewParams =
            serde_json::from_value(json!({ "view_id": view_id })).unwrap();
        assert!(server.delete_view(Parameters(del_params)).await.is_err());

        // `update_view` without `locked: false` fails.
        let bad_update: crate::params::UpdateViewParams = serde_json::from_value(json!({
            "view_id": view_id,
            "name": "Should Fail"
        }))
        .unwrap();
        assert!(server.update_view(Parameters(bad_update)).await.is_err());

        // `update_view` with `locked: false` unlocks and updates in one call.
        let unlock_update: crate::params::UpdateViewParams = serde_json::from_value(json!({
            "view_id": view_id,
            "name": "Unlocked MCP View",
            "config": { "locked": false, "filter_query": "v2" }
        }))
        .unwrap();
        let updated_res = server
            .update_view(Parameters(unlock_update))
            .await
            .expect("unlock update_view");
        let updated_json: serde_json::Value =
            serde_json::from_str(updated_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(updated_json["name"], json!("Unlocked MCP View"));
        assert_eq!(updated_json["config"]["locked"], json!(false));
        assert_eq!(updated_json["config"]["filter_query"], json!("v2"));

        // `delete_view` now succeeds.
        let del_params2: crate::params::DeleteViewParams =
            serde_json::from_value(json!({ "view_id": view_id })).unwrap();
        server
            .delete_view(Parameters(del_params2))
            .await
            .expect("delete unlocked view");
    }

    #[tokio::test]
    async fn mcp_create_and_update_view_passthrough_filter_formula() {
        use teabloom_core::{CoreService, FormulaEngine, InMemoryStore};

        let store = InMemoryStore::with_sample_tables();
        let core = std::sync::Arc::new(CoreService::from_store(store, FormulaEngine::new()));
        let server = TeabloomMcpServer::new(core);

        // 1. create_view with filter_formula
        let create_params: crate::params::CreateViewParams = serde_json::from_value(json!({
            "table": "todos",
            "name": "This Month Active",
            "view_type": "tree_grid",
            "config": {
                "filter_formula": "isSame(row.due_date, today(), 'month')"
            }
        }))
        .unwrap();
        let created = server
            .create_view(Parameters(create_params))
            .await
            .expect("create_view with filter_formula");
        let created_json: serde_json::Value =
            serde_json::from_str(created.content[0].as_text().unwrap().text.as_str()).unwrap();
        let view_id = created_json["id"].as_i64().unwrap();
        assert_eq!(
            created_json["config"]["filter_formula"],
            json!("isSame(row.due_date, today(), 'month')")
        );

        // 2. list_views reads filter_formula back
        let list_params: crate::params::ListViewsParams =
            serde_json::from_value(json!({ "table": "todos" })).unwrap();
        let listed = server
            .list_views(Parameters(list_params))
            .await
            .expect("list_views");
        let list_json: serde_json::Value =
            serde_json::from_str(listed.content[0].as_text().unwrap().text.as_str()).unwrap();
        let found = list_json["views"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == json!(view_id))
            .expect("view in list");
        assert_eq!(
            found["config"]["filter_formula"],
            json!("isSame(row.due_date, today(), 'month')")
        );

        // 3. update_view modifies filter_formula
        let update_params: crate::params::UpdateViewParams = serde_json::from_value(json!({
            "view_id": view_id,
            "config": {
                "filter_formula": "row.est_hours > 4"
            }
        }))
        .unwrap();
        let updated = server
            .update_view(Parameters(update_params))
            .await
            .expect("update_view filter_formula");
        let updated_json: serde_json::Value =
            serde_json::from_str(updated.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(
            updated_json["config"]["filter_formula"],
            json!("row.est_hours > 4")
        );

        // 4. update_view clears filter_formula with `clear_filter_formula: true`
        let clear_params: crate::params::UpdateViewParams = serde_json::from_value(json!({
            "view_id": view_id,
            "config": {
                "clear_filter_formula": true
            }
        }))
        .unwrap();
        let cleared = server
            .update_view(Parameters(clear_params))
            .await
            .expect("clear filter_formula");
        let cleared_json: serde_json::Value =
            serde_json::from_str(cleared.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert!(cleared_json["config"].get("filter_formula").is_none());
    }

    #[tokio::test]
    async fn mcp_markdown_column_option_end_to_end_lifecycle() {
        use teabloom_core::{CoreService, FormulaEngine, InMemoryStore};

        let store = InMemoryStore::with_sample_tables();
        let core = std::sync::Arc::new(CoreService::from_store(store, FormulaEngine::new()));
        let server = TeabloomMcpServer::new(core);

        // 1. `add_column` with `col_type: "text", markdown: true` succeeds.
        let add_params: crate::params::AddColumnParams = serde_json::from_value(json!({
            "table": "todos",
            "column": {
                "name": "notes_md",
                "display_name": "Notes",
                "col_type": "text",
                "markdown": true
            }
        }))
        .unwrap();
        let add_res = server
            .add_column(Parameters(add_params))
            .await
            .expect("add markdown text column");
        let add_json: serde_json::Value =
            serde_json::from_str(add_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(add_json["options"]["markdown"], json!(true));

        // 2. `describe_table` exposes `options.markdown: true` and omits it on non-markdown columns.
        let desc_params: crate::params::DescribeTableParams =
            serde_json::from_value(json!({ "table": "todos" })).unwrap();
        let desc_res = server
            .describe_table(Parameters(desc_params))
            .await
            .expect("describe_table");
        let desc_json: serde_json::Value =
            serde_json::from_str(desc_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        let cols = desc_json["columns"].as_array().unwrap();
        let notes_col = cols.iter().find(|c| c["name"] == "notes_md").unwrap();
        assert_eq!(notes_col["options"]["markdown"], json!(true));
        let title_col = cols.iter().find(|c| c["name"] == "title").unwrap();
        assert!(title_col["options"].get("markdown").is_none());

        // 3. `add_column` with `markdown: true` on non-text column fails.
        let bad_add: crate::params::AddColumnParams = serde_json::from_value(json!({
            "table": "todos",
            "column": {
                "name": "bad_int",
                "col_type": "integer",
                "markdown": true
            }
        }))
        .unwrap();
        assert!(server.add_column(Parameters(bad_add)).await.is_err());

        // 4. `update_column` enabling `markdown: true` on a non-text column fails.
        let bad_upd: crate::params::UpdateColumnParams = serde_json::from_value(json!({
            "table": "todos",
            "column": "estimate_hours",
            "markdown": true
        }))
        .unwrap();
        assert!(server.update_column(Parameters(bad_upd)).await.is_err());

        // 5. `update_column` toggling `markdown` on a `text` column succeeds.
        let enable_title: crate::params::UpdateColumnParams = serde_json::from_value(json!({
            "table": "todos",
            "column": "title",
            "markdown": true
        }))
        .unwrap();
        let upd_res = server
            .update_column(Parameters(enable_title))
            .await
            .expect("enable markdown on title");
        let upd_json: serde_json::Value =
            serde_json::from_str(upd_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(upd_json["options"]["markdown"], json!(true));

        // 6. `update_column` converting `text` (markdown:true) -> `single_select` with `choices`
        // (and without `markdown: true`) auto-clears `markdown` and succeeds.
        let convert_with_opts: crate::params::UpdateColumnParams = serde_json::from_value(json!({
            "table": "todos",
            "column": "notes_md",
            "col_type": "single_select",
            "choices": [{ "value": "Draft" }, { "value": "Published" }]
        }))
        .unwrap();
        let conv_res = server
            .update_column(Parameters(convert_with_opts))
            .await
            .expect("convert markdown text to single_select");
        let conv_json: serde_json::Value =
            serde_json::from_str(conv_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(conv_json["col_type"], json!("single_select"));
        assert!(conv_json["options"].get("markdown").is_none());

        // 7. `update_column` converting `text` -> `url` while explicitly passing `markdown: true` fails.
        let bad_convert: crate::params::UpdateColumnParams = serde_json::from_value(json!({
            "table": "todos",
            "column": "title",
            "col_type": "url",
            "markdown": true
        }))
        .unwrap();
        assert!(server.update_column(Parameters(bad_convert)).await.is_err());

        // 8. `update_column` converting `text` (markdown:true) -> `url` (no options) auto-clears `markdown`.
        let clean_convert: crate::params::UpdateColumnParams = serde_json::from_value(json!({
            "table": "todos",
            "column": "title",
            "col_type": "url"
        }))
        .unwrap();
        let clean_res = server
            .update_column(Parameters(clean_convert))
            .await
            .expect("convert title to url");
        let clean_json: serde_json::Value =
            serde_json::from_str(clean_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(clean_json["col_type"], json!("url"));
        assert!(clean_json["options"].get("markdown").is_none());
    }

    #[tokio::test]
    async fn mcp_default_formula_and_default_value_lifecycle() {
        use teabloom_core::{CoreService, FormulaClock, FormulaEngine, InMemoryStore};

        let store = InMemoryStore::new();
        let core = std::sync::Arc::new(CoreService::from_store(store, FormulaEngine::new()));
        let server = TeabloomMcpServer::new(core);

        // 1. create_table with default_formula on date column and default_value on text column
        let create_params: crate::params::CreateTableParams = serde_json::from_value(json!({
            "name": "daily_logs",
            "display_name": "Daily Logs",
            "columns": [
                { "name": "title", "col_type": "text", "default_value": "Untitled" },
                { "name": "log_date", "col_type": "date", "default_formula": "today()" }
            ]
        }))
        .unwrap();
        let created = server
            .create_table(Parameters(create_params))
            .await
            .expect("create_table with default_formula");
        let created_json: serde_json::Value =
            serde_json::from_str(created.content[0].as_text().unwrap().text.as_str()).unwrap();
        let log_date_col = created_json["columns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "log_date")
            .unwrap();
        assert_eq!(log_date_col["options"]["default_formula"], json!("today()"));

        // 2. create_row omitting log_date & title fills both defaults; explicit null respects Null
        let expected_today = FormulaClock::now().local_date_string();
        let r1: crate::params::CreateRowParams = serde_json::from_value(json!({
            "table": "daily_logs",
            "values": {}
        }))
        .unwrap();
        let r1_res = server
            .create_row(Parameters(r1))
            .await
            .expect("create_row auto defaults");
        let r1_json: serde_json::Value =
            serde_json::from_str(r1_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(
            r1_json["values"]["title"],
            json!({ "kind": "text", "value": "Untitled" })
        );
        assert_eq!(
            r1_json["values"]["log_date"],
            json!({ "kind": "date", "value": expected_today })
        );

        let r2: crate::params::CreateRowParams = serde_json::from_value(json!({
            "table": "daily_logs",
            "values": { "title": "Manual", "log_date": null }
        }))
        .unwrap();
        let r2_res = server
            .create_row(Parameters(r2))
            .await
            .expect("create_row explicit null");
        let r2_json: serde_json::Value =
            serde_json::from_str(r2_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        let r2_date = &r2_json["values"]["log_date"];
        assert!(
            r2_date.is_null() || r2_date == &json!({ "kind": "null" }),
            "expected null date, got {r2_date}"
        );

        // 3. add_column rejects invalid formula (row context, non-standard today() + 7) and disallowed column types
        let bad_formula: crate::params::AddColumnParams = serde_json::from_value(json!({
            "table": "daily_logs",
            "column": {
                "name": "bad_col",
                "col_type": "date",
                "default_formula": "row.title"
            }
        }))
        .unwrap();
        assert!(server.add_column(Parameters(bad_formula)).await.is_err());

        let bad_overload: crate::params::AddColumnParams = serde_json::from_value(json!({
            "table": "daily_logs",
            "column": {
                "name": "bad_overload",
                "col_type": "date",
                "default_formula": "today() + 7"
            }
        }))
        .unwrap();
        assert!(server.add_column(Parameters(bad_overload)).await.is_err());

        let good_js_date: crate::params::AddColumnParams = serde_json::from_value(json!({
            "table": "daily_logs",
            "column": {
                "name": "next_week",
                "col_type": "date",
                "default_formula": "addDays(today(), 7)"
            }
        }))
        .unwrap();
        server
            .add_column(Parameters(good_js_date))
            .await
            .expect("add_column with addDays(today(), 7)");

        let bad_type: crate::params::AddColumnParams = serde_json::from_value(json!({
            "table": "daily_logs",
            "column": {
                "name": "files",
                "col_type": "attachment",
                "default_formula": "'x'"
            }
        }))
        .unwrap();
        assert!(server.add_column(Parameters(bad_type)).await.is_err());

        // 4. update_column setting default_formula on title auto-clears default_value; "" clears default_formula
        let switch_to_formula: crate::params::UpdateColumnParams = serde_json::from_value(json!({
            "table": "daily_logs",
            "column": "title",
            "default_formula": "concat('Log-', formatDate(today()))"
        }))
        .unwrap();
        let sw_res = server
            .update_column(Parameters(switch_to_formula))
            .await
            .expect("switch to default_formula");
        let sw_json: serde_json::Value =
            serde_json::from_str(sw_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(
            sw_json["options"]["default_formula"],
            json!("concat('Log-', formatDate(today()))")
        );
        assert!(sw_json["options"].get("default_value").is_none());

        let clear_formula: crate::params::UpdateColumnParams = serde_json::from_value(json!({
            "table": "daily_logs",
            "column": "title",
            "default_formula": ""
        }))
        .unwrap();
        let clr_res = server
            .update_column(Parameters(clear_formula))
            .await
            .expect("clear default_formula with empty string");
        let clr_json: serde_json::Value =
            serde_json::from_str(clr_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert!(clr_json["options"].get("default_formula").is_none());
    }

    #[tokio::test]
    async fn mcp_trigger_formula_column_and_row_lifecycle() {
        let store = teabloom_core::InMemoryStore::new();
        let core = std::sync::Arc::new(CoreService::from_store(
            store,
            teabloom_core::FormulaEngine::new(),
        ));
        let server = TeabloomMcpServer::new(core);

        let create_tbl: crate::params::CreateTableParams = serde_json::from_value(json!({
            "name": "mcp_tasks",
            "display_name": "MCP Tasks",
            "columns": [
                { "name": "title", "col_type": "text" },
                { "name": "status", "col_type": "single_select", "choices": [{ "value": "Todo" }, { "value": "Done" }] }
            ]
        }))
        .unwrap();
        server
            .create_table(Parameters(create_tbl))
            .await
            .expect("create_table");

        // Add finish_date with trigger_formula via MCP add_column
        let add_col: crate::params::AddColumnParams = serde_json::from_value(json!({
            "table": "mcp_tasks",
            "column": {
                "name": "finish_date",
                "col_type": "date",
                "trigger_formula": "row.status === 'Done' ? (value ?? today()) : value",
                "trigger_watch_columns": ["status"],
                "trigger_on_create": true
            }
        }))
        .unwrap();
        let added = server
            .add_column(Parameters(add_col))
            .await
            .expect("add_column with trigger_formula");
        let added_json: serde_json::Value =
            serde_json::from_str(added.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(
            added_json["options"]["trigger_formula"],
            json!("row.status === 'Done' ? (value ?? today()) : value")
        );
        assert_eq!(
            added_json["options"]["trigger_watch_columns"],
            json!(["status"])
        );
        assert_eq!(added_json["options"]["trigger_on_create"], json!(true));

        // Create Todo row, then update status -> Done via MCP update_row -> finish_date auto-filled
        let create_row: crate::params::CreateRowParams = serde_json::from_value(json!({
            "table": "mcp_tasks",
            "values": { "title": "T1", "status": "Todo" }
        }))
        .unwrap();
        let created = server
            .create_row(Parameters(create_row))
            .await
            .expect("create_row");
        let created_json: serde_json::Value =
            serde_json::from_str(created.content[0].as_text().unwrap().text.as_str()).unwrap();
        let row_id = created_json["id"].as_i64().unwrap();
        assert!(created_json["values"].get("finish_date").is_none_or(|v| v.is_null()));

        let update_row: crate::params::UpdateRowParams = serde_json::from_value(json!({
            "table": "mcp_tasks",
            "id": row_id,
            "patch": { "status": "Done" }
        }))
        .unwrap();
        let updated = server
            .update_row(Parameters(update_row))
            .await
            .expect("update_row triggers finish_date");
        let updated_json: serde_json::Value =
            serde_json::from_str(updated.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(
            updated_json["values"]["finish_date"],
            json!({
                "kind": "date",
                "value": teabloom_core::FormulaClock::now().local_date_string()
            })
        );

        // Clear trigger_formula via update_column("")
        let clear_trg: crate::params::UpdateColumnParams = serde_json::from_value(json!({
            "table": "mcp_tasks",
            "column": "finish_date",
            "trigger_formula": ""
        }))
        .unwrap();
        let cleared = server
            .update_column(Parameters(clear_trg))
            .await
            .expect("clear trigger_formula");
        let cleared_json: serde_json::Value =
            serde_json::from_str(cleared.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert!(cleared_json["options"].get("trigger_formula").is_none());
    }

    #[tokio::test]
    async fn mcp_write_responses_include_trigger_warnings_and_audit_log() {
        let store = teabloom_core::InMemoryStore::new();
        let core = Arc::new(CoreService::from_store(
            store,
            teabloom_core::FormulaEngine::new(),
        ));
        let server = TeabloomMcpServer::new(core);

        let create_tbl: crate::params::CreateTableParams = serde_json::from_value(json!({
            "name": "mcp_warn_tasks",
            "display_name": "MCP Warn Tasks",
            "tree_enabled": false,
            "columns": [
                { "name": "status", "display_name": "Status", "col_type": "text" },
                {
                    "name": "bad_date",
                    "display_name": "Bad Date",
                    "col_type": "date",
                    "trigger_formula": "row.status === 'Done' ? 'bad-date' : undefined",
                    "trigger_watch_columns": ["status"],
                    "trigger_on_create": true
                }
            ]
        }))
        .unwrap();
        server
            .create_table(Parameters(create_tbl))
            .await
            .expect("create_table");

        // create_row returns trigger_warnings on eval failure
        let create_row: crate::params::CreateRowParams = serde_json::from_value(json!({
            "table": "mcp_warn_tasks",
            "values": { "status": "Done" }
        }))
        .unwrap();
        let created = server
            .create_row(Parameters(create_row))
            .await
            .expect("create_row");
        let created_json: serde_json::Value =
            serde_json::from_str(created.content[0].as_text().unwrap().text.as_str()).unwrap();
        let row_id = created_json["id"].as_i64().unwrap();
        assert_eq!(created_json["trigger_warnings"][0]["kind"], json!("eval_failed"));
        assert_eq!(created_json["trigger_warnings"][0]["column"], json!("bad_date"));

        // batch_write_rows also returns trigger_warnings
        let batch_params: crate::params::BatchWriteRowsParams = serde_json::from_value(json!({
            "table": "mcp_warn_tasks",
            "ops": [
                { "op": "create", "values": { "status": "Done" } }
            ]
        }))
        .unwrap();
        let batch_res = server
            .batch_write_rows(Parameters(batch_params))
            .await
            .expect("batch_write_rows");
        let batch_json: serde_json::Value =
            serde_json::from_str(batch_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(batch_json["trigger_warnings"][0]["kind"], json!("eval_failed"));

        // list_row_history contains persisted trigger_warning audit record
        let hist_params: crate::params::ListRowHistoryParams = serde_json::from_value(json!({
            "table": "mcp_warn_tasks",
            "row_id": row_id
        }))
        .unwrap();
        let hist = server
            .list_row_history(Parameters(hist_params))
            .await
            .expect("list_row_history");
        let hist_json: serde_json::Value =
            serde_json::from_str(hist.content[0].as_text().unwrap().text.as_str()).unwrap();
        let entries = hist_json["entries"].as_array().unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e["op"] == json!(teabloom_core::AUDIT_OP_TRIGGER_WARNING))
        );
    }
}
