use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{NaiveDate, Utc};

use crate::error::{CoreError, Result};
use crate::formula::{FormulaEngine, RefTableIndex};
use crate::ident::{validate_column_name, validate_table_name};
use crate::model::{
    BatchRowOp, CellValue, ColType, ColumnOptions, ColumnSchema, GanttScale, GanttViewConfig,
    KanbanViewConfig, NewColumnDef, NewTableDef, RowData, RowId, SelectOption, TableSchema,
    ViewConfig, ViewType,
};
use crate::tree::{SORT_ORDER_STEP, TableSnapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TemplateId {
    Todo,
    Inventory,
    ProjectManagement,
}

impl TemplateId {
    pub const ALL: [Self; 3] = [Self::Todo, Self::Inventory, Self::ProjectManagement];

    pub fn base_table_name(self) -> &'static str {
        match self {
            Self::Todo => "todo_tasks",
            Self::Inventory => "inventory_items",
            Self::ProjectManagement => "project_plan",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TemplateLocale {
    En,
    ZhCn,
}

#[derive(Debug, Clone)]
pub struct TemplateViewSpec {
    pub name: String,
    pub view_type: ViewType,
    pub config: ViewConfig,
}

#[derive(Debug, Clone)]
pub struct TemplateRowSpec {
    pub client_ref: String,
    pub parent_ref: Option<String>,
    pub values: BTreeMap<String, CellValue>,
}

#[derive(Debug, Clone)]
pub struct TemplateSpec {
    pub id: TemplateId,
    pub locale: TemplateLocale,
    pub title: String,
    pub description: String,
    pub table_def: NewTableDef,
    pub rows: Vec<TemplateRowSpec>,
    pub views: Vec<TemplateViewSpec>,
}

/// Resolve a unique physical table name against existing table names (case-insensitive).
/// If `base` is unused, returns `base`; otherwise tries `{base}_2`, `{base}_3`, etc.
pub fn resolve_unique_table_name<S: AsRef<str>>(base: &str, existing: &[S]) -> String {
    let taken: HashSet<String> = existing
        .iter()
        .map(|s| s.as_ref().to_ascii_lowercase())
        .collect();
    if !taken.contains(&base.to_ascii_lowercase()) {
        return base.to_string();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if !taken.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Return all built-in template specs for the given locale.
pub fn all_template_specs(locale: TemplateLocale) -> Vec<TemplateSpec> {
    TemplateId::ALL
        .into_iter()
        .map(|id| template_spec(id, locale))
        .collect()
}

/// Return a built-in template spec with ASCII `snake_case` physical identifiers and
/// localized display names, options, sample rows, and recommended views.
pub fn template_spec(id: TemplateId, locale: TemplateLocale) -> TemplateSpec {
    match id {
        TemplateId::Todo => build_todo_template(locale),
        TemplateId::Inventory => build_inventory_template(locale),
        TemplateId::ProjectManagement => build_project_template(locale),
    }
}

/// Convert a template's sample rows into `BatchRowOp::Create` operations suitable for
/// `CoreService::batch_write_rows` (preserves tree hierarchy via `client_ref` / `parent_ref`).
pub fn build_template_batch_ops(spec: &TemplateSpec) -> Vec<BatchRowOp> {
    let formula_cols: HashSet<&str> = spec
        .table_def
        .columns
        .iter()
        .filter(|c| c.is_formula || c.col_type == ColType::Formula)
        .map(|c| c.name.as_str())
        .collect();

    let mut sibling_counts: HashMap<Option<String>, usize> = HashMap::new();
    spec.rows
        .iter()
        .map(|row| {
            let order_idx = sibling_counts.entry(row.parent_ref.clone()).or_insert(0);
            *order_idx += 1;
            let mut values = serde_json::Map::new();
            for (k, v) in &row.values {
                if !formula_cols.contains(k.as_str()) {
                    values.insert(k.clone(), v.to_plain_json());
                }
            }
            BatchRowOp::Create {
                client_ref: Some(row.client_ref.clone()),
                parent_id: None,
                parent_ref: row.parent_ref.clone(),
                sort_order: Some((*order_idx as f64) * SORT_ORDER_STEP),
                values,
            }
        })
        .collect()
}

/// Build an in-memory `TableSnapshot` for `DemoInMemory` mode and evaluate all QuickJS formulas.
pub fn build_demo_template_snapshot(
    spec: &TemplateSpec,
    table_name: &str,
    table_id: i64,
    start_row_id: RowId,
    formula: &FormulaEngine,
) -> Result<(TableSnapshot, RowId)> {
    validate_table_name(table_name)?;
    for col in &spec.table_def.columns {
        validate_column_name(&col.name)?;
    }

    let columns: Vec<ColumnSchema> = spec
        .table_def
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| ColumnSchema {
            id: (table_id * 100) + (i as i64) + 1,
            table_id,
            name: c.name.clone(),
            display_name: c.display_name.clone(),
            col_type: c.col_type,
            is_formula: c.is_formula,
            formula_expr: c.formula_expr.clone(),
            formula_version: 1,
            options: c.options.clone(),
            width_px: c.width_px,
            position: i as i32,
        })
        .collect();

    let primary_col_id = spec
        .table_def
        .primary_column_name
        .as_deref()
        .and_then(|name| columns.iter().find(|c| c.name == name))
        .or_else(|| columns.first())
        .map(|c| c.id);

    let schema = TableSchema {
        id: table_id,
        name: table_name.to_string(),
        display_name: spec.table_def.display_name.clone(),
        tree_enabled: spec.table_def.tree_enabled,
        primary_col_id,
        columns,
    };

    let now = Utc::now();
    let mut ref_to_id: HashMap<&str, RowId> = HashMap::new();
    let mut sibling_counts: HashMap<Option<RowId>, usize> = HashMap::new();
    let mut next_id = start_row_id;
    let mut rows = Vec::with_capacity(spec.rows.len());

    for r in &spec.rows {
        let parent_id = match r.parent_ref.as_deref() {
            Some(pref) => Some(*ref_to_id.get(pref).ok_or_else(|| {
                CoreError::InvalidValue {
                    column: "parent_ref".to_string(),
                    expected: "previously declared client_ref".to_string(),
                    detail: format!("unknown parent_ref `{pref}`"),
                }
            })?),
            None => None,
        };
        let row_id = next_id;
        next_id += 1;
        ref_to_id.insert(r.client_ref.as_str(), row_id);
        let ord = sibling_counts.entry(parent_id).or_insert(0);
        *ord += 1;
        rows.push(RowData {
            id: row_id,
            parent_id,
            sort_order: (*ord as f64) * SORT_ORDER_STEP,
            row_version: 1,
            values: r.values.clone(),
            created_at: now,
            updated_at: now,
        });
    }

    let mut snap = TableSnapshot::new(schema, rows);
    snap.expand_all();
    if snap.schema.has_formula_columns() {
        formula.evaluate_snapshot(&mut snap, &RefTableIndex::default())?;
    }
    Ok((snap, next_id))
}

fn date(y: i32, m: u32, d: u32) -> CellValue {
    CellValue::Date(NaiveDate::from_ymd_opt(y, m, d).expect("valid template date"))
}

fn build_todo_template(locale: TemplateLocale) -> TemplateSpec {
    let zh = locale == TemplateLocale::ZhCn;
    let (st_todo, st_doing, st_blocked, st_done) = if zh {
        ("待办", "进行中", "阻塞", "已完成")
    } else {
        ("Todo", "Doing", "Blocked", "Done")
    };

    let table_def = NewTableDef {
        name: TemplateId::Todo.base_table_name().to_string(),
        display_name: if zh {
            "Todo 任务树".to_string()
        } else {
            "Todo Tasks".to_string()
        },
        tree_enabled: true,
        primary_column_name: Some("title".to_string()),
        columns: vec![
            NewColumnDef {
                name: "title".to_string(),
                display_name: if zh { "任务" } else { "Task" }.to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 280.0,
            },
            NewColumnDef {
                name: "done".to_string(),
                display_name: if zh { "完成" } else { "Done" }.to_string(),
                col_type: ColType::Boolean,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 72.0,
            },
            NewColumnDef {
                name: "progress".to_string(),
                display_name: if zh { "进度 %" } else { "Progress %" }.to_string(),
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
                width_px: 108.0,
            },
            NewColumnDef {
                name: "status".to_string(),
                display_name: if zh { "状态" } else { "Status" }.to_string(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new(st_todo, Some("slate"))
                            .with_colors(Some("slate"), Some("slate")),
                        SelectOption::new(st_doing, Some("blue"))
                            .with_colors(Some("blue"), Some("blue")),
                        SelectOption::new(st_blocked, Some("red"))
                            .with_colors(Some("red"), Some("red")),
                        SelectOption::new(st_done, Some("green"))
                            .with_colors(Some("green"), Some("green")),
                    ],
                    default_value: Some(CellValue::Text(st_todo.to_string())),
                    ..Default::default()
                },
                width_px: 112.0,
            },
            NewColumnDef {
                name: "priority".to_string(),
                display_name: if zh { "优先级" } else { "Priority" }.to_string(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("P0", Some("red")).with_colors(Some("red"), Some("red")),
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
                width_px: 92.0,
            },
            NewColumnDef {
                name: "due_date".to_string(),
                display_name: if zh { "截止日期" } else { "Due Date" }.to_string(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 120.0,
            },
        ],
    };

    let rows = vec![
        TemplateRowSpec {
            client_ref: "m1".to_string(),
            parent_ref: None,
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(
                        if zh {
                            "本周重点目标"
                        } else {
                            "Weekly Focus Goals"
                        }
                        .into(),
                    ),
                ),
                ("done".into(), CellValue::Boolean(false)),
                ("status".into(), CellValue::Text(st_doing.into())),
                ("priority".into(), CellValue::Text("P0".into())),
                ("due_date".into(), date(2026, 12, 20)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "m1_1".to_string(),
            parent_ref: Some("m1".to_string()),
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(
                        if zh {
                            "整理需求清单并拆分里程碑"
                        } else {
                            "Organize requirements and split milestones"
                        }
                        .into(),
                    ),
                ),
                ("done".into(), CellValue::Boolean(true)),
                ("status".into(), CellValue::Text(st_done.into())),
                ("priority".into(), CellValue::Text("P0".into())),
                ("due_date".into(), date(2026, 12, 17)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "m1_2".to_string(),
            parent_ref: Some("m1".to_string()),
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(
                        if zh {
                            "完成核心模块开发与单测"
                        } else {
                            "Implement core module and unit tests"
                        }
                        .into(),
                    ),
                ),
                ("done".into(), CellValue::Boolean(false)),
                ("status".into(), CellValue::Text(st_doing.into())),
                ("priority".into(), CellValue::Text("P1".into())),
                ("due_date".into(), date(2026, 12, 19)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "m2".to_string(),
            parent_ref: None,
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(
                        if zh {
                            "日常维护与收尾"
                        } else {
                            "Routine Maintenance"
                        }
                        .into(),
                    ),
                ),
                ("done".into(), CellValue::Boolean(false)),
                ("status".into(), CellValue::Text(st_todo.into())),
                ("priority".into(), CellValue::Text("P2".into())),
                ("due_date".into(), date(2026, 12, 24)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "m2_1".to_string(),
            parent_ref: Some("m2".to_string()),
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(
                        if zh {
                            "备份数据库并核查日志"
                        } else {
                            "Back up database and inspect logs"
                        }
                        .into(),
                    ),
                ),
                ("done".into(), CellValue::Boolean(true)),
                ("status".into(), CellValue::Text(st_done.into())),
                ("priority".into(), CellValue::Text("P1".into())),
                ("due_date".into(), date(2026, 12, 18)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "m2_2".to_string(),
            parent_ref: Some("m2".to_string()),
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(
                        if zh {
                            "归档已完成任务并复盘"
                        } else {
                            "Archive completed items and run retro"
                        }
                        .into(),
                    ),
                ),
                ("done".into(), CellValue::Boolean(false)),
                ("status".into(), CellValue::Text(st_todo.into())),
                ("priority".into(), CellValue::Text("P2".into())),
                ("due_date".into(), date(2026, 12, 24)),
            ]),
        },
    ];

    let views = vec![
        TemplateViewSpec {
            name: if zh { "全部任务" } else { "All Tasks" }.to_string(),
            view_type: ViewType::TreeGrid,
            config: ViewConfig::default(),
        },
        TemplateViewSpec {
            name: if zh { "按状态看板" } else { "Status Board" }.to_string(),
            view_type: ViewType::Kanban,
            config: ViewConfig {
                kanban: Some(KanbanViewConfig {
                    group_by_column: "status".to_string(),
                    card_columns: vec![
                        "priority".to_string(),
                        "progress".to_string(),
                        "due_date".to_string(),
                    ],
                    hide_empty_lanes: false,
                }),
                ..Default::default()
            },
        },
    ];

    TemplateSpec {
        id: TemplateId::Todo,
        locale,
        title: if zh { "Todo 任务树" } else { "Todo Task Tree" }.to_string(),
        description: if zh {
            "支持父子层级拆分、完成度 QuickJS 自动汇总与状态看板视图。"
        } else {
            "Hierarchical tasks with automatic QuickJS progress rollups and a Kanban status board."
        }
        .to_string(),
        table_def,
        rows,
        views,
    }
}

fn build_inventory_template(locale: TemplateLocale) -> TemplateSpec {
    let zh = locale == TemplateLocale::ZhCn;
    let (cat_loc, cat_elec, cat_hw, cat_sup) = if zh {
        ("库位", "电子器件", "五金工具", "日常耗材")
    } else {
        ("Location", "Electronics", "Hardware", "Supplies")
    };

    let table_def = NewTableDef {
        name: TemplateId::Inventory.base_table_name().to_string(),
        display_name: if zh {
            "仓储物料库存".to_string()
        } else {
            "Inventory & Stock".to_string()
        },
        tree_enabled: true,
        primary_column_name: Some("name".to_string()),
        columns: vec![
            NewColumnDef {
                name: "name".to_string(),
                display_name: if zh { "库位 / 物料" } else { "Location / Item" }.to_string(),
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
                name: "category".to_string(),
                display_name: if zh { "分类" } else { "Category" }.to_string(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new(cat_loc, Some("slate"))
                            .with_colors(Some("slate"), Some("slate")),
                        SelectOption::new(cat_elec, Some("blue"))
                            .with_colors(Some("blue"), Some("blue")),
                        SelectOption::new(cat_hw, Some("amber"))
                            .with_colors(Some("amber"), Some("amber")),
                        SelectOption::new(cat_sup, Some("green"))
                            .with_colors(Some("green"), Some("green")),
                    ],
                    default_value: Some(CellValue::Text(cat_sup.to_string())),
                    ..Default::default()
                },
                width_px: 120.0,
            },
            NewColumnDef {
                name: "qty".to_string(),
                display_name: if zh { "数量" } else { "Qty" }.to_string(),
                col_type: ColType::Integer,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    stepper: true,
                    ..Default::default()
                },
                width_px: 84.0,
            },
            NewColumnDef {
                name: "min_qty".to_string(),
                display_name: if zh { "安全库存" } else { "Min Qty" }.to_string(),
                col_type: ColType::Integer,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 96.0,
            },
            NewColumnDef {
                name: "unit_price".to_string(),
                display_name: if zh { "单价" } else { "Unit Price" }.to_string(),
                col_type: ColType::Number,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    unit: Some(if zh { "¥" } else { "$" }.to_string()),
                    ..Default::default()
                },
                width_px: 100.0,
            },
            NewColumnDef {
                name: "total_value".to_string(),
                display_name: if zh { "总货值" } else { "Total Value" }.to_string(),
                col_type: ColType::Formula,
                is_formula: true,
                formula_expr: Some(
                    "children.length > 0 ? Math.round(sum(children.map(c => c.total_value)) * 100) / 100 : Math.round((row.qty || 0) * (row.unit_price || 0) * 100) / 100"
                        .to_string(),
                ),
                options: ColumnOptions {
                    unit: Some(if zh { "¥" } else { "$" }.to_string()),
                    ..Default::default()
                },
                width_px: 116.0,
            },
            NewColumnDef {
                name: "low_stock".to_string(),
                display_name: if zh { "低库存预警" } else { "Low Stock" }.to_string(),
                col_type: ColType::Formula,
                is_formula: true,
                formula_expr: Some(
                    "children.length > 0 ? children.some(c => c.low_stock) : ((row.min_qty || 0) > 0 && (row.qty || 0) < (row.min_qty || 0))"
                        .to_string(),
                ),
                options: ColumnOptions::default(),
                width_px: 108.0,
            },
        ],
    };

    let rows = vec![
        TemplateRowSpec {
            client_ref: "loc_a".to_string(),
            parent_ref: None,
            values: BTreeMap::from([
                (
                    "name".into(),
                    CellValue::Text(if zh { "A 区 · 工作台货架" } else { "Zone A · Workbench Shelf" }.into()),
                ),
                ("sku".into(), CellValue::Text("LOC-A".into())),
                ("category".into(), CellValue::Text(cat_loc.into())),
                ("qty".into(), CellValue::Integer(0)),
                ("min_qty".into(), CellValue::Integer(0)),
                ("unit_price".into(), CellValue::Number(0.0)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "item_1".to_string(),
            parent_ref: Some("loc_a".to_string()),
            values: BTreeMap::from([
                (
                    "name".into(),
                    CellValue::Text(if zh { "USB-C 编织数据线" } else { "USB-C Braided Cable" }.into()),
                ),
                ("sku".into(), CellValue::Text("EL-001".into())),
                ("category".into(), CellValue::Text(cat_elec.into())),
                ("qty".into(), CellValue::Integer(12)),
                ("min_qty".into(), CellValue::Integer(5)),
                ("unit_price".into(), CellValue::Number(15.0)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "item_2".to_string(),
            parent_ref: Some("loc_a".to_string()),
            values: BTreeMap::from([
                (
                    "name".into(),
                    CellValue::Text(if zh { "ESP32-S3 开发板" } else { "ESP32-S3 Dev Board" }.into()),
                ),
                ("sku".into(), CellValue::Text("EL-002".into())),
                ("category".into(), CellValue::Text(cat_elec.into())),
                ("qty".into(), CellValue::Integer(2)),
                ("min_qty".into(), CellValue::Integer(6)),
                ("unit_price".into(), CellValue::Number(24.5)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "loc_b".to_string(),
            parent_ref: None,
            values: BTreeMap::from([
                (
                    "name".into(),
                    CellValue::Text(if zh { "B 区 · 储物收纳箱" } else { "Zone B · Storage Bins" }.into()),
                ),
                ("sku".into(), CellValue::Text("LOC-B".into())),
                ("category".into(), CellValue::Text(cat_loc.into())),
                ("qty".into(), CellValue::Integer(0)),
                ("min_qty".into(), CellValue::Integer(0)),
                ("unit_price".into(), CellValue::Number(0.0)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "item_3".to_string(),
            parent_ref: Some("loc_b".to_string()),
            values: BTreeMap::from([
                (
                    "name".into(),
                    CellValue::Text(if zh { "M3 不锈钢螺丝盒" } else { "M3 Stainless Screw Kit" }.into()),
                ),
                ("sku".into(), CellValue::Text("HW-101".into())),
                ("category".into(), CellValue::Text(cat_hw.into())),
                ("qty".into(), CellValue::Integer(8)),
                ("min_qty".into(), CellValue::Integer(3)),
                ("unit_price".into(), CellValue::Number(18.0)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "item_4".to_string(),
            parent_ref: Some("loc_b".to_string()),
            values: BTreeMap::from([
                (
                    "name".into(),
                    CellValue::Text(if zh { "热敏标签纸（卷）" } else { "Thermal Label Roll" }.into()),
                ),
                ("sku".into(), CellValue::Text("SP-204".into())),
                ("category".into(), CellValue::Text(cat_sup.into())),
                ("qty".into(), CellValue::Integer(10)),
                ("min_qty".into(), CellValue::Integer(4)),
                ("unit_price".into(), CellValue::Number(9.5)),
            ]),
        },
    ];

    let views = vec![
        TemplateViewSpec {
            name: if zh { "库位层级" } else { "Location Tree" }.to_string(),
            view_type: ViewType::TreeGrid,
            config: ViewConfig::default(),
        },
        TemplateViewSpec {
            name: if zh { "全部物料" } else { "All Items" }.to_string(),
            view_type: ViewType::Grid,
            config: ViewConfig::default(),
        },
    ];

    TemplateSpec {
        id: TemplateId::Inventory,
        locale,
        title: if zh { "仓储物料库存" } else { "Inventory & Stock" }.to_string(),
        description: if zh {
            "库位→物料多层树形管理，内置总货值汇总与低库存自动预警公式。"
        } else {
            "Location-to-item hierarchy with automatic total value rollups and low-stock alert formulas."
        }
        .to_string(),
        table_def,
        rows,
        views,
    }
}

fn build_project_template(locale: TemplateLocale) -> TemplateSpec {
    let zh = locale == TemplateLocale::ZhCn;
    let (st_planned, st_active, st_review, st_done) = if zh {
        ("规划中", "进行中", "评审中", "已完成")
    } else {
        ("Planned", "In Progress", "Review", "Done")
    };

    let table_def = NewTableDef {
        name: TemplateId::ProjectManagement.base_table_name().to_string(),
        display_name: if zh {
            "项目排期管理".to_string()
        } else {
            "Project Management".to_string()
        },
        tree_enabled: true,
        primary_column_name: Some("title".to_string()),
        columns: vec![
            NewColumnDef {
                name: "title".to_string(),
                display_name: if zh { "里程碑 / 任务" } else { "Milestone / Task" }.to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 270.0,
            },
            NewColumnDef {
                name: "status".to_string(),
                display_name: if zh { "状态" } else { "Status" }.to_string(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new(st_planned, Some("slate"))
                            .with_colors(Some("slate"), Some("slate")),
                        SelectOption::new(st_active, Some("blue"))
                            .with_colors(Some("blue"), Some("blue")),
                        SelectOption::new(st_review, Some("amber"))
                            .with_colors(Some("amber"), Some("amber")),
                        SelectOption::new(st_done, Some("green"))
                            .with_colors(Some("green"), Some("green")),
                    ],
                    default_value: Some(CellValue::Text(st_planned.to_string())),
                    ..Default::default()
                },
                width_px: 118.0,
            },
            NewColumnDef {
                name: "owner".to_string(),
                display_name: if zh { "负责人" } else { "Owner" }.to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 108.0,
            },
            NewColumnDef {
                name: "start_date".to_string(),
                display_name: if zh { "开始日期" } else { "Start Date" }.to_string(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 118.0,
            },
            NewColumnDef {
                name: "end_date".to_string(),
                display_name: if zh { "结束日期" } else { "End Date" }.to_string(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 118.0,
            },
            NewColumnDef {
                name: "done".to_string(),
                display_name: if zh { "完成" } else { "Done" }.to_string(),
                col_type: ColType::Boolean,
                is_formula: false,
                formula_expr: None,
                options: ColumnOptions::default(),
                width_px: 72.0,
            },
            NewColumnDef {
                name: "progress".to_string(),
                display_name: if zh { "进度 %" } else { "Progress %" }.to_string(),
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
                width_px: 104.0,
            },
        ],
    };

    let rows = vec![
        TemplateRowSpec {
            client_ref: "p1".to_string(),
            parent_ref: None,
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(if zh { "阶段 1 · 方案与原型" } else { "Phase 1 · Design & Prototype" }.into()),
                ),
                ("status".into(), CellValue::Text(st_active.into())),
                ("owner".into(), CellValue::Text("Alex".into())),
                ("done".into(), CellValue::Boolean(false)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "p1_1".to_string(),
            parent_ref: Some("p1".to_string()),
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(if zh { "产品 PRD 与信息架构" } else { "PRD & Information Architecture" }.into()),
                ),
                ("status".into(), CellValue::Text(st_done.into())),
                ("owner".into(), CellValue::Text("Alex".into())),
                ("start_date".into(), date(2026, 12, 14)),
                ("end_date".into(), date(2026, 12, 17)),
                ("done".into(), CellValue::Boolean(true)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "p1_2".to_string(),
            parent_ref: Some("p1".to_string()),
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(if zh { "交互原型评审" } else { "Interactive Prototype Review" }.into()),
                ),
                ("status".into(), CellValue::Text(st_review.into())),
                ("owner".into(), CellValue::Text("Mia".into())),
                ("start_date".into(), date(2026, 12, 18)),
                ("end_date".into(), date(2026, 12, 22)),
                ("done".into(), CellValue::Boolean(false)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "p2".to_string(),
            parent_ref: None,
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(if zh { "阶段 2 · 开发与发布" } else { "Phase 2 · Build & Release" }.into()),
                ),
                ("status".into(), CellValue::Text(st_planned.into())),
                ("owner".into(), CellValue::Text("Sam".into())),
                ("done".into(), CellValue::Boolean(false)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "p2_1".to_string(),
            parent_ref: Some("p2".to_string()),
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(if zh { "核心功能开发与联调" } else { "Core Feature Implementation" }.into()),
                ),
                ("status".into(), CellValue::Text(st_active.into())),
                ("owner".into(), CellValue::Text("Sam".into())),
                ("start_date".into(), date(2026, 12, 21)),
                ("end_date".into(), date(2026, 12, 28)),
                ("done".into(), CellValue::Boolean(false)),
            ]),
        },
        TemplateRowSpec {
            client_ref: "p2_2".to_string(),
            parent_ref: Some("p2".to_string()),
            values: BTreeMap::from([
                (
                    "title".into(),
                    CellValue::Text(if zh { "QA 验收与正式上线" } else { "QA Verification & Launch" }.into()),
                ),
                ("status".into(), CellValue::Text(st_planned.into())),
                ("owner".into(), CellValue::Text("Mia".into())),
                ("start_date".into(), date(2026, 12, 29)),
                ("end_date".into(), date(2027, 1, 3)),
                ("done".into(), CellValue::Boolean(false)),
            ]),
        },
    ];

    let views = vec![
        TemplateViewSpec {
            name: if zh { "WBS 任务树" } else { "WBS Outline" }.to_string(),
            view_type: ViewType::TreeGrid,
            config: ViewConfig::default(),
        },
        TemplateViewSpec {
            name: if zh { "状态看板" } else { "Status Board" }.to_string(),
            view_type: ViewType::Kanban,
            config: ViewConfig {
                kanban: Some(KanbanViewConfig {
                    group_by_column: "status".to_string(),
                    card_columns: vec![
                        "owner".to_string(),
                        "progress".to_string(),
                        "end_date".to_string(),
                    ],
                    hide_empty_lanes: false,
                }),
                ..Default::default()
            },
        },
        TemplateViewSpec {
            name: if zh { "甘特排期" } else { "Timeline" }.to_string(),
            view_type: ViewType::Gantt,
            config: ViewConfig {
                gantt: Some(GanttViewConfig {
                    start_date_col: "start_date".to_string(),
                    end_date_col: Some("end_date".to_string()),
                    color_by_column: Some("status".to_string()),
                    scale: GanttScale::Week,
                }),
                ..Default::default()
            },
        },
    ];

    TemplateSpec {
        id: TemplateId::ProjectManagement,
        locale,
        title: if zh { "项目排期管理" } else { "Project Management" }.to_string(),
        description: if zh {
            "里程碑→任务树，含状态单选、起止日期与进度汇总，开箱即带看板与甘特图。"
        } else {
            "Milestone-to-task hierarchy with status, date ranges, progress rollup, Kanban, and Gantt views."
        }
        .to_string(),
        table_def,
        rows,
        views,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "native")]
    use crate::gantt::build_gantt_board;
    #[cfg(feature = "native")]
    use crate::kanban::build_kanban_board;
    #[cfg(feature = "native")]
    use crate::model::validate_batch_ops_structure;

    #[test]
    fn unique_table_name_deduplicates_with_numeric_suffixes() {
        let existing = vec!["todo_tasks", "todo_tasks_2", "INVENTORY_ITEMS"];
        assert_eq!(
            resolve_unique_table_name("project_plan", &existing),
            "project_plan"
        );
        assert_eq!(
            resolve_unique_table_name("todo_tasks", &existing),
            "todo_tasks_3"
        );
        assert_eq!(
            resolve_unique_table_name("inventory_items", &existing),
            "inventory_items_2"
        );
    }

    #[cfg(feature = "native")]
    #[test]
    fn all_templates_in_both_locales_have_valid_identifiers_acyclic_trees_and_clean_formulas() {
        let engine = FormulaEngine::new();
        for locale in [TemplateLocale::En, TemplateLocale::ZhCn] {
            let specs = all_template_specs(locale);
            assert_eq!(specs.len(), 3);
            for spec in specs {
                validate_table_name(&spec.table_def.name).expect("valid table name");
                for col in &spec.table_def.columns {
                    validate_column_name(&col.name).expect("valid column name");
                    assert!(
                        col.name
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                        "physical column `{}` must be ASCII snake_case",
                        col.name
                    );
                }

                // Validate PG batch_write_rows structural invariants (acyclic refs, valid ops).
                let ops = build_template_batch_ops(&spec);
                validate_batch_ops_structure(&ops).expect("valid batch ops");

                // Build in-memory snapshot and verify zero formula #ERRs.
                let (snap, next_id) =
                    build_demo_template_snapshot(&spec, &spec.table_def.name, 10, 1, &engine)
                        .expect("demo snapshot build & formula eval succeeds");
                assert_eq!(next_id, (spec.rows.len() as i64) + 1);
                assert_eq!(snap.rows.len(), spec.rows.len());
                assert_eq!(snap.tree.visible_rows.len(), spec.rows.len());

                for (&(row_id, col_id), val) in &snap.computed {
                    assert!(
                        !matches!(val, CellValue::Error(_)),
                        "template {:?} ({:?}) row {} col_id {} produced formula error: {:?}",
                        spec.id,
                        locale,
                        row_id,
                        col_id,
                        val
                    );
                }

                // Verify specific parent rollup semantics per template.
                match spec.id {
                    TemplateId::Todo => {
                        // Row 1 (m1) has 1 done + 1 undone child -> progress == 50.
                        assert_eq!(
                            snap.cell_value_by_name(1, "progress"),
                            &CellValue::Integer(50)
                        );
                    }
                    TemplateId::Inventory => {
                        // Row 1 (loc_a): 12*15 + 2*24.5 = 180 + 49 = 229, low_stock == true (item_2: 2 < 6).
                        assert_eq!(
                            snap.cell_value_by_name(1, "total_value"),
                            &CellValue::Integer(229)
                        );
                        assert_eq!(
                            snap.cell_value_by_name(1, "low_stock"),
                            &CellValue::Boolean(true)
                        );
                        // Row 4 (loc_b): 8*18 + 10*9.5 = 144 + 95 = 239, low_stock == false.
                        assert_eq!(
                            snap.cell_value_by_name(4, "total_value"),
                            &CellValue::Integer(239)
                        );
                        assert_eq!(
                            snap.cell_value_by_name(4, "low_stock"),
                            &CellValue::Boolean(false)
                        );
                    }
                    TemplateId::ProjectManagement => {
                        // Row 1 (p1) has 1 done + 1 undone -> progress == 50.
                        assert_eq!(
                            snap.cell_value_by_name(1, "progress"),
                            &CellValue::Integer(50)
                        );
                        // Verify Kanban & Gantt view configs pass core projection builders.
                        let kanban_view = spec
                            .views
                            .iter()
                            .find(|v| v.view_type == ViewType::Kanban)
                            .expect("project template has Kanban view");
                        let kanban_cfg = kanban_view
                            .config
                            .kanban
                            .as_ref()
                            .expect("kanban config present");
                        let board = build_kanban_board(&snap, kanban_cfg, &[]);
                        match board {
                            crate::kanban::KanbanBoardState::Ready { lanes, .. } => {
                                assert!(!lanes.is_empty(), "kanban board should generate lanes");
                            }
                            other => panic!("expected Ready KanbanBoardState, got {:?}", other),
                        }

                        let gantt_view = spec
                            .views
                            .iter()
                            .find(|v| v.view_type == ViewType::Gantt)
                            .expect("project template has Gantt view");
                        let gantt_cfg = gantt_view
                            .config
                            .gantt
                            .as_ref()
                            .expect("gantt config present");
                        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
                        let gantt = build_gantt_board(&snap, gantt_cfg, today);
                        match gantt {
                            crate::gantt::GanttBoardState::Ready { rows, .. } => {
                                assert_eq!(rows.len(), spec.rows.len());
                                assert!(
                                    rows.iter().all(|r| r.bar.date_range().is_some()),
                                    "all project milestones (rollup) and tasks should have gantt bars"
                                );
                            }
                            other => panic!("expected Ready GanttBoardState, got {:?}", other),
                        }
                    }
                }
            }
        }
    }
}
