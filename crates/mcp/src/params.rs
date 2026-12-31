use std::collections::BTreeMap;

use rmcp::ErrorData as McpError;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value};
use teabloom_core::{
    ActorSource, BatchRowOp, CellValue, ChildDeletePolicy, ColType, ColumnOptions, ColumnSchema,
    FilterCombinator, FilterGroup, FilterOp, FilterRule, GanttScale, GanttViewConfig, GroupAggOp,
    GroupByConfig, KanbanViewConfig, NewColumnDef, RowId, SelectOption, SortDirection, SortSpec,
    ViewConfig, ViewType, clamp_column_width,
};

use crate::server::map_core_error;

fn default_true() -> bool {
    true
}

/// Deserialize a present JSON field (including explicit `null`) as `Some(Value)` while
/// `#[serde(default)]` leaves omitted fields as `None`.
pub(crate) fn deserialize_explicit_json<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

pub(crate) fn parse_default_value_json(
    column_name: &str,
    col_type: ColType,
    options: &ColumnOptions,
    raw: &Value,
) -> Result<Option<CellValue>, McpError> {
    if raw.is_null() {
        return Ok(None);
    }
    let dummy_col = ColumnSchema {
        id: 0,
        table_id: 0,
        name: column_name.to_string(),
        display_name: column_name.to_string(),
        col_type,
        is_formula: col_type == ColType::Formula,
        formula_expr: None,
        formula_version: 1,
        options: options.clone(),
        width_px: 160.0,
        position: 0,
    };
    let parsed = CellValue::from_json_for_column(&dummy_col, raw).map_err(map_core_error)?;
    if parsed.is_null() {
        Ok(None)
    } else {
        Ok(Some(parsed))
    }
}

// ---------------------------------------------------------------------------
// Table & Schema Inspection / DDL Parameters
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct DescribeTableParams {
    /// Registered table name (e.g. `todos`, `inventory`, `suppliers`).
    pub(crate) table: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct McpSelectChoiceParam {
    /// Allowed choice string value.
    pub(crate) value: String,
    /// Optional badge color (`"slate"`, `"blue"`, `"green"`, `"amber"`, `"red"`, `"purple"`).
    #[serde(default)]
    pub(crate) color: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct McpColumnDefParam {
    /// Column identifier (`[a-z][a-z0-9_]*`, non-reserved; `"created_at"` / `"updated_at"` allowed for matching system timestamp columns).
    pub(crate) name: String,
    /// Human-readable column title (defaults to `name` if omitted).
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    /// Column type: `"text"`, `"url"`, `"number"`, `"integer"`, `"boolean"`, `"date"`, `"created_at"`, `"updated_at"`, `"single_select"`, `"multi_select"`, `"attachment"`, `"reference"`, or `"formula"`.
    pub(crate) col_type: String,
    /// Formula JS expression (only when `col_type` is `"formula"`).
    #[serde(default)]
    pub(crate) formula_expr: Option<String>,
    /// Allowed choices for `"single_select"` or `"multi_select"` columns.
    #[serde(default)]
    pub(crate) choices: Vec<McpSelectChoiceParam>,
    /// Target table name for `"reference"` columns.
    #[serde(default)]
    pub(crate) ref_table: Option<String>,
    /// Optional display column in the referenced table.
    #[serde(default)]
    pub(crate) ref_display_col: Option<String>,
    /// Optional display unit suffix (e.g. `"%"`, `"¥"`).
    #[serde(default)]
    pub(crate) unit: Option<String>,
    /// Show inline `- / +` atomic stepper buttons on numeric/integer cells.
    #[serde(default)]
    pub(crate) stepper: bool,
    /// Render and edit `text` column cells as WYSIWYG Markdown (only allowed when `col_type` is `"text"`).
    #[serde(default)]
    pub(crate) markdown: bool,
    /// Optional static default cell value for newly created rows (mutually exclusive with `default_formula`).
    #[serde(default)]
    pub(crate) default_value: Option<Value>,
    /// Optional dynamic default-value formula evaluated once on row creation (e.g. `"today()"`, `"addDays(today(), 7)"`, `"endOfMonth()"`). Mutually exclusive with `default_value`.
    #[serde(default)]
    pub(crate) default_formula: Option<String>,
    /// Optional QuickJS trigger formula evaluated when watched columns change (or on create). Uses read-only `row`, `old`, `value`, and `today()`/`now()`/`addDays()` helpers.
    #[serde(default)]
    pub(crate) trigger_formula: Option<String>,
    /// Physical column names whose changes fire `trigger_formula` (cannot include self or virtual columns).
    #[serde(default)]
    pub(crate) trigger_watch_columns: Vec<String>,
    /// Whether `trigger_formula` also runs on row creation (default `false`).
    #[serde(default)]
    pub(crate) trigger_on_create: bool,
    /// Optional initial column width in pixels (defaults to 160).
    #[serde(default)]
    pub(crate) width_px: Option<f32>,
}

impl McpColumnDefParam {
    pub(crate) fn into_new_column_def(self) -> Result<NewColumnDef, McpError> {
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
            .map(|c| SelectOption::new(c.value, c.color.as_deref()))
            .collect();
        let mut options = ColumnOptions {
            choices,
            ref_table: self.ref_table,
            ref_display_col: self.ref_display_col,
            unit: self.unit,
            stepper: self.stepper,
            markdown: self.markdown,
            trigger_watch_columns: self.trigger_watch_columns,
            trigger_on_create: self.trigger_on_create,
            ..Default::default()
        };
        if let Some(raw_default) = &self.default_value {
            options.default_value =
                parse_default_value_json(&self.name, col_type, &options, raw_default)?;
        }
        if let Some(raw_formula) = self.default_formula.as_deref() {
            let trimmed = raw_formula.trim();
            if !trimmed.is_empty() {
                options.default_formula = Some(trimmed.to_string());
            }
        }
        if let Some(raw_trigger) = self.trigger_formula.as_deref() {
            let trimmed = raw_trigger.trim();
            if !trimmed.is_empty() {
                options.trigger_formula = Some(trimmed.to_string());
            }
        }
        teabloom_core::validate_column_options(&self.name, col_type, &options)
            .map_err(map_core_error)?;
        Ok(NewColumnDef {
            name: self.name,
            display_name,
            col_type,
            is_formula,
            formula_expr: self.formula_expr,
            options,
            width_px: self.width_px.unwrap_or(160.0),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CreateTableParams {
    /// Physical table identifier (`[a-z][a-z0-9_]*`).
    pub(crate) name: String,
    /// Human-readable display title (defaults to `name` if omitted).
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    /// Enable parent-child TreeGrid hierarchy (default true).
    #[serde(default = "default_true")]
    pub(crate) tree_enabled: bool,
    /// Optional primary display column name (defaults to first column).
    #[serde(default)]
    pub(crate) primary_column_name: Option<String>,
    /// Initial column definitions (at least one column required).
    pub(crate) columns: Vec<McpColumnDefParam>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct AddColumnParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Column definition to add (physical column, `"url"`, or read-only virtual `"created_at"`/`"updated_at"`; for formulas, use `upsert_formula_column`).
    pub(crate) column: McpColumnDefParam,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct UpdateColumnParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Existing column name to update.
    pub(crate) column: String,
    /// Optional new human-readable column title.
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    /// Optional new column type (for physical columns; performs safe PostgreSQL ALTER TYPE).
    #[serde(default)]
    pub(crate) col_type: Option<String>,
    /// Optional replacement choices list for `single_select` / `multi_select` columns.
    #[serde(default)]
    pub(crate) choices: Option<Vec<McpSelectChoiceParam>>,
    /// Optional target table name for `reference` columns.
    #[serde(default)]
    pub(crate) ref_table: Option<String>,
    /// Optional display column in the referenced table.
    #[serde(default)]
    pub(crate) ref_display_col: Option<String>,
    /// Optional display unit suffix (pass empty string `""` to clear).
    #[serde(default)]
    pub(crate) unit: Option<String>,
    /// Optional toggle for inline `- / +` stepper buttons on numeric/integer cells.
    #[serde(default)]
    pub(crate) stepper: Option<bool>,
    /// Optional toggle for WYSIWYG Markdown rendering/editing (only allowed on `text` columns).
    #[serde(default)]
    pub(crate) markdown: Option<bool>,
    /// Optional static default cell value (pass `null` to clear; setting a non-null value clears `default_formula`).
    #[serde(default, deserialize_with = "deserialize_explicit_json")]
    pub(crate) default_value: Option<Value>,
    /// Optional dynamic default-value formula (pass empty string `""` to clear; setting a non-empty formula clears `default_value`).
    #[serde(default)]
    pub(crate) default_formula: Option<String>,
    /// Optional QuickJS trigger formula (pass empty string `""` to clear).
    #[serde(default)]
    pub(crate) trigger_formula: Option<String>,
    /// Optional replacement list of physical column names watched by `trigger_formula`.
    #[serde(default)]
    pub(crate) trigger_watch_columns: Option<Vec<String>>,
    /// Optional toggle for whether `trigger_formula` also runs on row creation.
    #[serde(default)]
    pub(crate) trigger_on_create: Option<bool>,
    /// Optional column width in pixels.
    #[serde(default)]
    pub(crate) width_px: Option<f32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct UpdateTableMetaParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Optional new human-readable display name.
    #[serde(default)]
    pub(crate) display_name: Option<String>,
    /// Optional toggle for TreeGrid parent-child hierarchy display.
    #[serde(default)]
    pub(crate) tree_enabled: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct DropColumnParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Physical or formula column name to drop (cannot drop the last remaining column).
    pub(crate) column: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct DropTableParams {
    /// Registered table name to permanently delete.
    pub(crate) table: String,
    /// Safety guard: must be explicitly `true` to confirm irreversible table deletion.
    pub(crate) confirm: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct UpsertFormulaColumnParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Formula column identifier (`[a-z][a-z0-9_]*`).
    pub(crate) name: String,
    /// Human-readable column title.
    pub(crate) display_name: String,
    /// JavaScript expression evaluated in QuickJS with `row`, `children`, `parent`, and `ref(col)`.
    pub(crate) formula_expr: String,
    /// Optional display unit suffix (e.g. `"%"`, `"¥"`).
    #[serde(default)]
    pub(crate) unit: Option<String>,
}

// ---------------------------------------------------------------------------
// Query & Tree Parameters
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SortParam {
    /// Column name to sort by (physical or formula column).
    pub(crate) column: String,
    /// Sort direction: `"asc"` (default) or `"desc"`.
    #[serde(default)]
    pub(crate) direction: Option<String>,
}

impl SortParam {
    pub(crate) fn into_sort_spec(self) -> Result<SortSpec, McpError> {
        let col = self.column.trim();
        if col.is_empty() {
            return Err(McpError::invalid_params(
                "sort column name must not be empty",
                None,
            ));
        }
        let direction = match self
            .direction
            .as_deref()
            .unwrap_or("asc")
            .to_lowercase()
            .as_str()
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
        Ok(SortSpec {
            column_name: col.to_string(),
            direction,
        })
    }
}

pub(crate) fn parse_sort_params(params: Vec<SortParam>) -> Result<Vec<SortSpec>, McpError> {
    if params.len() > teabloom_core::MAX_SORT_SPECS {
        return Err(McpError::invalid_params(
            format!(
                "at most {} sort rules are allowed (got {})",
                teabloom_core::MAX_SORT_SPECS,
                params.len()
            ),
            None,
        ));
    }
    let mut specs = Vec::with_capacity(params.len());
    for p in params {
        specs.push(p.into_sort_spec()?);
    }
    Ok(teabloom_core::normalize_sort_specs(specs))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct QueryRowsParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Optional structured filters keyed by column name (or `id` / `parent_id`).
    /// Supports exact values, plain string case-insensitive substring match, or operator objects:
    /// `eq`, `ne`, `contains`, `starts_with`, `gt`, `gte`, `lt`, `lte` (numeric & YYYY-MM-DD dates),
    /// `in`, `not_in`, `is_null`. Unknown column names return an error.
    #[serde(default)]
    pub(crate) filters: Option<Map<String, Value>>,
    /// Optional sibling sort specification (overrides `view_id` sort when both are set).
    #[serde(default)]
    pub(crate) sort: Option<SortParam>,
    /// Optional multi-column sort specifications in priority order (up to 8 rules;
    /// takes precedence over `sort` and `view_id` when non-empty).
    #[serde(default)]
    pub(crate) sorts: Option<Vec<SortParam>>,
    /// Maximum rows to return (default 100, capped at 500).
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    /// Pagination offset (default 0).
    #[serde(default)]
    pub(crate) offset: Option<usize>,
    /// Include QuickJS computed formula columns (default true; skipped automatically when `columns` excludes all formulas).
    #[serde(default = "default_true")]
    pub(crate) include_formulas: bool,
    /// Optional column whitelist to return in `row.values` (saves tokens and skips QuickJS if no formula column is requested).
    #[serde(default)]
    pub(crate) columns: Option<Vec<String>>,
    /// When true, omit null keys from each row's `values` map (default false for backwards compatibility).
    #[serde(default)]
    pub(crate) omit_nulls: bool,
    /// Optional saved view ID on this table; reuses its `filter_query`, default `sort`, and `hidden_columns`.
    #[serde(default)]
    pub(crate) view_id: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct GetTreeParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Optional root row ID; omit to return all top-level trees.
    #[serde(default)]
    pub(crate) root_id: Option<RowId>,
    /// Optional maximum depth relative to the requested root(s) (0 = roots only).
    #[serde(default)]
    pub(crate) max_depth: Option<u32>,
    /// Include bottom-up QuickJS tree rollup formula columns (default true).
    #[serde(default = "default_true")]
    pub(crate) include_formulas: bool,
    /// Optional column whitelist to return in each node's `values` map.
    #[serde(default)]
    pub(crate) columns: Option<Vec<String>>,
    /// When true, omit null keys from each node's `values` map (default false).
    #[serde(default)]
    pub(crate) omit_nulls: bool,
}

// ---------------------------------------------------------------------------
// Row Mutation & Batch Parameters
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CreateRowParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Column name -> JSON value map (formula columns are rejected).
    pub(crate) values: Map<String, Value>,
    /// Optional parent row ID for tree nesting.
    #[serde(default)]
    pub(crate) parent_id: Option<RowId>,
    /// Optional explicit sibling sort order.
    #[serde(default)]
    pub(crate) sort_order: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct UpdateRowParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Row ID to update.
    pub(crate) id: RowId,
    /// Partial column name -> JSON value patch.
    pub(crate) patch: Map<String, Value>,
    /// Optional optimistic locking version; if mismatched, returns conflict details with the latest row.
    #[serde(default)]
    pub(crate) expected_row_version: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct DeleteRowParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Row ID to delete.
    pub(crate) id: RowId,
    /// Explicit policy for child rows: `"reject"` | `"reparent"` | `"cascade"`.
    pub(crate) child_policy: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct MoveNodeParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Row ID to move.
    pub(crate) id: RowId,
    /// New parent row ID (`null` / omitted moves the node to top-level).
    #[serde(default)]
    pub(crate) new_parent_id: Option<RowId>,
    /// Optional explicit sibling sort order at the destination.
    #[serde(default)]
    pub(crate) new_sort_order: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct AdjustNumericParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Row ID to adjust.
    pub(crate) id: RowId,
    /// Integer or Number column name.
    pub(crate) column: String,
    /// Signed delta to add atomically (`col = col + delta`).
    pub(crate) delta: f64,
    /// Optional lower bound check (e.g. `0` to prevent negative inventory).
    #[serde(default)]
    pub(crate) min_value: Option<f64>,
    /// Optional upper bound check.
    #[serde(default)]
    pub(crate) max_value: Option<f64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum McpBatchRowOpParam {
    /// Insert a new row; optional `client_ref` can be referenced by later `parent_ref` or `client_ref` ops in the same batch.
    Create {
        #[serde(default)]
        client_ref: Option<String>,
        #[serde(default)]
        parent_id: Option<RowId>,
        #[serde(default)]
        parent_ref: Option<String>,
        #[serde(default)]
        sort_order: Option<f64>,
        values: Map<String, Value>,
    },
    /// Partially update an existing row (`id`) or a row created earlier in this batch (`client_ref`).
    Update {
        #[serde(default)]
        id: Option<RowId>,
        #[serde(default)]
        client_ref: Option<String>,
        #[serde(default)]
        expected_row_version: Option<i64>,
        patch: Map<String, Value>,
    },
    /// Delete a row by ID with explicit `child_policy` (`"reject"` | `"reparent"` | `"cascade"`).
    Delete { id: RowId, child_policy: String },
    /// Move a node to a new parent (`new_parent_id` or `new_parent_ref`, or omit both for root).
    MoveNode {
        #[serde(default)]
        id: Option<RowId>,
        #[serde(default)]
        client_ref: Option<String>,
        #[serde(default)]
        new_parent_id: Option<RowId>,
        #[serde(default)]
        new_parent_ref: Option<String>,
        #[serde(default)]
        new_sort_order: Option<f64>,
    },
    /// Atomically adjust a numeric/integer column (`col = col + delta`) with optional bounds.
    AdjustNumeric {
        #[serde(default)]
        id: Option<RowId>,
        #[serde(default)]
        client_ref: Option<String>,
        column: String,
        delta: f64,
        #[serde(default)]
        min_value: Option<f64>,
        #[serde(default)]
        max_value: Option<f64>,
    },
}

impl McpBatchRowOpParam {
    pub(crate) fn into_core(self) -> Result<BatchRowOp, McpError> {
        Ok(match self {
            Self::Create {
                client_ref,
                parent_id,
                parent_ref,
                sort_order,
                values,
            } => BatchRowOp::Create {
                client_ref,
                parent_id,
                parent_ref,
                sort_order,
                values,
            },
            Self::Update {
                id,
                client_ref,
                expected_row_version,
                patch,
            } => BatchRowOp::Update {
                id,
                client_ref,
                expected_row_version,
                patch,
            },
            Self::Delete { id, child_policy } => BatchRowOp::Delete {
                id,
                child_policy: parse_child_policy(&child_policy)?,
            },
            Self::MoveNode {
                id,
                client_ref,
                new_parent_id,
                new_parent_ref,
                new_sort_order,
            } => BatchRowOp::MoveNode {
                id,
                client_ref,
                new_parent_id,
                new_parent_ref,
                new_sort_order,
            },
            Self::AdjustNumeric {
                id,
                client_ref,
                column,
                delta,
                min_value,
                max_value,
            } => BatchRowOp::AdjustNumeric {
                id,
                client_ref,
                column,
                delta,
                min_value,
                max_value,
            },
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct BatchWriteRowsParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Ordered list of 1..=200 row mutations executed atomically in one PostgreSQL transaction sharing one `batch_id`.
    pub(crate) ops: Vec<McpBatchRowOpParam>,
}

// ---------------------------------------------------------------------------
// Saved View Parameters
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct McpKanbanViewConfigParam {
    /// Physical name of the `single_select` column used to generate Kanban lanes.
    #[serde(default)]
    pub(crate) group_by_column: Option<String>,
    /// Additional physical or formula column names rendered on each card (empty = default 3 columns).
    #[serde(default)]
    pub(crate) card_columns: Option<Vec<String>>,
    /// When true, hide lanes with zero matching cards (including Ungrouped).
    #[serde(default)]
    pub(crate) hide_empty_lanes: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct McpGanttViewConfigParam {
    /// Physical name of the `date` column used as task start date (or single date).
    #[serde(default)]
    pub(crate) start_date_col: Option<String>,
    /// Optional physical name of the `date` column used as task end date (pass empty string `""` to clear to single-date mode).
    #[serde(default)]
    pub(crate) end_date_col: Option<String>,
    /// Optional physical name of a `single_select` column used to color task bars (pass empty string `""` to clear).
    #[serde(default)]
    pub(crate) color_by_column: Option<String>,
    /// Timeline zoom scale: `"day"`, `"week"` (default), or `"month"`.
    #[serde(default)]
    pub(crate) scale: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct McpFilterRuleParam {
    /// Physical column name to filter on.
    pub(crate) column: String,
    /// Operator: `eq`, `ne`, `contains`, `gt`, `gte`, `lt`, `lte`, `between`, `is_true`, `is_false`, `is_empty`, `is_not_empty`.
    pub(crate) op: String,
    /// Optional primary comparison value (string, number, or reference RowId).
    #[serde(default)]
    pub(crate) value: Option<Value>,
    /// Optional upper bound for `between` operator (inclusive).
    #[serde(default)]
    pub(crate) value_end: Option<Value>,
}

impl McpFilterRuleParam {
    fn into_filter_rule(self) -> Result<FilterRule, McpError> {
        let op = match self.op.as_str() {
            "eq" => FilterOp::Eq,
            "ne" => FilterOp::Ne,
            "contains" => FilterOp::Contains,
            "gt" => FilterOp::Gt,
            "gte" => FilterOp::Gte,
            "lt" => FilterOp::Lt,
            "lte" => FilterOp::Lte,
            "between" => FilterOp::Between,
            "is_true" => FilterOp::IsTrue,
            "is_false" => FilterOp::IsFalse,
            "is_empty" => FilterOp::IsEmpty,
            "is_not_empty" => FilterOp::IsNotEmpty,
            other => {
                return Err(McpError::invalid_params(
                    format!(
                        "invalid filter op `{other}`; expected eq|ne|contains|gt|gte|lt|lte|between|is_true|is_false|is_empty|is_not_empty"
                    ),
                    None,
                ));
            }
        };
        Ok(FilterRule {
            column: self.column,
            op,
            value: self.value,
            value_end: self.value_end,
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct McpFilterGroupParam {
    /// Top-level combinator: `"and"` (default) or `"or"`.
    #[serde(default)]
    pub(crate) combinator: Option<String>,
    /// Structured field filter rules.
    #[serde(default)]
    pub(crate) rules: Vec<McpFilterRuleParam>,
}

impl McpFilterGroupParam {
    fn into_filter_group(self) -> Result<FilterGroup, McpError> {
        let combinator = match self.combinator.as_deref().unwrap_or("and") {
            "and" => FilterCombinator::And,
            "or" => FilterCombinator::Or,
            other => {
                return Err(McpError::invalid_params(
                    format!("invalid filter combinator `{other}`; expected `and` or `or`"),
                    None,
                ));
            }
        };
        let rules = self
            .rules
            .into_iter()
            .map(McpFilterRuleParam::into_filter_rule)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(FilterGroup { combinator, rules })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct McpGroupByConfigParam {
    /// Physical name of the `single_select` column to group rows by.
    pub(crate) column: String,
    /// Optional per-column subtotal aggregations (`none` | `count_non_empty` | `sum` | `avg`).
    #[serde(default)]
    pub(crate) aggregations: BTreeMap<String, String>,
}

impl McpGroupByConfigParam {
    fn into_group_by_config(self) -> Result<GroupByConfig, McpError> {
        let mut aggregations = BTreeMap::new();
        for (col, op_str) in self.aggregations {
            let op = match op_str.as_str() {
                "none" => GroupAggOp::None,
                "count_non_empty" => GroupAggOp::CountNonEmpty,
                "sum" => GroupAggOp::Sum,
                "avg" => GroupAggOp::Avg,
                other => {
                    return Err(McpError::invalid_params(
                        format!(
                            "invalid group aggregation `{other}` for column `{col}`; expected none|count_non_empty|sum|avg"
                        ),
                        None,
                    ));
                }
            };
            if op != GroupAggOp::None {
                aggregations.insert(col, op);
            }
        }
        Ok(GroupByConfig {
            column: self.column,
            aggregations,
        })
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub(crate) struct McpViewConfigParam {
    /// Optional search / filter query string applied to the view.
    #[serde(default)]
    pub(crate) filter_query: Option<String>,
    /// Optional default sort column and direction (single-column legacy field).
    #[serde(default)]
    pub(crate) sort: Option<SortParam>,
    /// Optional multi-column sort specifications in priority order (up to 8 rules;
    /// passing `[]` clears all sorts).
    #[serde(default)]
    pub(crate) sorts: Option<Vec<SortParam>>,
    /// Set to `true` to clear an existing saved sort on `update_view`.
    #[serde(default)]
    pub(crate) clear_sort: Option<bool>,
    /// Optional list of hidden column names.
    #[serde(default)]
    pub(crate) hidden_columns: Option<Vec<String>>,
    /// Optional custom column display order.
    #[serde(default)]
    pub(crate) column_order: Option<Vec<String>>,
    /// Optional toggle for showing row numbers (`#` gutter column).
    #[serde(default)]
    pub(crate) show_row_numbers: Option<bool>,
    /// Optional toggle for freezing the left gutter and primary column when scrolling horizontally.
    #[serde(default)]
    pub(crate) freeze_first_column: Option<bool>,
    /// Optional per-column logical pixel width overrides (`column_name -> px`, clamped to `[64, 960]`).
    #[serde(default)]
    pub(crate) column_widths: Option<BTreeMap<String, f32>>,
    /// Set to `true` to clear all saved column width overrides on `update_view`.
    #[serde(default)]
    pub(crate) clear_column_widths: Option<bool>,
    /// Optional Kanban view configuration (`group_by_column`, `card_columns`, `hide_empty_lanes`).
    #[serde(default)]
    pub(crate) kanban: Option<McpKanbanViewConfigParam>,
    /// Optional Gantt view configuration (`start_date_col`, `end_date_col`, `color_by_column`, `scale`).
    #[serde(default)]
    pub(crate) gantt: Option<McpGanttViewConfigParam>,
    /// Optional structured field filter group persisted with the view.
    #[serde(default)]
    pub(crate) filters: Option<McpFilterGroupParam>,
    /// Set to `true` to clear existing structured filters on `update_view`.
    #[serde(default)]
    pub(crate) clear_filters: Option<bool>,
    /// Optional JavaScript filter formula expression evaluated per row via QuickJS
    /// (e.g. `isSame(row.start_date, today(), 'month')`). Passing an empty string clears it.
    #[serde(default)]
    pub(crate) filter_formula: Option<String>,
    /// Set to `true` to clear an existing saved `filter_formula` on `update_view`.
    #[serde(default)]
    pub(crate) clear_filter_formula: Option<bool>,
    /// Optional single-select Group By & subtotal aggregation configuration.
    #[serde(default)]
    pub(crate) group_by: Option<McpGroupByConfigParam>,
    /// Set to `true` to clear existing Group By configuration on `update_view`.
    #[serde(default)]
    pub(crate) clear_group_by: Option<bool>,
    /// Optional view lock toggle: when `true`, view settings cannot be modified and the view cannot be deleted until unlocked (`locked: false`).
    #[serde(default)]
    pub(crate) locked: Option<bool>,
}

impl McpViewConfigParam {
    pub(crate) fn apply_to(self, base: &mut ViewConfig) -> Result<(), McpError> {
        if let Some(q) = self.filter_query {
            base.filter_query = q;
        }
        if self.clear_sort == Some(true) {
            base.set_sorts(Vec::new());
        }
        if let Some(sorts_param) = self.sorts {
            base.set_sorts(parse_sort_params(sorts_param)?);
        } else if let Some(sort_param) = self.sort {
            base.set_sorts(vec![sort_param.into_sort_spec()?]);
        }
        if let Some(hidden) = self.hidden_columns {
            base.hidden_columns = hidden;
        }
        if let Some(order) = self.column_order {
            base.column_order = order;
        }
        if let Some(show) = self.show_row_numbers {
            base.show_row_numbers = show;
        }
        if let Some(freeze) = self.freeze_first_column {
            base.freeze_first_column = freeze;
        }
        if self.clear_column_widths == Some(true) {
            base.column_widths.clear();
        }
        if let Some(widths) = self.column_widths {
            for (raw_col, raw_w) in widths {
                let col = raw_col.trim();
                if col.is_empty() || col.starts_with("__") {
                    return Err(McpError::invalid_params(
                        format!(
                            "invalid column_widths key `{raw_col}`; expected a physical column name"
                        ),
                        None,
                    ));
                }
                let Some(clamped) = clamp_column_width(raw_w) else {
                    return Err(McpError::invalid_params(
                        format!(
                            "invalid column width `{raw_w}` for column `{col}`; expected a finite positive number"
                        ),
                        None,
                    ));
                };
                base.column_widths.insert(col.to_string(), clamped);
            }
        }
        if let Some(kb_patch) = self.kanban {
            let kb = base
                .kanban
                .get_or_insert_with(KanbanViewConfig::default);
            if let Some(col) = kb_patch.group_by_column {
                kb.group_by_column = col.trim().to_string();
            }
            if let Some(cols) = kb_patch.card_columns {
                kb.card_columns = cols;
            }
            if let Some(hide) = kb_patch.hide_empty_lanes {
                kb.hide_empty_lanes = hide;
            }
        }
        if let Some(gantt_patch) = self.gantt {
            let gt = base.gantt.get_or_insert_with(GanttViewConfig::default);
            if let Some(col) = gantt_patch.start_date_col {
                gt.start_date_col = col.trim().to_string();
            }
            if let Some(col) = gantt_patch.end_date_col {
                let trimmed = col.trim();
                gt.end_date_col = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            if let Some(col) = gantt_patch.color_by_column {
                let trimmed = col.trim();
                gt.color_by_column = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            if let Some(scale_str) = gantt_patch.scale {
                gt.scale = GanttScale::parse(scale_str.trim()).map_err(map_core_error)?;
            }
        }
        if self.clear_filters == Some(true) {
            base.filters = None;
        }
        if let Some(filters_param) = self.filters {
            base.filters = Some(filters_param.into_filter_group()?);
        }
        if self.clear_filter_formula == Some(true) {
            base.filter_formula = None;
        }
        if let Some(raw_formula) = self.filter_formula {
            let trimmed = raw_formula.trim();
            base.filter_formula = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if self.clear_group_by == Some(true) {
            base.group_by = None;
        }
        if let Some(group_by_param) = self.group_by {
            base.group_by = Some(group_by_param.into_group_by_config()?);
        }
        if let Some(locked) = self.locked {
            base.locked = locked;
        }
        Ok(())
    }

    pub(crate) fn into_view_config(self) -> Result<ViewConfig, McpError> {
        let mut cfg = ViewConfig::default();
        self.apply_to(&mut cfg)?;
        Ok(cfg)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ListViewsParams {
    /// Registered table name.
    pub(crate) table: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CreateViewParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Display name of the new saved view.
    pub(crate) name: String,
    /// View layout type: `"tree_grid"` (default), `"grid"`, `"kanban"`, or `"gantt"`.
    #[serde(default)]
    pub(crate) view_type: Option<String>,
    /// Optional initial view configuration (filter_query, sort, hidden_columns, column_order, kanban, gantt).
    #[serde(default)]
    pub(crate) config: Option<McpViewConfigParam>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct UpdateViewParams {
    /// Saved view ID to update (from `list_views`).
    pub(crate) view_id: i64,
    /// Optional new view name.
    #[serde(default)]
    pub(crate) name: Option<String>,
    /// Optional new view type: `"tree_grid"`, `"grid"`, `"kanban"`, or `"gantt"`.
    #[serde(default)]
    pub(crate) view_type: Option<String>,
    /// Optional partial view configuration patch (merges onto existing config without overwriting untouched namespaces).
    #[serde(default)]
    pub(crate) config: Option<McpViewConfigParam>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct DeleteViewParams {
    /// Saved view ID to delete (cannot delete the last remaining view on a table).
    pub(crate) view_id: i64,
}

// ---------------------------------------------------------------------------
// Audit History Parameters (Read-Only for MCP)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ListRowHistoryParams {
    /// Registered table name.
    pub(crate) table: String,
    /// Optional row ID; omit to list recent audit entries across the entire table.
    #[serde(default)]
    pub(crate) row_id: Option<RowId>,
    /// Optional actor source filter when querying table-wide history: `"desktop"` | `"mcp"` | `"rollback"` | `"external"`.
    #[serde(default)]
    pub(crate) actor_source: Option<String>,
    /// Maximum entries to return (default 50, capped at 200).
    #[serde(default)]
    pub(crate) limit: Option<usize>,
    /// Pagination offset (default 0).
    #[serde(default)]
    pub(crate) offset: Option<usize>,
}

// ---------------------------------------------------------------------------
// Parsing Helpers
// ---------------------------------------------------------------------------

pub(crate) fn parse_child_policy(raw: &str) -> Result<ChildDeletePolicy, McpError> {
    match raw.trim().to_lowercase().as_str() {
        "reject" => Ok(ChildDeletePolicy::Reject),
        "reparent" => Ok(ChildDeletePolicy::Reparent),
        "cascade" => Ok(ChildDeletePolicy::Cascade),
        other => Err(McpError::invalid_params(
            format!("invalid child_policy `{other}`; expected `reject`, `reparent`, or `cascade`"),
            None,
        )),
    }
}

pub(crate) fn parse_view_type(raw: &str) -> Result<ViewType, McpError> {
    ViewType::parse(raw.trim()).map_err(map_core_error)
}

pub(crate) fn parse_actor_source(raw: &str) -> Result<ActorSource, McpError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "desktop" => Ok(ActorSource::Desktop),
        "mcp" => Ok(ActorSource::Mcp),
        "rollback" => Ok(ActorSource::Rollback),
        "external" => Ok(ActorSource::External),
        other => Err(McpError::invalid_params(
            format!(
                "invalid actor_source `{other}`; expected `desktop`, `mcp`, `rollback`, or `external`"
            ),
            None,
        )),
    }
}
