use std::cmp::Ordering;

use chrono::NaiveDate;

use crate::model::{
    CellValue, ColType, ColumnSchema, FilterCombinator, FilterGroup, FilterOp, FilterRule, RowId,
    TableSchema, TimestampFilterRange, parse_timestamp_filter_range,
};
use crate::tree::TableSnapshot;

/// Unified emptiness check shared by structured filters and group aggregations.
/// Matches `StyleConditionOp::IsEmpty`: `Null`, blank text, and empty `MultiSelect` are empty;
/// `CellValue::Error` is NOT considered empty.
pub fn is_cell_empty(cell: &CellValue) -> bool {
    match cell {
        CellValue::Null => true,
        CellValue::Text(s) => s.trim().is_empty(),
        CellValue::MultiSelect(v) => v.is_empty(),
        CellValue::Attachments(v) => v.is_empty(),
        CellValue::Error(_) => false,
        _ => false,
    }
}

/// Operators supported by a given column type in the structured filter builder.
pub fn allowed_filter_ops(col_type: ColType) -> &'static [FilterOp] {
    match col_type {
        ColType::Text | ColType::Url | ColType::SingleSelect => &[
            FilterOp::Eq,
            FilterOp::Ne,
            FilterOp::Contains,
            FilterOp::IsEmpty,
            FilterOp::IsNotEmpty,
        ],
        ColType::MultiSelect => &[
            FilterOp::Contains,
            FilterOp::Ne,
            FilterOp::IsEmpty,
            FilterOp::IsNotEmpty,
        ],
        ColType::Attachment => &[
            FilterOp::Contains,
            FilterOp::IsEmpty,
            FilterOp::IsNotEmpty,
        ],
        ColType::Integer
        | ColType::Number
        | ColType::Date
        | ColType::CreatedAt
        | ColType::UpdatedAt => &[
            FilterOp::Eq,
            FilterOp::Ne,
            FilterOp::Gt,
            FilterOp::Gte,
            FilterOp::Lt,
            FilterOp::Lte,
            FilterOp::Between,
            FilterOp::IsEmpty,
            FilterOp::IsNotEmpty,
        ],
        ColType::Boolean => &[
            FilterOp::IsTrue,
            FilterOp::IsFalse,
            FilterOp::IsEmpty,
            FilterOp::IsNotEmpty,
        ],
        ColType::Reference => &[
            FilterOp::Eq,
            FilterOp::Ne,
            FilterOp::IsEmpty,
            FilterOp::IsNotEmpty,
        ],
        ColType::Formula => &[
            FilterOp::Eq,
            FilterOp::Ne,
            FilterOp::Contains,
            FilterOp::Gt,
            FilterOp::Gte,
            FilterOp::Lt,
            FilterOp::Lte,
            FilterOp::Between,
            FilterOp::IsEmpty,
            FilterOp::IsNotEmpty,
        ],
    }
}

pub fn default_filter_op(col_type: ColType) -> FilterOp {
    match col_type {
        ColType::Boolean => FilterOp::IsTrue,
        ColType::MultiSelect | ColType::Attachment => FilterOp::Contains,
        _ => FilterOp::Eq,
    }
}

/// Draft validation status for UI hints (incomplete or invalid draft rules are silently skipped
/// during evaluation so they never wipe the table or panic).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterRuleStatus {
    Active,
    Incomplete,
    InvalidFormat,
}

pub fn check_filter_rule_status(rule: &FilterRule, col: &ColumnSchema) -> FilterRuleStatus {
    match rule.op {
        FilterOp::IsTrue | FilterOp::IsFalse | FilterOp::IsEmpty | FilterOp::IsNotEmpty => {
            FilterRuleStatus::Active
        }
        FilterOp::Between => {
            let start_blank = is_json_blank(rule.value.as_ref());
            let end_blank = is_json_blank(rule.value_end.as_ref());
            if start_blank && end_blank {
                return FilterRuleStatus::Incomplete;
            }
            match col.col_type {
                ColType::Integer | ColType::Number => {
                    if (!start_blank && json_as_f64(rule.value.as_ref()).is_none())
                        || (!end_blank && json_as_f64(rule.value_end.as_ref()).is_none())
                    {
                        return FilterRuleStatus::InvalidFormat;
                    }
                    FilterRuleStatus::Active
                }
                ColType::Date => {
                    if (!start_blank && json_as_date(rule.value.as_ref()).is_none())
                        || (!end_blank && json_as_date(rule.value_end.as_ref()).is_none())
                    {
                        return FilterRuleStatus::InvalidFormat;
                    }
                    FilterRuleStatus::Active
                }
                ColType::CreatedAt | ColType::UpdatedAt => {
                    if (!start_blank && json_as_timestamp_range(rule.value.as_ref()).is_none())
                        || (!end_blank
                            && json_as_timestamp_range(rule.value_end.as_ref()).is_none())
                    {
                        return FilterRuleStatus::InvalidFormat;
                    }
                    FilterRuleStatus::Active
                }
                ColType::Formula => {
                    let num_ok = (start_blank || json_as_f64(rule.value.as_ref()).is_some())
                        && (end_blank || json_as_f64(rule.value_end.as_ref()).is_some());
                    let date_ok = (start_blank || json_as_date(rule.value.as_ref()).is_some())
                        && (end_blank || json_as_date(rule.value_end.as_ref()).is_some());
                    if num_ok || date_ok {
                        FilterRuleStatus::Active
                    } else {
                        FilterRuleStatus::InvalidFormat
                    }
                }
                _ => FilterRuleStatus::InvalidFormat,
            }
        }
        FilterOp::Gt | FilterOp::Gte | FilterOp::Lt | FilterOp::Lte => {
            if is_json_blank(rule.value.as_ref()) {
                return FilterRuleStatus::Incomplete;
            }
            match col.col_type {
                ColType::Integer | ColType::Number => {
                    if json_as_f64(rule.value.as_ref()).is_some() {
                        FilterRuleStatus::Active
                    } else {
                        FilterRuleStatus::InvalidFormat
                    }
                }
                ColType::Date => {
                    if json_as_date(rule.value.as_ref()).is_some() {
                        FilterRuleStatus::Active
                    } else {
                        FilterRuleStatus::InvalidFormat
                    }
                }
                ColType::CreatedAt | ColType::UpdatedAt => {
                    if json_as_timestamp_range(rule.value.as_ref()).is_some() {
                        FilterRuleStatus::Active
                    } else {
                        FilterRuleStatus::InvalidFormat
                    }
                }
                ColType::Formula => {
                    if json_as_f64(rule.value.as_ref()).is_some()
                        || json_as_date(rule.value.as_ref()).is_some()
                    {
                        FilterRuleStatus::Active
                    } else {
                        FilterRuleStatus::InvalidFormat
                    }
                }
                _ => FilterRuleStatus::InvalidFormat,
            }
        }
        FilterOp::Eq | FilterOp::Ne => {
            if is_json_blank(rule.value.as_ref()) {
                return FilterRuleStatus::Incomplete;
            }
            match col.col_type {
                ColType::Integer | ColType::Number => {
                    if json_as_f64(rule.value.as_ref()).is_some() {
                        FilterRuleStatus::Active
                    } else {
                        FilterRuleStatus::InvalidFormat
                    }
                }
                ColType::Date => {
                    if json_as_date(rule.value.as_ref()).is_some() {
                        FilterRuleStatus::Active
                    } else {
                        FilterRuleStatus::InvalidFormat
                    }
                }
                ColType::CreatedAt | ColType::UpdatedAt => {
                    if json_as_timestamp_range(rule.value.as_ref()).is_some() {
                        FilterRuleStatus::Active
                    } else {
                        FilterRuleStatus::InvalidFormat
                    }
                }
                ColType::Reference => {
                    if json_as_row_id(rule.value.as_ref()).is_some() {
                        FilterRuleStatus::Active
                    } else {
                        FilterRuleStatus::InvalidFormat
                    }
                }
                _ => FilterRuleStatus::Active,
            }
        }
        FilterOp::Contains => {
            if is_json_blank(rule.value.as_ref()) {
                FilterRuleStatus::Incomplete
            } else {
                FilterRuleStatus::Active
            }
        }
    }
}

/// Evaluate a single structured filter rule against a cell value.
/// Returns `None` if the rule is incomplete or has an invalid draft value (caller skips it).
pub fn evaluate_filter_rule(
    cell: &CellValue,
    col: &ColumnSchema,
    rule: &FilterRule,
) -> Option<bool> {
    if check_filter_rule_status(rule, col) != FilterRuleStatus::Active {
        return None;
    }

    match rule.op {
        FilterOp::IsEmpty => Some(is_cell_empty(cell)),
        FilterOp::IsNotEmpty => Some(!is_cell_empty(cell)),
        FilterOp::IsTrue => {
            if matches!(cell, CellValue::Error(_)) {
                return Some(false);
            }
            Some(matches!(cell, CellValue::Boolean(true)))
        }
        FilterOp::IsFalse => {
            if matches!(cell, CellValue::Error(_)) {
                return Some(false);
            }
            Some(matches!(cell, CellValue::Boolean(false)))
        }
        FilterOp::Contains => {
            let target = json_as_nonempty_str(rule.value.as_ref())?;
            if matches!(cell, CellValue::Null | CellValue::Error(_)) {
                return Some(false);
            }
            let needle = target.to_lowercase();
            match cell {
                CellValue::MultiSelect(items) => {
                    Some(items.iter().any(|s| s.to_lowercase().contains(&needle)))
                }
                CellValue::Attachments(items) => Some(
                    items
                        .iter()
                        .any(|a| a.filename.to_lowercase().contains(&needle)),
                ),
                other => Some(other.display_string().to_lowercase().contains(&needle)),
            }
        }
        FilterOp::Eq | FilterOp::Ne => {
            if matches!(cell, CellValue::Error(_)) {
                return Some(false);
            }
            let eq = match col.col_type {
                ColType::Integer | ColType::Number => {
                    let target = json_as_f64(rule.value.as_ref())?;
                    cell_as_f64(cell).is_some_and(|a| (a - target).abs() < 1e-9)
                }
                ColType::Date => {
                    let target = json_as_date(rule.value.as_ref())?;
                    matches!(cell, CellValue::Date(d) if *d == target)
                }
                ColType::CreatedAt | ColType::UpdatedAt => {
                    let range = json_as_timestamp_range(rule.value.as_ref())?;
                    matches!(cell, CellValue::Timestamp(dt) if *dt >= range.start && *dt <= range.end)
                }
                ColType::Reference => {
                    let target = json_as_row_id(rule.value.as_ref())?;
                    cell.as_row_id() == Some(target)
                }
                ColType::MultiSelect => {
                    let target = json_as_nonempty_str(rule.value.as_ref())?;
                    match cell {
                        CellValue::MultiSelect(items) => {
                            items.iter().any(|s| s.eq_ignore_ascii_case(&target))
                        }
                        _ => false,
                    }
                }
                ColType::Attachment => {
                    let target = json_as_nonempty_str(rule.value.as_ref())?;
                    match cell {
                        CellValue::Attachments(items) => {
                            items.iter().any(|a| a.filename.eq_ignore_ascii_case(&target))
                        }
                        _ => false,
                    }
                }
                ColType::Text | ColType::Url | ColType::SingleSelect => {
                    let target = json_as_nonempty_str(rule.value.as_ref())?;
                    match cell {
                        CellValue::Text(s) => s == &target,
                        _ => false,
                    }
                }
                ColType::Boolean => {
                    let target = json_as_nonempty_str(rule.value.as_ref())?;
                    match cell {
                        CellValue::Boolean(b) => {
                            (*b && target.eq_ignore_ascii_case("true"))
                                || (!*b && target.eq_ignore_ascii_case("false"))
                        }
                        _ => false,
                    }
                }
                ColType::Formula => {
                    if let (Some(a), Some(b)) =
                        (cell_as_f64(cell), json_as_f64(rule.value.as_ref()))
                    {
                        (a - b).abs() < 1e-9
                    } else if let (CellValue::Date(d), Some(b)) =
                        (cell, json_as_date(rule.value.as_ref()))
                    {
                        *d == b
                    } else {
                        let target = json_as_nonempty_str(rule.value.as_ref())?;
                        match cell {
                            CellValue::Null => false,
                            CellValue::Text(s) => s == &target,
                            CellValue::MultiSelect(items) => {
                                items.iter().any(|s| s.eq_ignore_ascii_case(&target))
                            }
                            other => other.display_string() == target,
                        }
                    }
                }
            };
            Some(if rule.op == FilterOp::Eq { eq } else { !eq })
        }
        FilterOp::Gt | FilterOp::Gte | FilterOp::Lt | FilterOp::Lte => {
            if matches!(cell, CellValue::Error(_)) {
                return Some(false);
            }
            let ord = match col.col_type {
                ColType::Integer | ColType::Number => {
                    let target = json_as_f64(rule.value.as_ref())?;
                    cell_as_f64(cell).and_then(|a| a.partial_cmp(&target))
                }
                ColType::Date => {
                    let target = json_as_date(rule.value.as_ref())?;
                    match cell {
                        CellValue::Date(d) => Some(d.cmp(&target)),
                        _ => None,
                    }
                }
                ColType::CreatedAt | ColType::UpdatedAt => {
                    let range = json_as_timestamp_range(rule.value.as_ref())?;
                    let matched = match (cell, rule.op) {
                        (CellValue::Timestamp(dt), FilterOp::Gt) => *dt > range.end,
                        (CellValue::Timestamp(dt), FilterOp::Gte) => *dt >= range.start,
                        (CellValue::Timestamp(dt), FilterOp::Lt) => *dt < range.start,
                        (CellValue::Timestamp(dt), FilterOp::Lte) => *dt <= range.end,
                        _ => false,
                    };
                    return Some(matched);
                }
                ColType::Formula => {
                    if let Some(target) = json_as_f64(rule.value.as_ref()) {
                        cell_as_f64(cell).and_then(|a| a.partial_cmp(&target))
                    } else {
                        let target = json_as_date(rule.value.as_ref())?;
                        match cell {
                            CellValue::Date(d) => Some(d.cmp(&target)),
                            _ => None,
                        }
                    }
                }
                _ => return None,
            };
            let matched = matches!(
                (ord, rule.op),
                (Some(Ordering::Greater), FilterOp::Gt)
                    | (Some(Ordering::Greater | Ordering::Equal), FilterOp::Gte)
                    | (Some(Ordering::Less), FilterOp::Lt)
                    | (Some(Ordering::Less | Ordering::Equal), FilterOp::Lte)
            );
            Some(matched)
        }
        FilterOp::Between => {
            if matches!(cell, CellValue::Error(_)) {
                return Some(false);
            }
            let start_blank = is_json_blank(rule.value.as_ref());
            let end_blank = is_json_blank(rule.value_end.as_ref());
            if start_blank && end_blank {
                return None;
            }
            match col.col_type {
                ColType::Integer | ColType::Number => {
                    let lo = if start_blank {
                        None
                    } else {
                        Some(json_as_f64(rule.value.as_ref())?)
                    };
                    let hi = if end_blank {
                        None
                    } else {
                        Some(json_as_f64(rule.value_end.as_ref())?)
                    };
                    Some(
                        cell_as_f64(cell).is_some_and(|v| {
                            lo.is_none_or(|a| v >= a) && hi.is_none_or(|b| v <= b)
                        }),
                    )
                }
                ColType::Date => {
                    let lo = if start_blank {
                        None
                    } else {
                        Some(json_as_date(rule.value.as_ref())?)
                    };
                    let hi = if end_blank {
                        None
                    } else {
                        Some(json_as_date(rule.value_end.as_ref())?)
                    };
                    Some(match cell {
                        CellValue::Date(d) => {
                            lo.is_none_or(|a| *d >= a) && hi.is_none_or(|b| *d <= b)
                        }
                        _ => false,
                    })
                }
                ColType::CreatedAt | ColType::UpdatedAt => {
                    let lo = if start_blank {
                        None
                    } else {
                        Some(json_as_timestamp_range(rule.value.as_ref())?)
                    };
                    let hi = if end_blank {
                        None
                    } else {
                        Some(json_as_timestamp_range(rule.value_end.as_ref())?)
                    };
                    Some(match cell {
                        CellValue::Timestamp(dt) => {
                            lo.is_none_or(|a| *dt >= a.start) && hi.is_none_or(|b| *dt <= b.end)
                        }
                        _ => false,
                    })
                }
                ColType::Formula => {
                    let num_lo = if start_blank {
                        Ok(None)
                    } else {
                        json_as_f64(rule.value.as_ref()).map(Some).ok_or(())
                    };
                    let num_hi = if end_blank {
                        Ok(None)
                    } else {
                        json_as_f64(rule.value_end.as_ref()).map(Some).ok_or(())
                    };
                    if let (Ok(lo), Ok(hi)) = (num_lo, num_hi) {
                        return Some(cell_as_f64(cell).is_some_and(|v| {
                            lo.is_none_or(|a| v >= a) && hi.is_none_or(|b| v <= b)
                        }));
                    }
                    let date_lo = if start_blank {
                        None
                    } else {
                        Some(json_as_date(rule.value.as_ref())?)
                    };
                    let date_hi = if end_blank {
                        None
                    } else {
                        Some(json_as_date(rule.value_end.as_ref())?)
                    };
                    Some(match cell {
                        CellValue::Date(d) => {
                            date_lo.is_none_or(|a| *d >= a) && date_hi.is_none_or(|b| *d <= b)
                        }
                        _ => false,
                    })
                }
                _ => None,
            }
        }
    }
}

/// Evaluate a structured `FilterGroup` on a row in `snapshot`.
/// Rules targeting deleted columns or containing incomplete/invalid draft values are silently skipped.
/// If no evaluable rules remain, returns `true`.
pub fn evaluate_filter_group(
    snapshot: &TableSnapshot,
    row_id: RowId,
    group: &FilterGroup,
) -> bool {
    match group.combinator {
        FilterCombinator::And => {
            for rule in &group.rules {
                let Some(col) = snapshot.schema.column_by_name(&rule.column) else {
                    continue;
                };
                let cell = snapshot.cell_value(row_id, col);
                if let Some(matched) = evaluate_filter_rule(cell, col, rule)
                    && !matched
                {
                    return false;
                }
            }
            true
        }
        FilterCombinator::Or => {
            let mut evaluated_any = false;
            for rule in &group.rules {
                let Some(col) = snapshot.schema.column_by_name(&rule.column) else {
                    continue;
                };
                let cell = snapshot.cell_value(row_id, col);
                if let Some(matched) = evaluate_filter_rule(cell, col, rule) {
                    evaluated_any = true;
                    if matched {
                        return true;
                    }
                }
            }
            !evaluated_any
        }
    }
}

/// Count how many rules in `group` are active (target an existing column and are evaluable).
pub fn count_active_filter_rules(schema: &TableSchema, group: &FilterGroup) -> usize {
    group
        .rules
        .iter()
        .filter(|rule| {
            schema
                .column_by_name(&rule.column)
                .is_some_and(|col| check_filter_rule_status(rule, col) == FilterRuleStatus::Active)
        })
        .count()
}

/// Returns true if any active rule in `group` references a formula column.
pub fn has_formula_filter_rule(schema: &TableSchema, group: &FilterGroup) -> bool {
    group.rules.iter().any(|rule| {
        schema.column_by_name(&rule.column).is_some_and(|col| {
            col.is_formula && check_filter_rule_status(rule, col) == FilterRuleStatus::Active
        })
    })
}

pub(crate) fn cell_as_f64(cell: &CellValue) -> Option<f64> {
    match cell {
        CellValue::Integer(i) => Some(*i as f64),
        CellValue::Number(n) if n.is_finite() => Some(*n),
        _ => None,
    }
}

fn is_json_blank(v: Option<&serde_json::Value>) -> bool {
    match v {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(s)) => s.trim().is_empty(),
        _ => false,
    }
}

fn json_as_nonempty_str(v: Option<&serde_json::Value>) -> Option<String> {
    match v? {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn json_as_f64(v: Option<&serde_json::Value>) -> Option<f64> {
    match v? {
        serde_json::Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
        _ => None,
    }
}

fn json_as_date(v: Option<&serde_json::Value>) -> Option<NaiveDate> {
    match v? {
        serde_json::Value::String(s) => NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok(),
        _ => None,
    }
}

fn json_as_timestamp_range(v: Option<&serde_json::Value>) -> Option<TimestampFilterRange> {
    match v? {
        serde_json::Value::String(s) => parse_timestamp_filter_range(s),
        _ => None,
    }
}

fn json_as_row_id(v: Option<&serde_json::Value>) -> Option<RowId> {
    match v? {
        serde_json::Value::Number(n) => n.as_i64(),
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::{NaiveDate, Utc};
    use serde_json::json;

    use super::*;
    use crate::import_export::{DataFileFormat, ExportOptions, ExportScope, export_snapshot_to_bytes};
    use crate::model::{
        ColumnOptions, FormulaError, GroupAggOp, GroupByConfig, RowData, SelectOption, ViewConfig,
    };
    use crate::tree::{DisplayRow, GroupAggValue};

    #[allow(clippy::too_many_arguments)]
    fn make_col(
        id: i64,
        name: &str,
        display_name: &str,
        col_type: ColType,
        is_formula: bool,
        formula_expr: Option<&str>,
        options: ColumnOptions,
        position: i32,
    ) -> ColumnSchema {
        ColumnSchema {
            id,
            table_id: 1,
            name: name.into(),
            display_name: display_name.into(),
            col_type,
            is_formula,
            formula_expr: formula_expr.map(str::to_string),
            formula_version: 0,
            options,
            position,
            width_px: 120.0,
        }
    }

    fn rich_schema(tree_enabled: bool) -> TableSchema {
        TableSchema {
            id: 1,
            name: "tasks".into(),
            display_name: "Tasks".into(),
            tree_enabled,
            primary_col_id: Some(1),
            columns: vec![
                make_col(1, "title", "Title", ColType::Text, false, None, ColumnOptions::default(), 0),
                make_col(
                    2,
                    "status",
                    "Status",
                    ColType::SingleSelect,
                    false,
                    None,
                    ColumnOptions {
                        choices: vec![
                            SelectOption::new("Todo", Some("slate")),
                            SelectOption::new("Doing", Some("blue")),
                            SelectOption::new("Done", Some("green")),
                            SelectOption::new("Not Done", Some("red")),
                        ],
                        ..Default::default()
                    },
                    1,
                ),
                make_col(
                    3,
                    "tags",
                    "Tags",
                    ColType::MultiSelect,
                    false,
                    None,
                    ColumnOptions {
                        choices: vec![
                            SelectOption::new("urgent", Some("red")),
                            SelectOption::new("backend", Some("blue")),
                        ],
                        ..Default::default()
                    },
                    2,
                ),
                make_col(4, "hours", "Hours", ColType::Number, false, None, ColumnOptions::default(), 3),
                make_col(5, "due", "Due", ColType::Date, false, None, ColumnOptions::default(), 4),
                make_col(6, "archived", "Archived", ColType::Boolean, false, None, ColumnOptions::default(), 5),
                make_col(
                    7,
                    "owner_ref",
                    "Owner",
                    ColType::Reference,
                    false,
                    None,
                    ColumnOptions {
                        ref_table: Some("users".into()),
                        ..Default::default()
                    },
                    6,
                ),
                make_col(
                    8,
                    "score",
                    "Score",
                    ColType::Formula,
                    true,
                    Some("row.hours * 2"),
                    ColumnOptions::default(),
                    7,
                ),
            ],
        }
    }

    fn make_row(id: RowId, parent_id: Option<RowId>, values: Vec<(&str, CellValue)>) -> RowData {
        let mut map = BTreeMap::new();
        for (k, v) in values {
            map.insert(k.to_string(), v);
        }
        RowData {
            id,
            parent_id,
            sort_order: (id as f64) * 1000.0,
            row_version: 1,
            values: map,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn sample_rich_snapshot(tree_enabled: bool) -> TableSnapshot {
        let rows = vec![
            make_row(
                1,
                None,
                vec![
                    ("title", CellValue::Text("Parent Epic".into())),
                    ("status", CellValue::Text("Done".into())),
                    ("tags", CellValue::MultiSelect(vec!["backend".into()])),
                    ("hours", CellValue::Number(10.0)),
                    (
                        "due",
                        CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap()),
                    ),
                    ("archived", CellValue::Boolean(false)),
                    ("owner_ref", CellValue::Integer(101)),
                ],
            ),
            make_row(
                2,
                Some(1),
                vec![
                    ("title", CellValue::Text("Child Task".into())),
                    ("status", CellValue::Text("Not Done".into())),
                    (
                        "tags",
                        CellValue::MultiSelect(vec!["urgent".into(), "backend".into()]),
                    ),
                    ("hours", CellValue::Number(5.0)),
                    (
                        "due",
                        CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 20).unwrap()),
                    ),
                    ("archived", CellValue::Boolean(true)),
                    ("owner_ref", CellValue::Integer(102)),
                ],
            ),
            make_row(
                3,
                None,
                vec![
                    ("title", CellValue::Text("Legacy Item".into())),
                    ("status", CellValue::Text("CustomLegacy".into())),
                    ("tags", CellValue::MultiSelect(vec![])),
                    ("hours", CellValue::Null),
                    ("due", CellValue::Null),
                    ("archived", CellValue::Null),
                    ("owner_ref", CellValue::Null),
                ],
            ),
            make_row(
                4,
                None,
                vec![
                    ("title", CellValue::Text("Uncategorized Task".into())),
                    ("status", CellValue::Null),
                    ("hours", CellValue::Number(20.0)),
                ],
            ),
        ];
        let mut snap = TableSnapshot::new(rich_schema(tree_enabled), rows);
        snap.computed.insert((1, 8), CellValue::Number(20.0));
        snap.computed.insert((2, 8), CellValue::Number(10.0));
        snap.computed.insert(
            (3, 8),
            CellValue::Error(FormulaError::Runtime("div by zero".into())),
        );
        snap.computed.insert((4, 8), CellValue::Number(40.0));
        snap
    }

    #[test]
    fn structured_filters_cover_all_column_types_and_formula_errors() {
        let mut snap = sample_rich_snapshot(false);

        // SingleSelect exact Eq distinguishes "Done" from "Not Done"
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "status".into(),
                op: FilterOp::Eq,
                value: Some(json!("Done")),
                value_end: None,
            }],
        }));
        assert_eq!(snap.matched_row_ids, vec![1]);

        // MultiSelect Contains + IsEmpty
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "tags".into(),
                op: FilterOp::Contains,
                value: Some(json!("urgent")),
                value_end: None,
            }],
        }));
        assert_eq!(snap.matched_row_ids, vec![2]);

        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "tags".into(),
                op: FilterOp::IsEmpty,
                value: None,
                value_end: None,
            }],
        }));
        assert_eq!(snap.matched_row_ids, vec![3, 4]);

        // Numeric Between (both bounds and single-sided)
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "hours".into(),
                op: FilterOp::Between,
                value: Some(json!(5)),
                value_end: Some(json!(10)),
            }],
        }));
        assert_eq!(snap.matched_row_ids, vec![1, 2]);

        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "hours".into(),
                op: FilterOp::Between,
                value: Some(json!(10)),
                value_end: None,
            }],
        }));
        assert_eq!(snap.matched_row_ids, vec![1, 4]);

        // Date Between
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "due".into(),
                op: FilterOp::Between,
                value: Some(json!("2026-12-01")),
                value_end: Some(json!("2026-12-15")),
            }],
        }));
        assert_eq!(snap.matched_row_ids, vec![1]);

        // Boolean IsTrue / IsFalse
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "archived".into(),
                op: FilterOp::IsTrue,
                value: None,
                value_end: None,
            }],
        }));
        assert_eq!(snap.matched_row_ids, vec![2]);

        // Reference Eq
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "owner_ref".into(),
                op: FilterOp::Eq,
                value: Some(json!(101)),
                value_end: None,
            }],
        }));
        assert_eq!(snap.matched_row_ids, vec![1]);

        // Formula: CellValue::Error (row 3) never matches positive comparisons and is NOT is_empty
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "score".into(),
                op: FilterOp::Gte,
                value: Some(json!(20)),
                value_end: None,
            }],
        }));
        assert_eq!(snap.matched_row_ids, vec![1, 4]);

        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "score".into(),
                op: FilterOp::IsEmpty,
                value: None,
                value_end: None,
            }],
        }));
        assert!(snap.matched_row_ids.is_empty());
    }

    #[test]
    fn or_combinator_and_text_query_intersection_and_tree_ancestors() {
        let mut snap = sample_rich_snapshot(true);

        // OR: status == "Not Done" OR hours >= 20 -> matches row 2 and row 4.
        // On TreeGrid, row 1 is kept as dimmed context ancestor for child row 2.
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::Or,
            rules: vec![
                FilterRule {
                    column: "status".into(),
                    op: FilterOp::Eq,
                    value: Some(json!("Not Done")),
                    value_end: None,
                },
                FilterRule {
                    column: "hours".into(),
                    op: FilterOp::Gte,
                    value: Some(json!(20)),
                    value_end: None,
                },
            ],
        }));
        let vis_ids: Vec<(RowId, bool)> = snap
            .tree
            .visible_rows
            .iter()
            .map(|v| (v.row_id, v.is_context_ancestor))
            .collect();
        assert_eq!(vis_ids, vec![(1, true), (2, false), (4, false)]);

        // Intersect with full-text query "child" -> only row 2 matches (with row 1 as ancestor).
        snap.set_filter("child");
        let vis_ids: Vec<(RowId, bool)> = snap
            .tree
            .visible_rows
            .iter()
            .map(|v| (v.row_id, v.is_context_ancestor))
            .collect();
        assert_eq!(vis_ids, vec![(1, true), (2, false)]);
    }

    #[test]
    fn incomplete_invalid_and_deleted_column_rules_are_silently_skipped() {
        let mut snap = sample_rich_snapshot(false);
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![
                FilterRule {
                    column: "hours".into(),
                    op: FilterOp::Gt,
                    value: Some(json!("not-a-number")),
                    value_end: None,
                },
                FilterRule {
                    column: "deleted_col".into(),
                    op: FilterOp::Eq,
                    value: Some(json!("foo")),
                    value_end: None,
                },
                FilterRule {
                    column: "title".into(),
                    op: FilterOp::Contains,
                    value: Some(json!("   ")),
                    value_end: None,
                },
            ],
        }));
        assert_eq!(snap.matched_row_ids.len(), 4);
    }

    #[test]
    fn group_by_ordering_subtotals_collapse_and_1a_tree_restore() {
        let mut snap = sample_rich_snapshot(true);
        assert!(snap.is_tree_view());
        let orig_expanded = snap.tree.expanded.clone();

        let mut aggs = BTreeMap::new();
        aggs.insert("hours".into(), GroupAggOp::Sum);
        aggs.insert("score".into(), GroupAggOp::Avg);
        aggs.insert("title".into(), GroupAggOp::CountNonEmpty);

        snap.set_group_by(Some(GroupByConfig {
            column: "status".into(),
            aggregations: aggs,
        }));

        // 1A: tree_enabled preserved, is_tree_view temporarily false while grouped
        assert!(snap.schema.tree_enabled);
        assert!(snap.is_grouped());
        assert!(!snap.is_tree_view());

        // Expected group order: Done (1 row), Not Done (1 row), CustomLegacy (1 row), Uncategorized (1 row).
        // Empty defined choices ("Todo", "Doing") are hidden.
        let headers: Vec<&crate::tree::GroupHeaderRow> = snap
            .display_rows
            .iter()
            .filter_map(|dr| match dr {
                DisplayRow::GroupHeader(h) => Some(h),
                DisplayRow::Data(_) => None,
            })
            .collect();
        let keys: Vec<Option<&str>> = headers.iter().map(|h| h.key.as_deref()).collect();
        assert_eq!(
            keys,
            vec![Some("Done"), Some("Not Done"), Some("CustomLegacy"), None]
        );

        // Verify subtotals: Done has hours=10, score=20; CustomLegacy has hours=Null, score=#ERR -> Empty!
        assert_eq!(
            headers[0].aggregates.get("hours"),
            Some(&GroupAggValue::Sum(10.0))
        );
        assert_eq!(
            headers[0].aggregates.get("score"),
            Some(&GroupAggValue::Avg(20.0))
        );
        assert_eq!(
            headers[0].aggregates.get("title"),
            Some(&GroupAggValue::Count(1))
        );
        assert_eq!(
            headers[2].aggregates.get("hours"),
            Some(&GroupAggValue::Empty)
        );
        assert_eq!(
            headers[2].aggregates.get("score"),
            Some(&GroupAggValue::Empty)
        );

        // Group header index returns None from data_row_at
        assert!(snap.data_row_at(0).is_none());
        assert_eq!(snap.data_row_at(1).map(|v| v.row_id), Some(1));

        // Collapse "Done" group -> hides row 1 from display_rows & visible_rows, but matched_row_ids & export still contain it
        snap.toggle_group_collapsed(&Some("Done".into()));
        assert_eq!(snap.tree.visible_rows.len(), 3);
        assert_eq!(snap.matched_row_ids.len(), 4);
        assert_eq!(snap.display_rows.len(), 4 + 3);

        let exported = export_snapshot_to_bytes(
            &snap,
            &ExportOptions {
                format: DataFileFormat::Json,
                scope: ExportScope::CurrentView,
                include_formulas: true,
                include_hierarchy: false,
                exclude_hidden_columns: false,
                visible_columns: Vec::new(),
                utf8_bom: false,
            },
        )
        .unwrap();
        assert_eq!(exported.row_count, 4);

        // Collapse all / expand all
        snap.collapse_all();
        assert_eq!(snap.tree.visible_rows.len(), 0);
        assert_eq!(snap.display_rows.len(), 4);
        snap.expand_all();
        assert_eq!(snap.tree.visible_rows.len(), 4);

        // Clear group_by -> restores tree view and expanded state
        snap.set_group_by(None);
        assert!(snap.is_tree_view());
        assert_eq!(snap.tree.expanded, orig_expanded);
    }

    #[test]
    fn group_by_schema_drift_falls_back_gracefully() {
        let mut snap = sample_rich_snapshot(false);
        snap.set_group_by(Some(GroupByConfig {
            column: "status".into(),
            aggregations: BTreeMap::new(),
        }));
        assert!(snap.is_grouped());

        // Drop the grouped column -> silently falls back to ungrouped without panic
        snap.drop_column_local("status").unwrap();
        assert!(!snap.is_grouped());
        assert_eq!(snap.display_rows.len(), 4);
    }

    #[test]
    fn view_config_legacy_json_and_extra_keys_round_trip() {
        // Legacy ViewConfig without filters/group_by
        let legacy_json = json!({
            "filter_query": "urgent",
            "hidden_columns": ["tags"]
        });
        let cfg: ViewConfig = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(cfg.filter_query, "urgent");
        assert!(cfg.filters.is_none());
        assert!(cfg.group_by.is_none());
        assert!(cfg.extra.is_empty());

        // Sibling P1-3a `kanban` + future unknown key preserved alongside `filters` & `group_by`
        let with_kanban = json!({
            "filter_query": "",
            "kanban": { "group_by_column": "status", "card_columns": ["title"], "hide_empty_lanes": true },
            "future_view": { "zoom": "month" },
            "filters": {
                "combinator": "or",
                "rules": [{ "column": "status", "op": "eq", "value": "Done" }]
            },
            "group_by": {
                "column": "status",
                "aggregations": { "hours": "sum" }
            }
        });
        let parsed: ViewConfig = serde_json::from_value(with_kanban).unwrap();
        assert_eq!(
            parsed.kanban.as_ref().map(|k| k.group_by_column.as_str()),
            Some("status")
        );
        assert!(parsed.extra.contains_key("future_view"));
        assert!(parsed.filters.is_some());
        assert!(parsed.group_by.is_some());

        let serialized = serde_json::to_value(&parsed).unwrap();
        assert_eq!(serialized["kanban"]["group_by_column"], json!("status"));
        assert_eq!(serialized["future_view"]["zoom"], json!("month"));
        assert_eq!(serialized["filters"]["combinator"], json!("or"));
        assert_eq!(serialized["group_by"]["aggregations"]["hours"], json!("sum"));
    }
}
