//! Pure domain logic for built-in pluggable Dock widgets:
//! - Workspace widget configuration persisted under reserved key `"__widgets_v1"`
//! - Chart aggregation over visible filtered data rows

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::model::{CellValue, ColType, ColumnSchema, RowData, SelectOption, TableSchema};
use crate::tree::{DisplayRow, TableSnapshot};

/// Reserved `teabloom_meta.pages.name` key for widget settings.
/// Physically isolated from `"default"` so `reset_dock_layout` never wipes widget data.
pub const WORKSPACE_WIDGETS_LAYOUT_NAME: &str = "__widgets_v1";

/// Maximum top categories shown in a chart before folding the tail into "Other".
pub const CHART_MAX_BARS: usize = 10;

// ---------------------------------------------------------------------------
// Persisted Configuration (`__widgets_v1`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChartMetric {
    #[default]
    Count,
    Sum,
    Avg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChartOrientation {
    #[default]
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ChartWidgetConfig {
    #[serde(default)]
    pub group_column: Option<String>,
    #[serde(default)]
    pub metric: ChartMetric,
    #[serde(default)]
    pub value_column: Option<String>,
    #[serde(default)]
    pub orientation: ChartOrientation,
}

fn default_widgets_config_version() -> u32 {
    1
}

/// Top-level JSONB payload stored in `teabloom_meta.pages` under `"__widgets_v1"`.
/// Unknown or retired fields (such as legacy `notes`, `inventory_alerts`, or `inventory_alert`)
/// are silently ignored by serde for backward and forward compatibility.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceWidgetsConfig {
    #[serde(default = "default_widgets_config_version")]
    pub version: u32,
    #[serde(default)]
    pub charts: BTreeMap<String, ChartWidgetConfig>,
}

impl Default for WorkspaceWidgetsConfig {
    fn default() -> Self {
        Self {
            version: 1,
            charts: BTreeMap::new(),
        }
    }
}

impl WorkspaceWidgetsConfig {
    /// Parse from JSONB value, tolerating missing, legacy, or unknown fields and falling back
    /// to defaults on invalid payloads.
    pub fn from_json_value(value: serde_json::Value) -> Self {
        serde_json::from_value(value).unwrap_or_default()
    }

    pub fn chart_for(&self, table: &str) -> ChartWidgetConfig {
        self.charts.get(table).cloned().unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Chart Widget Domain Aggregation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ChartBar {
    pub key: Option<String>,
    pub label: String,
    pub value: f64,
    pub count: usize,
    pub share: f64,
    pub option: Option<SelectOption>,
    pub is_other: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChartAggregation {
    pub group_column: String,
    pub group_display_name: String,
    pub metric: ChartMetric,
    pub value_column: Option<String>,
    pub value_display_name: Option<String>,
    pub value_unit: Option<String>,
    pub bars: Vec<ChartBar>,
    pub max_value: f64,
    pub total_value: f64,
    pub total_rows: usize,
    pub skipped_values: usize,
}

/// Columns eligible as chart grouping dimensions (SingleSelect first, then Text/Boolean/Date/Integer).
pub fn available_chart_group_columns(schema: &TableSchema) -> Vec<&ColumnSchema> {
    let mut single_selects = Vec::new();
    let mut others = Vec::new();
    for col in &schema.columns {
        match col.col_type {
            ColType::SingleSelect => single_selects.push(col),
            ColType::Text | ColType::Boolean | ColType::Date | ColType::Integer => {
                others.push(col);
            }
            _ => {}
        }
    }
    single_selects.extend(others);
    single_selects
}

/// Default group column: first `SingleSelect`, falling back to first `Text`, then `Boolean`, then any eligible.
pub fn default_chart_group_column(schema: &TableSchema) -> Option<&ColumnSchema> {
    schema
        .columns
        .iter()
        .find(|c| c.col_type == ColType::SingleSelect)
        .or_else(|| schema.columns.iter().find(|c| c.col_type == ColType::Text))
        .or_else(|| {
            schema
                .columns
                .iter()
                .find(|c| c.col_type == ColType::Boolean)
        })
        .or_else(|| available_chart_group_columns(schema).into_iter().next())
}

/// Columns eligible as numeric metric targets (`Number`, `Integer`, or `Formula`).
pub fn available_chart_value_columns(schema: &TableSchema) -> Vec<&ColumnSchema> {
    schema
        .columns
        .iter()
        .filter(|c| matches!(c.col_type, ColType::Number | ColType::Integer | ColType::Formula))
        .collect()
}

/// Default value column: first `Number` or `Integer`, falling back to first `Formula`.
pub fn default_chart_value_column(schema: &TableSchema) -> Option<&ColumnSchema> {
    schema
        .columns
        .iter()
        .find(|c| matches!(c.col_type, ColType::Number | ColType::Integer))
        .or_else(|| schema.columns.iter().find(|c| c.col_type == ColType::Formula))
}

fn cell_for_row<'a>(
    snapshot: &'a TableSnapshot,
    row: &'a RowData,
    col: &ColumnSchema,
) -> Option<&'a CellValue> {
    if col.is_formula || col.col_type == ColType::Formula {
        snapshot.computed.get(&(row.id, col.id))
    } else {
        row.values.get(&col.name)
    }
}

fn cell_numeric_value(cell: Option<&CellValue>) -> Option<f64> {
    match cell? {
        CellValue::Number(v) if v.is_finite() => Some(*v),
        CellValue::Integer(v) => Some(*v as f64),
        CellValue::Error(_) | CellValue::Null => None,
        _ => None,
    }
}

fn group_key_for_cell(cell: Option<&CellValue>) -> Option<String> {
    match cell? {
        CellValue::Null | CellValue::Error(_) => None,
        CellValue::Text(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        CellValue::Boolean(b) => Some(if *b { "true" } else { "false" }.to_string()),
        CellValue::Integer(i) => Some(i.to_string()),
        CellValue::Number(n) if n.is_finite() => Some(format_compact_number(*n)),
        CellValue::Date(d) => Some(d.format("%Y-%m-%d").to_string()),
        CellValue::Timestamp(ts) => Some(ts.format("%Y-%m-%d").to_string()),
        CellValue::MultiSelect(items) => {
            if items.is_empty() {
                None
            } else {
                Some(items.join(", "))
            }
        }
        CellValue::Attachments(items) => {
            if items.is_empty() {
                None
            } else {
                Some(
                    items
                        .iter()
                        .map(|a| a.filename.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                )
            }
        }
        CellValue::Number(_) => None,
    }
}

/// Format a float cleanly for UI labels (no trailing `.0`, max 2 decimal places).
pub fn format_compact_number(v: f64) -> String {
    if !v.is_finite() {
        return "—".to_string();
    }
    if (v - v.round()).abs() < 1e-6 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Aggregate visible filtered data rows of `snapshot` into chart bars.
/// Skips `DisplayRow::GroupHeader` rows and dimmed filter context ancestors.
pub fn compute_chart_aggregation(
    snapshot: &TableSnapshot,
    config: &ChartWidgetConfig,
    uncategorized_label: &str,
    other_label: &str,
) -> Option<ChartAggregation> {
    let group_col = config
        .group_column
        .as_deref()
        .and_then(|name| snapshot.schema.column_by_name(name))
        .or_else(|| default_chart_group_column(&snapshot.schema))?;

    let metric = config.metric;
    let value_col = match metric {
        ChartMetric::Count => None,
        ChartMetric::Sum | ChartMetric::Avg => config
            .value_column
            .as_deref()
            .and_then(|name| snapshot.schema.column_by_name(name))
            .filter(|c| matches!(c.col_type, ColType::Number | ColType::Integer | ColType::Formula))
            .or_else(|| default_chart_value_column(&snapshot.schema)),
    };

    // If Sum/Avg requested but table has no numeric/formula column, fall back to Count.
    let effective_metric = if matches!(metric, ChartMetric::Sum | ChartMetric::Avg)
        && value_col.is_none()
    {
        ChartMetric::Count
    } else {
        metric
    };

    let option_map: HashMap<&str, SelectOption> = if group_col.col_type == ColType::SingleSelect {
        group_col
            .options
            .choices
            .iter()
            .map(|o| (o.value.as_str(), o.clone()))
            .collect()
    } else {
        HashMap::new()
    };

    // key -> (sum, valid_count)
    let mut buckets: HashMap<Option<String>, (f64, usize)> = HashMap::new();
    let mut total_rows = 0usize;
    let mut skipped_values = 0usize;

    for display_row in &snapshot.display_rows {
        let DisplayRow::Data(vis) = display_row else {
            continue;
        };
        if vis.is_context_ancestor {
            continue;
        }
        let Some(row) = snapshot.row(vis.row_id) else {
            continue;
        };
        total_rows += 1;

        let group_key = group_key_for_cell(cell_for_row(snapshot, row, group_col));

        match effective_metric {
            ChartMetric::Count => {
                let entry = buckets.entry(group_key).or_insert((0.0, 0));
                entry.0 += 1.0;
                entry.1 += 1;
            }
            ChartMetric::Sum | ChartMetric::Avg => {
                let vcol = value_col.expect("checked above");
                if let Some(num) = cell_numeric_value(cell_for_row(snapshot, row, vcol)) {
                    let entry = buckets.entry(group_key).or_insert((0.0, 0));
                    entry.0 += num;
                    entry.1 += 1;
                } else {
                    skipped_values += 1;
                }
            }
        }
    }

    struct RawBucket {
        key: Option<String>,
        label: String,
        sum: f64,
        count: usize,
        value: f64,
        option: Option<SelectOption>,
    }

    let mut raw: Vec<RawBucket> = buckets
        .into_iter()
        .filter(|(_, (_, cnt))| *cnt > 0)
        .map(|(key, (sum, count))| {
            let label = match &key {
                Some(k) => k.clone(),
                None => uncategorized_label.to_string(),
            };
            let option = key
                .as_deref()
                .and_then(|k| option_map.get(k).cloned());
            let value = match effective_metric {
                ChartMetric::Count => count as f64,
                ChartMetric::Sum => sum,
                ChartMetric::Avg => sum / count as f64,
            };
            RawBucket {
                key,
                label,
                sum,
                count,
                value,
                option,
            }
        })
        .collect();

    // Sort descending by value, tie-break by label ascending for determinism.
    raw.sort_by(|a, b| {
        b.value
            .total_cmp(&a.value)
            .then_with(|| a.label.cmp(&b.label))
    });

    // Fold tail beyond CHART_MAX_BARS into "Other".
    let mut final_bars: Vec<ChartBar> = Vec::with_capacity(raw.len().min(CHART_MAX_BARS + 1));
    if raw.len() > CHART_MAX_BARS {
        let tail = raw.split_off(CHART_MAX_BARS);
        for b in raw {
            final_bars.push(ChartBar {
                key: b.key,
                label: b.label,
                value: b.value,
                count: b.count,
                share: 0.0,
                option: b.option,
                is_other: false,
            });
        }
        let other_sum: f64 = tail.iter().map(|b| b.sum).sum();
        let other_count: usize = tail.iter().map(|b| b.count).sum();
        let other_value = match effective_metric {
            ChartMetric::Count => other_count as f64,
            ChartMetric::Sum => other_sum,
            ChartMetric::Avg => {
                if other_count > 0 {
                    other_sum / other_count as f64
                } else {
                    0.0
                }
            }
        };
        final_bars.push(ChartBar {
            key: None,
            label: other_label.to_string(),
            value: other_value,
            count: other_count,
            share: 0.0,
            option: None,
            is_other: true,
        });
    } else {
        for b in raw {
            final_bars.push(ChartBar {
                key: b.key,
                label: b.label,
                value: b.value,
                count: b.count,
                share: 0.0,
                option: b.option,
                is_other: false,
            });
        }
    }

    let total_positive: f64 = final_bars.iter().map(|b| b.value.max(0.0)).sum();
    let total_value: f64 = final_bars.iter().map(|b| b.value).sum();
    let max_value = final_bars
        .iter()
        .map(|b| b.value.abs())
        .fold(0.0_f64, f64::max);

    for bar in &mut final_bars {
        bar.share = if total_positive > 0.0 && bar.value > 0.0 {
            (bar.value / total_positive) * 100.0
        } else {
            0.0
        };
    }

    Some(ChartAggregation {
        group_column: group_col.name.clone(),
        group_display_name: group_col.display_name.clone(),
        metric: effective_metric,
        value_column: value_col.map(|c| c.name.clone()),
        value_display_name: value_col.map(|c| c.display_name.clone()),
        value_unit: value_col.and_then(|c| c.options.unit.clone()),
        bars: final_bars,
        max_value,
        total_value,
        total_rows,
        skipped_values,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FormulaError, GroupByConfig};
    use crate::seed::build_sample_todos_snapshot;

    #[test]
    fn widgets_config_tolerates_legacy_notes_and_inventory_alert_keys_and_roundtrips() {
        let raw = serde_json::json!({
            "version": 1,
            "unknown_future_key": { "foo": 123 },
            "charts": {
                "todos": {
                    "group_column": "status",
                    "metric": "sum",
                    "value_column": "estimate_hours",
                    "orientation": "vertical",
                    "extra_field": true
                }
            },
            "notes": {
                "workspace_note": "# SOP\n- [x] Ready",
                "table_notes": { "inventory": "Check warehouse A" },
                "last_scope": "workspace"
            },
            "inventory_alerts": {
                "inventory": {
                    "qty_column": "qty",
                    "threshold_mode": "column",
                    "threshold_column": "min_qty",
                    "fixed_threshold": 5.0,
                    "fixed_op": "lt",
                    "leaf_only": true
                }
            },
            "inventory_alert": {
                "legacy_singular": true
            }
        });

        // Deserializing legacy `__widgets_v1` JSON with retired keys must succeed cleanly.
        let cfg = WorkspaceWidgetsConfig::from_json_value(raw);
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.chart_for("todos").group_column.as_deref(), Some("status"));
        assert_eq!(cfg.chart_for("todos").metric, ChartMetric::Sum);
        assert_eq!(cfg.chart_for("todos").value_column.as_deref(), Some("estimate_hours"));
        assert_eq!(cfg.chart_for("todos").orientation, ChartOrientation::Vertical);

        // Saving updated chart config serializes cleanly without legacy keys.
        let serialized = serde_json::to_value(&cfg).expect("serialize WorkspaceWidgetsConfig");
        assert!(serialized.get("notes").is_none());
        assert!(serialized.get("inventory_alerts").is_none());
        assert!(serialized.get("inventory_alert").is_none());
        let roundtrip = WorkspaceWidgetsConfig::from_json_value(serialized);
        assert_eq!(roundtrip, cfg);
    }

    #[test]
    fn chart_aggregation_counts_and_sums_skipping_group_headers_and_errors() {
        let mut snap = build_sample_todos_snapshot();
        // Enable Group By so DisplayRow::GroupHeader entries exist in display_rows.
        snap.set_group_by(Some(GroupByConfig {
            column: "status".to_string(),
            aggregations: BTreeMap::new(),
        }));
        assert!(snap
            .display_rows
            .iter()
            .any(|r| matches!(r, DisplayRow::GroupHeader(_))));

        // Count by status
        let cfg = ChartWidgetConfig {
            group_column: Some("status".to_string()),
            metric: ChartMetric::Count,
            value_column: None,
            orientation: ChartOrientation::Horizontal,
        };
        let agg = compute_chart_aggregation(&snap, &cfg, "Uncategorized", "Other").unwrap();
        assert_eq!(agg.total_rows, snap.total_rows());
        let sum_counts: usize = agg.bars.iter().map(|b| b.count).sum();
        assert_eq!(sum_counts, snap.total_rows());
        // SingleSelect options should carry option metadata for colors.
        assert!(agg.bars.iter().any(|b| b.option.is_some()));

        // Sum on estimate_hours (some rows may be Null; verify Null/FormulaError are skipped)
        let progress_col = snap.schema.column_by_name("progress").unwrap().id;
        let first_id = *snap.rows.keys().next().unwrap();
        snap.computed.insert(
            (first_id, progress_col),
            CellValue::Error(FormulaError::Runtime("div by zero".to_string())),
        );
        let cfg_formula = ChartWidgetConfig {
            group_column: Some("status".to_string()),
            metric: ChartMetric::Avg,
            value_column: Some("progress".to_string()),
            orientation: ChartOrientation::Vertical,
        };
        let agg_f = compute_chart_aggregation(&snap, &cfg_formula, "Uncategorized", "Other").unwrap();
        assert!(agg_f.skipped_values >= 1);
    }

    #[test]
    fn chart_aggregation_folds_beyond_top_10_into_other() {
        let mut snap = build_sample_todos_snapshot();
        // Insert 15 distinct text titles and group by title
        let now = chrono::Utc::now();
        for (i, next_id) in (0..15).zip(1000..) {
            let mut values = BTreeMap::new();
            values.insert("title".to_string(), CellValue::Text(format!("Cat-{i:02}")));
            values.insert("estimate_hours".to_string(), CellValue::Number((i + 1) as f64));
            snap.rows.insert(
                next_id,
                RowData {
                    id: next_id,
                    parent_id: None,
                    sort_order: next_id as f64,
                    row_version: 1,
                    values,
                    created_at: now,
                    updated_at: now,
                },
            );
        }
        snap.rebuild_index();

        let cfg = ChartWidgetConfig {
            group_column: Some("title".to_string()),
            metric: ChartMetric::Sum,
            value_column: Some("estimate_hours".to_string()),
            orientation: ChartOrientation::Horizontal,
        };
        let agg = compute_chart_aggregation(&snap, &cfg, "Uncategorized", "Other").unwrap();
        assert_eq!(agg.bars.len(), CHART_MAX_BARS + 1);
        assert!(agg.bars.last().unwrap().is_other);
        assert_eq!(agg.bars.last().unwrap().label, "Other");
        // Sorted descending among top 10
        assert!(agg.bars[0].value >= agg.bars[1].value);
    }
}
