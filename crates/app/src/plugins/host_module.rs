use std::sync::Arc;

use gpui_shell::{HostArguments, HostError, HostModule, HostObject, HostResult, HostValue};
use teabloom_core::{CoreService, RowId};

use crate::runtime::TokioBridge;
use crate::widgets::WidgetHostContext;

const MAX_PLUGIN_QUERY_LIMIT: usize = 500;
const DEFAULT_PLUGIN_QUERY_LIMIT: usize = 100;

/// TypeScript declarations for the read-only `teabloom` host module (Boss Decision 1A).
pub const TEABLOOM_HOST_MODULE_DTS: &str = r#"
export interface TableSummary {
    name: string;
    display_name: string;
    row_count: number;
    enable_tree: boolean;
}

export interface SelectionSnapshot {
    table: string;
    row_id: number | null;
    multi_row_ids: number[];
    row: {
        id: number;
        parent_id: number | null;
        sort_order: number;
        values: Record<string, unknown>;
    } | null;
}

export interface QueryRowsOptions {
    limit?: number;
    offset?: number;
    include_formulas?: boolean;
}

export interface GetTreeOptions {
    root_id?: number;
    max_depth?: number;
    include_formulas?: boolean;
}

export function get_selection(): SelectionSnapshot;
export function list_tables(): Promise<TableSummary[]>;
export function describe_table(table: string): Promise<Record<string, unknown>>;
export function query_rows(table: string, options?: QueryRowsOptions): Promise<Record<string, unknown>>;
export function get_tree(table: string, options?: GetTreeOptions): Promise<unknown[]>;
"#;

/// Build the strictly read-only `teabloom` `HostModule` (1A):
/// - `get_selection()` (sync): active table, selected row ID(s), and current row values from `SelectionChannel`.
/// - `list_tables()` (async via `CoreService`): logical table list.
/// - `describe_table(table)` (async via `CoreService`): logical column definitions & metadata.
/// - `query_rows(table, options?)` (async via `CoreService`): bounded read-only row query.
/// - `get_tree(table, options?)` (async via `CoreService`): read-only tree projection.
///
/// Never exposes physical PostgreSQL schemas (`teabloom_data.*` / `teabloom_meta.*`),
/// database connection strings, credentials, or any write / DDL operations.
pub fn build_teabloom_host_module(host: WidgetHostContext) -> HostModule {
    let host_sel = host.clone();
    let host_list = host.clone();
    let host_desc = host.clone();
    let host_query = host.clone();
    let host_tree = host;

    HostModule::new("teabloom")
        .declarations(TEABLOOM_HOST_MODULE_DTS)
        .function("get_selection", move |_args| {
            read_selection_snapshot(&host_sel)
        })
        .async_function("list_tables", move |_args| {
            let (core, tokio) = resolve_core_and_tokio(&host_list)?;
            Ok(async move {
                let rx = tokio.spawn(async move { core.list_tables().await });
                let tables = rx
                    .await
                    .map_err(|_| HostError::new("CoreService worker channel closed"))?
                    .map_err(|err| HostError::new(format!("list_tables failed: {err}")))?;
                let json = serde_json::to_value(&tables)
                    .map_err(|err| HostError::new(format!("serialization error: {err}")))?;
                Ok(json_to_host_value(json))
            })
        })
        .async_function("describe_table", move |args| {
            let table = args.string(0)?.trim().to_string();
            if table.is_empty() {
                return Err(HostError::new("table name cannot be empty"));
            }
            let (core, tokio) = resolve_core_and_tokio(&host_desc)?;
            Ok(async move {
                let rx = tokio.spawn(async move { core.describe_table(&table).await });
                let schema = rx
                    .await
                    .map_err(|_| HostError::new("CoreService worker channel closed"))?
                    .map_err(|err| HostError::new(format!("describe_table failed: {err}")))?;
                let json = serde_json::to_value(&schema)
                    .map_err(|err| HostError::new(format!("serialization error: {err}")))?;
                Ok(json_to_host_value(json))
            })
        })
        .async_function("query_rows", move |args| {
            let table = args.string(0)?.trim().to_string();
            if table.is_empty() {
                return Err(HostError::new("table name cannot be empty"));
            }
            let (limit, offset, include_formulas) = parse_query_options(args)?;
            let (core, tokio) = resolve_core_and_tokio(&host_query)?;
            Ok(async move {
                let rx = tokio.spawn(async move {
                    core.query_rows(&table, None, None, limit, offset, include_formulas)
                        .await
                });
                let result = rx
                    .await
                    .map_err(|_| HostError::new("CoreService worker channel closed"))?
                    .map_err(|err| HostError::new(format!("query_rows failed: {err}")))?;
                let json = serde_json::to_value(&result)
                    .map_err(|err| HostError::new(format!("serialization error: {err}")))?;
                Ok(json_to_host_value(json))
            })
        })
        .async_function("get_tree", move |args| {
            let table = args.string(0)?.trim().to_string();
            if table.is_empty() {
                return Err(HostError::new("table name cannot be empty"));
            }
            let (root_id, max_depth, include_formulas) = parse_tree_options(args)?;
            let (core, tokio) = resolve_core_and_tokio(&host_tree)?;
            Ok(async move {
                let rx = tokio.spawn(async move {
                    core.get_tree(&table, root_id, max_depth, include_formulas)
                        .await
                });
                let result = rx
                    .await
                    .map_err(|_| HostError::new("CoreService worker channel closed"))?
                    .map_err(|err| HostError::new(format!("get_tree failed: {err}")))?;
                let json = serde_json::to_value(&result)
                    .map_err(|err| HostError::new(format!("serialization error: {err}")))?;
                Ok(json_to_host_value(json))
            })
        })
}

fn resolve_core_and_tokio(
    host: &WidgetHostContext,
) -> Result<(Arc<CoreService>, TokioBridge), HostError> {
    let resolved = gpui_shell::with_current_app(|cx| {
        let ws = host
            .workspace
            .upgrade()
            .ok_or_else(|| HostError::new("Teabloom workspace is no longer available"))?;
        let ws_ref = ws.read(cx);
        let core = ws_ref
            .core_service()
            .ok_or_else(|| HostError::new("Teabloom workspace is currently offline or connecting"))?;
        let tokio = ws_ref.tokio_bridge();
        Ok((core, tokio))
    });
    match resolved {
        Some(res) => res,
        None => Err(HostError::new(
            "teabloom host module called outside active GPUI app scope",
        )),
    }
}

fn read_selection_snapshot(host: &WidgetHostContext) -> HostResult {
    let result = gpui_shell::with_current_app(|cx| {
        let sel = host.selection.read(cx);
        let active_table = sel.active_table().to_string();
        let row_id = sel.active_row_id();
        let mut multi_ids: Vec<RowId> = sel.active_multi_selected().into_iter().collect();
        multi_ids.sort_unstable();

        let row_value = row_id.and_then(|rid| {
            let table_state = host.table_state.read(cx);
            let snapshot = &table_state.delegate().snapshot;
            if snapshot.schema.name != active_table {
                return None;
            }
            let row = snapshot.rows.get(&rid)?;
            let mut values_obj = HostObject::new();
            for col in &snapshot.schema.columns {
                let raw_val = if col.col_type == teabloom_core::ColType::Formula {
                    snapshot
                        .computed
                        .get(&(rid, col.id))
                        .and_then(|v| serde_json::to_value(v).ok())
                        .map(json_to_host_value)
                        .unwrap_or(HostValue::Null)
                } else {
                    row.values
                        .get(&col.name)
                        .and_then(|v| serde_json::to_value(v).ok())
                        .map(json_to_host_value)
                        .unwrap_or(HostValue::Null)
                };
                values_obj = values_obj.field(col.name.clone(), raw_val);
            }
            Some(HostValue::from(
                HostObject::new()
                    .field("id", row.id)
                    .field("parent_id", row.parent_id)
                    .field("sort_order", row.sort_order)
                    .field("values", HostValue::from(values_obj)),
            ))
        });

        let multi_host: Vec<HostValue> = multi_ids.into_iter().map(HostValue::from).collect();
        HostValue::from(
            HostObject::new()
                .field("table", active_table)
                .field("row_id", row_id)
                .field("multi_row_ids", HostValue::Array(multi_host))
                .field("row", row_value),
        )
    });

    result.ok_or_else(|| {
        HostError::new("teabloom.get_selection called outside active GPUI app scope")
    })
}

fn parse_query_options(args: &HostArguments) -> Result<(usize, usize, bool), HostError> {
    let mut limit = DEFAULT_PLUGIN_QUERY_LIMIT;
    let mut offset = 0usize;
    let mut include_formulas = true;

    if let Some(opts) = args.get(1)
        && !opts.is_null()
    {
        if let Some(v) = opts.get("limit").and_then(HostValue::as_number) {
            if !v.is_finite() || v < 1.0 {
                return Err(HostError::new("options.limit must be a positive integer"));
            }
            limit = (v as usize).min(MAX_PLUGIN_QUERY_LIMIT);
        }
        if let Some(v) = opts.get("offset").and_then(HostValue::as_number) {
            if !v.is_finite() || v < 0.0 {
                return Err(HostError::new(
                    "options.offset must be a non-negative integer",
                ));
            }
            offset = v as usize;
        }
        if let Some(v) = opts.get("include_formulas").and_then(HostValue::as_bool) {
            include_formulas = v;
        }
    }
    Ok((limit, offset, include_formulas))
}

fn parse_tree_options(args: &HostArguments) -> Result<(Option<RowId>, Option<u32>, bool), HostError> {
    let mut root_id = None;
    let mut max_depth = None;
    let mut include_formulas = true;

    if let Some(opts) = args.get(1)
        && !opts.is_null()
    {
        if let Some(v) = opts.get("root_id").and_then(HostValue::as_number) {
            if !v.is_finite() {
                return Err(HostError::new("options.root_id must be a finite integer"));
            }
            root_id = Some(v as RowId);
        }
        if let Some(v) = opts.get("max_depth").and_then(HostValue::as_number) {
            if !v.is_finite() || v < 0.0 {
                return Err(HostError::new(
                    "options.max_depth must be a non-negative integer",
                ));
            }
            max_depth = Some(v as u32);
        }
        if let Some(v) = opts.get("include_formulas").and_then(HostValue::as_bool) {
            include_formulas = v;
        }
    }
    Ok((root_id, max_depth, include_formulas))
}

/// Convert any `serde_json::Value` into `gpui_shell::HostValue`.
pub fn json_to_host_value(value: serde_json::Value) -> HostValue {
    match value {
        serde_json::Value::Null => HostValue::Null,
        serde_json::Value::Bool(b) => HostValue::Bool(b),
        serde_json::Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                HostValue::Number(f)
            } else {
                HostValue::Null
            }
        }
        serde_json::Value::String(s) => HostValue::Str(s),
        serde_json::Value::Array(items) => {
            HostValue::Array(items.into_iter().map(json_to_host_value).collect())
        }
        serde_json::Value::Object(map) => HostValue::Object(
            map.into_iter()
                .map(|(k, v)| (k, json_to_host_value(v)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teabloom_host_module_declarations_match_strictly_readonly_exports() {
        let module = HostModule::new("teabloom")
            .declarations(TEABLOOM_HOST_MODULE_DTS)
            .function("get_selection", |_| Ok(HostValue::Null))
            .async_function("list_tables", |_| Ok(async { Ok(HostValue::Null) }))
            .async_function("describe_table", |_| Ok(async { Ok(HostValue::Null) }))
            .async_function("query_rows", |_| Ok(async { Ok(HostValue::Null) }))
            .async_function("get_tree", |_| Ok(async { Ok(HostValue::Null) }));

        module
            .validate()
            .expect("TypeScript declarations must match registered read-only exports");

        let names = module.function_names();
        assert_eq!(
            names,
            vec![
                "describe_table",
                "get_selection",
                "get_tree",
                "list_tables",
                "query_rows"
            ]
        );
        // Verify zero write / DDL functions exist under 1A policy.
        for forbidden in [
            "create_row",
            "update_row",
            "delete_row",
            "batch_write_rows",
            "create_table",
            "drop_table",
            "add_column",
            "drop_column",
            "execute_sql",
        ] {
            assert!(!module.has(forbidden), "forbidden write API `{forbidden}` must not exist");
        }
    }

    #[test]
    fn json_to_host_value_preserves_nested_structures() {
        let v = serde_json::json!({
            "table": "tasks",
            "count": 3,
            "ok": true,
            "empty": null,
            "tags": ["a", "b"]
        });
        let hv = json_to_host_value(v);
        assert_eq!(hv.get("table").and_then(HostValue::as_str), Some("tasks"));
        assert_eq!(hv.get("count").and_then(HostValue::as_number), Some(3.0));
        assert_eq!(hv.get("ok").and_then(HostValue::as_bool), Some(true));
        assert!(hv.get("empty").is_some_and(HostValue::is_null));
        assert_eq!(
            hv.get("tags").and_then(HostValue::as_array).map(<[HostValue]>::len),
            Some(2)
        );
    }
}
