use std::collections::BTreeMap;

use chrono::{NaiveDate, Utc};

use crate::model::{
    CellValue, ColType, ColumnOptions, ColumnSchema, NewColumnDef, NewTableDef, RowData, RowId,
    SelectOption, TableSchema,
};
use crate::tree::{SORT_ORDER_STEP, TableSnapshot};

#[derive(Debug, Clone)]
pub struct SeedRowSpec {
    pub local_key: &'static str,
    pub parent_key: Option<&'static str>,
    pub values: BTreeMap<String, CellValue>,
}

pub fn todos_table_def() -> NewTableDef {
    NewTableDef {
        name: "todos".to_string(),
        display_name: "Todo Tasks".to_string(),
        tree_enabled: true,
        primary_column_name: Some("title".to_string()),
        columns: vec![
            NewColumnDef {
                name: "title".to_string(),
                display_name: "Task".to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 300.0,
            },
            NewColumnDef {
                name: "done".to_string(),
                display_name: "Done".to_string(),
                col_type: ColType::Boolean,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 64.0,
            },
            NewColumnDef {
                name: "progress".to_string(),
                display_name: "Progress %".to_string(),
                col_type: ColType::Formula,
                is_formula: true,
                formula_expr: Some(
                    "children.length === 0 ? (row.done ? 100 : 0) : Math.round(sum(children.map(c => c.progress)) / children.length)"
                        .to_string(),
                ),
                options: ColumnOptions {
                    unit: Some("%".to_string()),
                    ..Default::default()
                },
                width_px: 100.0,
            },
            NewColumnDef {
                name: "status".to_string(),
                display_name: "Status".to_string(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("Todo", Some("slate"))
                            .with_colors(Some("slate"), Some("slate")),
                        SelectOption::new("Doing", Some("blue"))
                            .with_colors(Some("blue"), Some("blue")),
                        SelectOption::new("Blocked", Some("red"))
                            .with_colors(Some("red"), Some("red")),
                        SelectOption::new("Done", Some("green"))
                            .with_colors(Some("green"), Some("green")),
                    ],
                    default_value: Some(CellValue::Text("Todo".to_string())),
                    ..Default::default()
                },
                width_px: 110.0,
            },
            NewColumnDef {
                name: "priority".to_string(),
                display_name: "Priority".to_string(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("P0", Some("red"))
                            .with_colors(Some("red"), Some("red")),
                        SelectOption::new("P1", Some("amber"))
                            .with_colors(Some("amber"), Some("amber")),
                        SelectOption::new("P2", Some("blue"))
                            .with_colors(Some("blue"), Some("blue")),
                        SelectOption::new("P3", Some("slate"))
                            .with_colors(Some("slate"), Some("slate")),
                    ],
                    default_value: Some(CellValue::Text("P1".to_string())),
                    ..Default::default()
                },
                width_px: 90.0,
            },
            NewColumnDef {
                name: "due_date".to_string(),
                display_name: "Due Date".to_string(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 120.0,
            },
            NewColumnDef {
                name: "estimate_hours".to_string(),
                display_name: "Est (h)".to_string(),
                col_type: ColType::Number,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 90.0,
            },
            NewColumnDef {
                name: "tags".to_string(),
                display_name: "Tags".to_string(),
                col_type: ColType::MultiSelect,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 160.0,
            },
            NewColumnDef {
                name: "notes".to_string(),
                display_name: "Notes".to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 260.0,
            },
        ],
    }
}

pub fn suppliers_table_def() -> NewTableDef {
    NewTableDef {
        name: "suppliers".to_string(),
        display_name: "Suppliers".to_string(),
        tree_enabled: false,
        primary_column_name: Some("name".to_string()),
        columns: vec![
            NewColumnDef {
                name: "name".to_string(),
                display_name: "Supplier".to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 220.0,
            },
            NewColumnDef {
                name: "region".to_string(),
                display_name: "Region".to_string(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("East China", Some("blue")),
                        SelectOption::new("South China", Some("green")),
                        SelectOption::new("Global", Some("purple")),
                    ],
                    ..Default::default()
                },
                width_px: 120.0,
            },
            NewColumnDef {
                name: "lead_days".to_string(),
                display_name: "Lead (d)".to_string(),
                col_type: ColType::Integer,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 90.0,
            },
            NewColumnDef {
                name: "contact".to_string(),
                display_name: "Contact".to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 200.0,
            },
        ],
    }
}

pub fn inventory_table_def() -> NewTableDef {
    NewTableDef {
        name: "inventory".to_string(),
        display_name: "Warehouse Inventory".to_string(),
        tree_enabled: true,
        primary_column_name: Some("name".to_string()),
        columns: vec![
            NewColumnDef {
                name: "name".to_string(),
                display_name: "Location / Item".to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 260.0,
            },
            NewColumnDef {
                name: "sku".to_string(),
                display_name: "SKU".to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 120.0,
            },
            NewColumnDef {
                name: "node_type".to_string(),
                display_name: "Type".to_string(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("Warehouse", Some("purple")),
                        SelectOption::new("Zone", Some("blue")),
                        SelectOption::new("Shelf", Some("slate")),
                        SelectOption::new("SKU", Some("green")),
                    ],
                    ..Default::default()
                },
                width_px: 100.0,
            },
            NewColumnDef {
                name: "status".to_string(),
                display_name: "Stock".to_string(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("InStock", Some("green")),
                        SelectOption::new("LowStock", Some("amber")),
                        SelectOption::new("OutOfStock", Some("red")),
                    ],
                    ..Default::default()
                },
                width_px: 100.0,
            },
            NewColumnDef {
                name: "qty".to_string(),
                display_name: "Qty".to_string(),
                col_type: ColType::Integer,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    stepper: true,
                    ..Default::default()
                },
                width_px: 96.0,
            },
            NewColumnDef {
                name: "total_qty".to_string(),
                display_name: "Tree Qty".to_string(),
                col_type: ColType::Formula,
                is_formula: true,
                formula_expr: Some(
                    "(row.qty ?? 0) + sum(children.map(c => c.total_qty))".to_string(),
                ),
                options: ColumnOptions::default(),
                width_px: 96.0,
            },
            NewColumnDef {
                name: "min_qty".to_string(),
                display_name: "Min Qty".to_string(),
                col_type: ColType::Integer,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 84.0,
            },
            NewColumnDef {
                name: "unit_price".to_string(),
                display_name: "Unit Price".to_string(),
                col_type: ColType::Number,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 96.0,
            },
            NewColumnDef {
                name: "stock_value".to_string(),
                display_name: "Stock Value".to_string(),
                col_type: ColType::Formula,
                is_formula: true,
                formula_expr: Some(
                    "round((row.qty ?? 0) * (row.unit_price ?? 0) + sum(children.map(c => c.stock_value)), 2)"
                        .to_string(),
                ),
                options: ColumnOptions {
                    unit: Some("$".to_string()),
                    ..Default::default()
                },
                width_px: 112.0,
            },
            NewColumnDef {
                name: "supplier_id".to_string(),
                display_name: "Supplier".to_string(),
                col_type: ColType::Reference,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    ref_table: Some("suppliers".to_string()),
                    ref_display_col: Some("name".to_string()),
                    ..Default::default()
                },
                width_px: 150.0,
            },
            NewColumnDef {
                name: "updated_date".to_string(),
                display_name: "Last Check".to_string(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 112.0,
            },
        ],
    }
}

/// Pure non-formula schema for the 10,000-row virtual scroll benchmark (zero JS overhead).
pub fn stress_inventory_table_def(table_name: &str, total_rows: usize) -> NewTableDef {
    NewTableDef {
        name: table_name.to_string(),
        display_name: format!("Stress Bench ({total_rows} rows)"),
        tree_enabled: true,
        primary_column_name: Some("name".to_string()),
        columns: inventory_table_def()
            .columns
            .into_iter()
            .filter(|c| !c.is_formula && c.col_type != ColType::Reference)
            .collect(),
    }
}

pub fn sample_suppliers_rows() -> Vec<SeedRowSpec> {
    vec![
        SeedRowSpec {
            local_key: "sup_lcsc",
            parent_key: None,
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("LCSC Electronics".into())),
                ("region".into(), CellValue::Text("South China".into())),
                ("lead_days".into(), CellValue::Integer(2)),
                ("contact".into(), CellValue::Text("orders@lcsc.example".into())),
            ]),
        },
        SeedRowSpec {
            local_key: "sup_digikey",
            parent_key: None,
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("DigiKey Electronics".into())),
                ("region".into(), CellValue::Text("Global".into())),
                ("lead_days".into(), CellValue::Integer(5)),
                ("contact".into(), CellValue::Text("sales@digikey.example".into())),
            ]),
        },
        SeedRowSpec {
            local_key: "sup_meanwell",
            parent_key: None,
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("MeanWell East".into())),
                ("region".into(), CellValue::Text("East China".into())),
                ("lead_days".into(), CellValue::Integer(3)),
                ("contact".into(), CellValue::Text("supply@meanwell.example".into())),
            ]),
        },
    ]
}

pub fn sample_todos_rows() -> Vec<SeedRowSpec> {
    let d = |y, m, day| CellValue::Date(NaiveDate::from_ymd_opt(y, m, day).unwrap());
    vec![
        SeedRowSpec {
            local_key: "epic_v01",
            parent_key: None,
            values: BTreeMap::from([
                ("title".into(), CellValue::Text("Teabloom v0.1 Desktop Release".into())),
                ("done".into(), CellValue::Boolean(false)),
                ("status".into(), CellValue::Text("Doing".into())),
                ("priority".into(), CellValue::Text("P0".into())),
                ("due_date".into(), d(2026, 12, 20)),
                ("estimate_hours".into(), CellValue::Number(24.0)),
                ("tags".into(), CellValue::MultiSelect(vec!["gpui".into(), "rust".into()])),
                ("notes".into(), CellValue::Text("Native TreeGrid + PostgreSQL optimistic locking".into())),
            ]),
        },
        SeedRowSpec {
            local_key: "t_pg",
            parent_key: Some("epic_v01"),
            values: BTreeMap::from([
                ("title".into(), CellValue::Text("PostgreSQL Metadata & Dynamic Table Engine".into())),
                ("done".into(), CellValue::Boolean(true)),
                ("status".into(), CellValue::Text("Done".into())),
                ("priority".into(), CellValue::Text("P0".into())),
                ("due_date".into(), d(2026, 12, 8)),
                ("estimate_hours".into(), CellValue::Number(6.0)),
                ("tags".into(), CellValue::MultiSelect(vec!["postgres".into(), "sqlx".into()])),
                ("notes".into(), CellValue::Text("Single-transaction DDL + LISTEN/NOTIFY triggers".into())),
            ]),
        },
        SeedRowSpec {
            local_key: "t_pg_lock",
            parent_key: Some("t_pg"),
            values: BTreeMap::from([
                ("title".into(), CellValue::Text("Row-level row_version locking & atomic steppers".into())),
                ("done".into(), CellValue::Boolean(true)),
                ("status".into(), CellValue::Text("Done".into())),
                ("priority".into(), CellValue::Text("P0".into())),
                ("due_date".into(), d(2026, 12, 7)),
                ("estimate_hours".into(), CellValue::Number(3.0)),
                ("tags".into(), CellValue::MultiSelect(vec!["concurrency".into()])),
                ("notes".into(), CellValue::Text("Detect concurrent edits and surface conflict banners".into())),
            ]),
        },
        SeedRowSpec {
            local_key: "t_tree",
            parent_key: Some("epic_v01"),
            values: BTreeMap::from([
                ("title".into(), CellValue::Text("Virtual-scrolled TreeGrid & inline editing".into())),
                ("done".into(), CellValue::Boolean(false)),
                ("status".into(), CellValue::Text("Doing".into())),
                ("priority".into(), CellValue::Text("P0".into())),
                ("due_date".into(), d(2026, 12, 12)),
                ("estimate_hours".into(), CellValue::Number(10.0)),
                ("tags".into(), CellValue::MultiSelect(vec!["gpui".into(), "ux".into()])),
                ("notes".into(), CellValue::Text("Ancestor-preserving filter + CJK IME composition guard".into())),
            ]),
        },
        SeedRowSpec {
            local_key: "t_tree_bench",
            parent_key: Some("t_tree"),
            values: BTreeMap::from([
                ("title".into(), CellValue::Text("10,000-row 4-level tree scroll benchmark".into())),
                ("done".into(), CellValue::Boolean(false)),
                ("status".into(), CellValue::Text("Todo".into())),
                ("priority".into(), CellValue::Text("P1".into())),
                ("due_date".into(), d(2026, 12, 15)),
                ("estimate_hours".into(), CellValue::Number(2.0)),
                ("tags".into(), CellValue::MultiSelect(vec!["perf".into()])),
                ("notes".into(), CellValue::Text("Verify 60/120fps scrolling, folding, and filtering".into())),
            ]),
        },
        SeedRowSpec {
            local_key: "epic_v02",
            parent_key: None,
            values: BTreeMap::from([
                ("title".into(), CellValue::Text("Teabloom v0.2 Formula Engine & MCP Loop".into())),
                ("done".into(), CellValue::Boolean(false)),
                ("status".into(), CellValue::Text("Todo".into())),
                ("priority".into(), CellValue::Text("P1".into())),
                ("due_date".into(), d(2027, 1, 15)),
                ("estimate_hours".into(), CellValue::Number(32.0)),
                ("tags".into(), CellValue::MultiSelect(vec!["quickjs".into(), "mcp".into()])),
                ("notes".into(), CellValue::Text("rquickjs tree rollups + rmcp + linked DockArea".into())),
            ]),
        },
        SeedRowSpec {
            local_key: "t_qjs",
            parent_key: Some("epic_v02"),
            values: BTreeMap::from([
                ("title".into(), CellValue::Text("Single-thread QuickJS worker & post-order DFS".into())),
                ("done".into(), CellValue::Boolean(false)),
                ("status".into(), CellValue::Text("Todo".into())),
                ("priority".into(), CellValue::Text("P1".into())),
                ("due_date".into(), d(2027, 1, 5)),
                ("estimate_hours".into(), CellValue::Number(12.0)),
                ("tags".into(), CellValue::MultiSelect(vec!["quickjs".into()])),
                ("notes".into(), CellValue::Text("50ms interrupt timeout + 32MB memory cap".into())),
            ]),
        },
        SeedRowSpec {
            local_key: "t_mcp",
            parent_key: Some("epic_v02"),
            values: BTreeMap::from([
                ("title".into(), CellValue::Text("rmcp Server core toolset".into())),
                ("done".into(), CellValue::Boolean(false)),
                ("status".into(), CellValue::Text("Todo".into())),
                ("priority".into(), CellValue::Text("P1".into())),
                ("due_date".into(), d(2027, 1, 12)),
                ("estimate_hours".into(), CellValue::Number(10.0)),
                ("tags".into(), CellValue::MultiSelect(vec!["mcp".into(), "ai".into()])),
                ("notes".into(), CellValue::Text("Supports stdio and Streamable HTTP transports".into())),
            ]),
        },
    ]
}

pub fn sample_inventory_rows() -> Vec<SeedRowSpec> {
    let d = |y, m, day| CellValue::Date(NaiveDate::from_ymd_opt(y, m, day).unwrap());
    vec![
        SeedRowSpec {
            local_key: "wh_east",
            parent_key: None,
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("East Main Warehouse (East-WH-01)".into())),
                ("sku".into(), CellValue::Text("WH-EAST".into())),
                ("node_type".into(), CellValue::Text("Warehouse".into())),
                ("status".into(), CellValue::Text("InStock".into())),
                ("qty".into(), CellValue::Integer(0)),
                ("min_qty".into(), CellValue::Integer(0)),
                ("unit_price".into(), CellValue::Number(0.0)),
                ("updated_date".into(), d(2026, 12, 4)),
            ]),
        },
        SeedRowSpec {
            local_key: "zone_a",
            parent_key: Some("wh_east"),
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("Zone A — Climate-Controlled Electronics".into())),
                ("sku".into(), CellValue::Text("EAST-ZA".into())),
                ("node_type".into(), CellValue::Text("Zone".into())),
                ("status".into(), CellValue::Text("InStock".into())),
                ("qty".into(), CellValue::Integer(0)),
                ("min_qty".into(), CellValue::Integer(0)),
                ("unit_price".into(), CellValue::Number(0.0)),
                ("updated_date".into(), d(2026, 12, 4)),
            ]),
        },
        SeedRowSpec {
            local_key: "shelf_a1",
            parent_key: Some("zone_a"),
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("Shelf A-01 (MCUs & Sensors)".into())),
                ("sku".into(), CellValue::Text("EAST-ZA-01".into())),
                ("node_type".into(), CellValue::Text("Shelf".into())),
                ("status".into(), CellValue::Text("InStock".into())),
                ("qty".into(), CellValue::Integer(0)),
                ("min_qty".into(), CellValue::Integer(0)),
                ("unit_price".into(), CellValue::Number(0.0)),
                ("updated_date".into(), d(2026, 12, 4)),
            ]),
        },
        SeedRowSpec {
            local_key: "sku_esp32",
            parent_key: Some("shelf_a1"),
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("ESP32-S3 Dev Board (16MB Flash)".into())),
                ("sku".into(), CellValue::Text("MCU-ESP32S3-16".into())),
                ("node_type".into(), CellValue::Text("SKU".into())),
                ("status".into(), CellValue::Text("InStock".into())),
                ("qty".into(), CellValue::Integer(145)),
                ("min_qty".into(), CellValue::Integer(30)),
                ("unit_price".into(), CellValue::Number(38.5)),
                ("supplier_id".into(), CellValue::Integer(1)),
                ("updated_date".into(), d(2026, 12, 4)),
            ]),
        },
        SeedRowSpec {
            local_key: "sku_lidar",
            parent_key: Some("shelf_a1"),
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("ToF Laser Ranging Sensor VL53L4".into())),
                ("sku".into(), CellValue::Text("SEN-VL53L4".into())),
                ("node_type".into(), CellValue::Text("SKU".into())),
                ("status".into(), CellValue::Text("LowStock".into())),
                ("qty".into(), CellValue::Integer(12)),
                ("min_qty".into(), CellValue::Integer(25)),
                ("unit_price".into(), CellValue::Number(64.0)),
                ("supplier_id".into(), CellValue::Integer(2)),
                ("updated_date".into(), d(2026, 12, 3)),
            ]),
        },
        SeedRowSpec {
            local_key: "zone_b",
            parent_key: Some("wh_east"),
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("Zone B — Mechanical & Cables".into())),
                ("sku".into(), CellValue::Text("EAST-ZB".into())),
                ("node_type".into(), CellValue::Text("Zone".into())),
                ("status".into(), CellValue::Text("InStock".into())),
                ("qty".into(), CellValue::Integer(0)),
                ("min_qty".into(), CellValue::Integer(0)),
                ("unit_price".into(), CellValue::Number(0.0)),
                ("updated_date".into(), d(2026, 12, 4)),
            ]),
        },
        SeedRowSpec {
            local_key: "sku_cable",
            parent_key: Some("zone_b"),
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("USB-C Braided Cable 1.5m (100W)".into())),
                ("sku".into(), CellValue::Text("CBL-USBC-150".into())),
                ("node_type".into(), CellValue::Text("SKU".into())),
                ("status".into(), CellValue::Text("OutOfStock".into())),
                ("qty".into(), CellValue::Integer(0)),
                ("min_qty".into(), CellValue::Integer(50)),
                ("unit_price".into(), CellValue::Number(19.9)),
                ("supplier_id".into(), CellValue::Integer(1)),
                ("updated_date".into(), d(2026, 12, 2)),
            ]),
        },
        SeedRowSpec {
            local_key: "wh_south",
            parent_key: None,
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("South Reserve Warehouse (South-WH-02)".into())),
                ("sku".into(), CellValue::Text("WH-SOUTH".into())),
                ("node_type".into(), CellValue::Text("Warehouse".into())),
                ("status".into(), CellValue::Text("InStock".into())),
                ("qty".into(), CellValue::Integer(0)),
                ("min_qty".into(), CellValue::Integer(0)),
                ("unit_price".into(), CellValue::Number(0.0)),
                ("updated_date".into(), d(2026, 12, 4)),
            ]),
        },
        SeedRowSpec {
            local_key: "sku_psu",
            parent_key: Some("wh_south"),
            values: BTreeMap::from([
                ("name".into(), CellValue::Text("24V 10A DIN-Rail Industrial PSU".into())),
                ("sku".into(), CellValue::Text("PSU-24V-10A".into())),
                ("node_type".into(), CellValue::Text("SKU".into())),
                ("status".into(), CellValue::Text("InStock".into())),
                ("qty".into(), CellValue::Integer(48)),
                ("min_qty".into(), CellValue::Integer(15)),
                ("unit_price".into(), CellValue::Number(128.0)),
                ("supplier_id".into(), CellValue::Integer(3)),
                ("updated_date".into(), d(2026, 12, 4)),
            ]),
        },
    ]
}

fn schema_from_def(table_id: i64, def: &NewTableDef) -> TableSchema {
    let mut primary_col_id = None;
    let columns = def
        .columns
        .iter()
        .enumerate()
        .map(|(idx, col)| {
            let col_id = (idx as i64) + 1;
            if def.primary_column_name.as_deref() == Some(col.name.as_str()) {
                primary_col_id = Some(col_id);
            }
            let is_formula = col.is_formula || col.col_type == ColType::Formula;
            ColumnSchema {
                id: col_id,
                table_id,
                name: col.name.clone(),
                display_name: col.display_name.clone(),
                col_type: col.col_type,
                is_formula,
                formula_expr: col.formula_expr.clone(),
                formula_version: 1,
                options: col.options.clone(),
                width_px: col.width_px,
                position: idx as i32,
            }
        })
        .collect();

    TableSchema {
        id: table_id,
        name: def.name.clone(),
        display_name: def.display_name.clone(),
        tree_enabled: def.tree_enabled,
        primary_col_id,
        columns,
    }
}

fn build_in_memory_snapshot(
    table_id: i64,
    def: &NewTableDef,
    specs: Vec<SeedRowSpec>,
) -> TableSnapshot {
    let schema = schema_from_def(table_id, def);
    let now = Utc::now();
    let mut key_to_id: BTreeMap<&'static str, RowId> = BTreeMap::new();
    let mut rows = Vec::with_capacity(specs.len());

    for (idx, spec) in specs.into_iter().enumerate() {
        let id = (idx as RowId) + 1;
        let parent_id = spec
            .parent_key
            .and_then(|pk| key_to_id.get(pk).copied());
        key_to_id.insert(spec.local_key, id);
        rows.push(RowData {
            id,
            parent_id,
            sort_order: ((idx + 1) as f64) * SORT_ORDER_STEP,
            row_version: 1,
            values: spec.values,
            created_at: now,
            updated_at: now,
        });
    }

    TableSnapshot::new(schema, rows)
}

pub fn build_sample_todos_snapshot() -> TableSnapshot {
    build_in_memory_snapshot(1, &todos_table_def(), sample_todos_rows())
}

pub fn build_sample_inventory_snapshot() -> TableSnapshot {
    build_in_memory_snapshot(2, &inventory_table_def(), sample_inventory_rows())
}

pub fn build_sample_suppliers_snapshot() -> TableSnapshot {
    build_in_memory_snapshot(4, &suppliers_table_def(), sample_suppliers_rows())
}

/// Build a 4-level stress-test inventory tree snapshot with `total_rows` rows (default 10,000)
/// to benchmark virtual scrolling, tree expand/collapse, sorting, and filtering.
pub fn build_stress_test_snapshot(total_rows: usize) -> TableSnapshot {
    let def = stress_inventory_table_def("inventory_bench_10k", total_rows);
    let schema = schema_from_def(3, &def);
    let now = Utc::now();
    let base_date = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();

    let mut rows = Vec::with_capacity(total_rows);
    let mut next_id: RowId = 1;

    let warehouses = 10usize;
    let zones_per_wh = 5usize;
    let shelves_per_zone = 10usize;

    let mut wh_ids = Vec::with_capacity(warehouses);
    let mut zone_ids = Vec::with_capacity(warehouses * zones_per_wh);
    let mut shelf_ids = Vec::with_capacity(warehouses * zones_per_wh * shelves_per_zone);

    let push_row = |rows: &mut Vec<RowData>,
                    id: RowId,
                    parent_id: Option<RowId>,
                    order: usize,
                    name: String,
                    sku: String,
                    node_type: &str,
                    status: &str,
                    qty: i64,
                    min_qty: i64,
                    price: f64| {
        rows.push(RowData {
            id,
            parent_id,
            sort_order: (order as f64) * SORT_ORDER_STEP,
            row_version: 1,
            values: BTreeMap::from([
                ("name".into(), CellValue::Text(name)),
                ("sku".into(), CellValue::Text(sku)),
                ("node_type".into(), CellValue::Text(node_type.into())),
                ("status".into(), CellValue::Text(status.into())),
                ("qty".into(), CellValue::Integer(qty)),
                ("min_qty".into(), CellValue::Integer(min_qty)),
                ("unit_price".into(), CellValue::Number(price)),
                ("updated_date".into(), CellValue::Date(base_date)),
            ]),
            created_at: now,
            updated_at: now,
        });
    };

    // Level 0: Warehouses
    for w in 0..warehouses {
        if rows.len() >= total_rows {
            break;
        }
        let id = next_id;
        next_id += 1;
        wh_ids.push(id);
        push_row(
            &mut rows,
            id,
            None,
            w + 1,
            format!("Warehouse #{:02}", w + 1),
            format!("WH-{:02}", w + 1),
            "Warehouse",
            "InStock",
            0,
            0,
            0.0,
        );
    }

    // Level 1: Zones
    for (w_idx, &wh_id) in wh_ids.iter().enumerate() {
        for z in 0..zones_per_wh {
            if rows.len() >= total_rows {
                break;
            }
            let id = next_id;
            next_id += 1;
            zone_ids.push(id);
            push_row(
                &mut rows,
                id,
                Some(wh_id),
                z + 1,
                format!("Zone {:02}-{}", w_idx + 1, (b'A' + z as u8) as char),
                format!("Z-{:02}-{}", w_idx + 1, z + 1),
                "Zone",
                "InStock",
                0,
                0,
                0.0,
            );
        }
    }

    // Level 2: Shelves
    for (z_idx, &zone_id) in zone_ids.iter().enumerate() {
        for s in 0..shelves_per_zone {
            if rows.len() >= total_rows {
                break;
            }
            let id = next_id;
            next_id += 1;
            shelf_ids.push(id);
            push_row(
                &mut rows,
                id,
                Some(zone_id),
                s + 1,
                format!("Shelf Z{:02}-S{:02}", z_idx + 1, s + 1),
                format!("SH-{:03}-{:02}", z_idx + 1, s + 1),
                "Shelf",
                "InStock",
                0,
                0,
                0.0,
            );
        }
    }

    // Level 3: SKUs distributed evenly across shelves
    let mut sku_idx = 0usize;
    while rows.len() < total_rows && !shelf_ids.is_empty() {
        let shelf_id = shelf_ids[sku_idx % shelf_ids.len()];
        let id = next_id;
        next_id += 1;
        let qty = ((sku_idx * 17 + 3) % 250) as i64;
        let min_qty = 25i64;
        let status = if qty == 0 {
            "OutOfStock"
        } else if qty < min_qty {
            "LowStock"
        } else {
            "InStock"
        };
        let price = 9.5 + ((sku_idx % 80) as f64) * 3.25;
        push_row(
            &mut rows,
            id,
            Some(shelf_id),
            sku_idx + 1,
            format!("Component SKU #{:05}", sku_idx + 1),
            format!("SKU-{:05}", sku_idx + 1),
            "SKU",
            status,
            qty,
            min_qty,
            price,
        );
        sku_idx += 1;
    }

    let mut snap = TableSnapshot::new(schema, rows);
    snap.expand_all();
    snap
}
