//! Pure domain logic for built-in pluggable Dock widgets:
//! - Workspace widget configuration persisted under reserved key `"__widgets_v1"`
//! - Chart aggregation over visible filtered data rows
//! - Inventory low-stock / out-of-stock alert detection across full table rows
//! - Lightweight, dependency-free Markdown parser for the Notes widget

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::model::{CellValue, ColType, ColumnSchema, RowData, RowId, SelectOption, TableSchema};
use crate::tree::{DisplayRow, TableSnapshot};

/// Reserved `teabloom_meta.pages.name` key for widget settings & Markdown notes.
/// Physically isolated from `"default"` so `reset_dock_layout` never wipes widget data.
pub const WORKSPACE_WIDGETS_LAYOUT_NAME: &str = "__widgets_v1";

/// Maximum size in bytes for a single Markdown note (32 KiB guardrail).
pub const MAX_MARKDOWN_NOTE_BYTES: usize = 32 * 1024;

/// Maximum top categories shown in a chart before folding the tail into "Other".
pub const CHART_MAX_BARS: usize = 10;

/// Default fixed threshold for Inventory Alert when no threshold column is detected.
pub const DEFAULT_INVENTORY_FIXED_THRESHOLD: f64 = 10.0;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotesScope {
    #[default]
    Table,
    Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NotesWidgetConfig {
    #[serde(default)]
    pub workspace_note: String,
    #[serde(default)]
    pub table_notes: BTreeMap<String, String>,
    #[serde(default)]
    pub last_scope: NotesScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThresholdMode {
    #[default]
    Column,
    Fixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThresholdOp {
    #[default]
    Lte,
    Lt,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InventoryAlertConfig {
    #[serde(default)]
    pub qty_column: Option<String>,
    #[serde(default)]
    pub threshold_mode: Option<ThresholdMode>,
    #[serde(default)]
    pub threshold_column: Option<String>,
    #[serde(default = "default_fixed_threshold")]
    pub fixed_threshold: f64,
    #[serde(default)]
    pub fixed_op: ThresholdOp,
    /// When `None`, defaults to `true` for tree-enabled tables and `false` for flat tables.
    #[serde(default)]
    pub leaf_only: Option<bool>,
}

fn default_fixed_threshold() -> f64 {
    DEFAULT_INVENTORY_FIXED_THRESHOLD
}

impl Default for InventoryAlertConfig {
    fn default() -> Self {
        Self {
            qty_column: None,
            threshold_mode: None,
            threshold_column: None,
            fixed_threshold: DEFAULT_INVENTORY_FIXED_THRESHOLD,
            fixed_op: ThresholdOp::Lte,
            leaf_only: None,
        }
    }
}

fn default_widgets_config_version() -> u32 {
    1
}

/// Top-level JSONB payload stored in `teabloom_meta.pages` under `"__widgets_v1"`.
/// Unknown fields are silently ignored by serde for forward compatibility.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceWidgetsConfig {
    #[serde(default = "default_widgets_config_version")]
    pub version: u32,
    #[serde(default)]
    pub charts: BTreeMap<String, ChartWidgetConfig>,
    #[serde(default)]
    pub notes: NotesWidgetConfig,
    #[serde(default)]
    pub inventory_alerts: BTreeMap<String, InventoryAlertConfig>,
}

impl Default for WorkspaceWidgetsConfig {
    fn default() -> Self {
        Self {
            version: 1,
            charts: BTreeMap::new(),
            notes: NotesWidgetConfig::default(),
            inventory_alerts: BTreeMap::new(),
        }
    }
}

impl WorkspaceWidgetsConfig {
    /// Parse from JSONB value, tolerating missing or unknown fields and falling back to defaults on invalid payloads.
    pub fn from_json_value(value: serde_json::Value) -> Self {
        serde_json::from_value(value).unwrap_or_default()
    }

    pub fn chart_for(&self, table: &str) -> ChartWidgetConfig {
        self.charts.get(table).cloned().unwrap_or_default()
    }

    pub fn inventory_alert_for(&self, table: &str) -> InventoryAlertConfig {
        self.inventory_alerts
            .get(table)
            .cloned()
            .unwrap_or_default()
    }

    pub fn note_for(&self, scope: NotesScope, table: &str) -> &str {
        match scope {
            NotesScope::Workspace => &self.notes.workspace_note,
            NotesScope::Table => self
                .notes
                .table_notes
                .get(table)
                .map(String::as_str)
                .unwrap_or(""),
        }
    }

    pub fn set_note(&mut self, scope: NotesScope, table: &str, text: String) {
        let (clamped, _) = truncate_markdown_bytes(&text, MAX_MARKDOWN_NOTE_BYTES);
        let owned = clamped.to_string();
        match scope {
            NotesScope::Workspace => self.notes.workspace_note = owned,
            NotesScope::Table => {
                if !table.is_empty() {
                    if owned.is_empty() {
                        self.notes.table_notes.remove(table);
                    } else {
                        self.notes.table_notes.insert(table.to_string(), owned);
                    }
                }
            }
        }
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

// ---------------------------------------------------------------------------
// Inventory Alert Domain Detection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AlertSeverity {
    OutOfStock,
    LowStock,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InventoryAlertItem {
    pub row_id: RowId,
    pub title: String,
    pub sku: Option<String>,
    pub qty: f64,
    pub threshold: f64,
    pub deficit: f64,
    pub severity: AlertSeverity,
    pub hidden_by_filter: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InventoryAlertSummary {
    pub qty_column: String,
    pub qty_display_name: String,
    pub threshold_mode: ThresholdMode,
    pub threshold_column: Option<String>,
    pub threshold_display_name: Option<String>,
    pub fixed_threshold: f64,
    pub fixed_op: ThresholdOp,
    pub leaf_only: bool,
    pub items: Vec<InventoryAlertItem>,
    pub out_of_stock_count: usize,
    pub low_stock_count: usize,
    pub hidden_count: usize,
    pub scanned_rows: usize,
}

const QTY_KEYWORDS: &[&str] = &["qty", "stock", "count", "quantity", "库存"];
const THRESHOLD_KEYWORDS: &[&str] = &["min_qty", "min", "threshold", "reorder", "安全库存"];

fn is_numeric_or_formula(col: &ColumnSchema) -> bool {
    matches!(col.col_type, ColType::Integer | ColType::Number | ColType::Formula)
}

fn matches_keywords_exact(col: &ColumnSchema, keywords: &[&str]) -> bool {
    let name = col.name.to_lowercase();
    let display = col.display_name.to_lowercase();
    keywords.iter().any(|kw| name == *kw || display == *kw)
}

fn matches_keywords_contains(col: &ColumnSchema, keywords: &[&str]) -> bool {
    let name = col.name.to_lowercase();
    let display = col.display_name.to_lowercase();
    keywords
        .iter()
        .any(|kw| name.contains(kw) || display.contains(kw))
}

/// Smartly detect the quantity column:
/// 1. Exact keyword match on physical Integer/Number (`qty`/`stock`/`count`/`quantity`/`库存`)
/// 2. Substring keyword match on physical Integer/Number (excluding threshold keywords like `min_qty`)
/// 3. Keyword match on Formula column
/// 4. Fallback to first physical Integer/Number column, then first Formula column.
pub fn detect_default_qty_column(schema: &TableSchema) -> Option<&ColumnSchema> {
    let numeric_cols: Vec<&ColumnSchema> = schema
        .columns
        .iter()
        .filter(|c| is_numeric_or_formula(c))
        .collect();
    if numeric_cols.is_empty() {
        return None;
    }

    numeric_cols
        .iter()
        .copied()
        .find(|c| !c.is_formula && matches_keywords_exact(c, QTY_KEYWORDS))
        .or_else(|| {
            numeric_cols.iter().copied().find(|c| {
                !c.is_formula
                    && matches_keywords_contains(c, QTY_KEYWORDS)
                    && !matches_keywords_contains(c, THRESHOLD_KEYWORDS)
            })
        })
        .or_else(|| {
            numeric_cols
                .iter()
                .copied()
                .find(|c| matches_keywords_contains(c, QTY_KEYWORDS) && !matches_keywords_contains(c, THRESHOLD_KEYWORDS))
        })
        .or_else(|| numeric_cols.iter().copied().find(|c| !c.is_formula))
        .or_else(|| numeric_cols.first().copied())
}

/// Smartly detect a threshold column (distinct from `qty_col_name`):
/// matches `min_qty`/`min`/`threshold`/`reorder`/`安全库存`.
pub fn detect_default_threshold_column<'a>(
    schema: &'a TableSchema,
    qty_col_name: &str,
) -> Option<&'a ColumnSchema> {
    let candidates: Vec<&ColumnSchema> = schema
        .columns
        .iter()
        .filter(|c| is_numeric_or_formula(c) && c.name != qty_col_name)
        .collect();

    candidates
        .iter()
        .copied()
        .find(|c| matches_keywords_exact(c, THRESHOLD_KEYWORDS))
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|c| matches_keywords_contains(c, THRESHOLD_KEYWORDS))
        })
}

fn row_primary_title(schema: &TableSchema, row: &RowData) -> String {
    let primary_col = schema
        .primary_col_id
        .and_then(|id| schema.columns.iter().find(|c| c.id == id))
        .or_else(|| schema.columns.iter().find(|c| c.col_type == ColType::Text))
        .or_else(|| schema.columns.first());

    if let Some(col) = primary_col
        && let Some(val) = row.values.get(&col.name)
    {
        let txt = val.display_string();
        if !txt.trim().is_empty() {
            return txt;
        }
    }
    format!("#{}", row.id)
}

fn row_sku_hint(schema: &TableSchema, row: &RowData) -> Option<String> {
    let sku_col = schema.columns.iter().find(|c| {
        c.col_type == ColType::Text
            && (c.name.eq_ignore_ascii_case("sku")
                || c.name.eq_ignore_ascii_case("code")
                || c.display_name.eq_ignore_ascii_case("sku"))
    })?;
    let val = row.values.get(&sku_col.name)?;
    let txt = val.display_string();
    let trimmed = txt.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Scan ALL rows of `snapshot` (never missing filtered-out items) to detect OutOfStock (`<= 0`)
/// and LowStock (`0 < val <= threshold` or `< threshold`) items, sorted by severity then deficit.
pub fn compute_inventory_alerts(
    snapshot: &TableSnapshot,
    config: &InventoryAlertConfig,
) -> Option<InventoryAlertSummary> {
    let qty_col = config
        .qty_column
        .as_deref()
        .and_then(|name| snapshot.schema.column_by_name(name))
        .filter(|c| is_numeric_or_formula(c))
        .or_else(|| detect_default_qty_column(&snapshot.schema))?;

    let detected_threshold_col = detect_default_threshold_column(&snapshot.schema, &qty_col.name);

    let threshold_mode = config.threshold_mode.unwrap_or_else(|| {
        if detected_threshold_col.is_some() {
            ThresholdMode::Column
        } else {
            ThresholdMode::Fixed
        }
    });

    let threshold_col = match threshold_mode {
        ThresholdMode::Column => config
            .threshold_column
            .as_deref()
            .and_then(|name| snapshot.schema.column_by_name(name))
            .filter(|c| is_numeric_or_formula(c) && c.name != qty_col.name)
            .or(detected_threshold_col),
        ThresholdMode::Fixed => None,
    };

    let effective_mode = if threshold_mode == ThresholdMode::Column && threshold_col.is_none() {
        ThresholdMode::Fixed
    } else {
        threshold_mode
    };

    let leaf_only = config.leaf_only.unwrap_or(snapshot.schema.tree_enabled);
    let has_active_filter = !snapshot.filter_query.trim().is_empty()
        || snapshot.foreign_key_filter.is_some()
        || snapshot.structured_filters.as_ref().is_some_and(|fg| {
            crate::filter::count_active_filter_rules(&snapshot.schema, fg) > 0
        });
    let matched_set: HashSet<RowId> = if has_active_filter {
        snapshot.matched_row_ids.iter().copied().collect()
    } else {
        HashSet::new()
    };

    let mut items = Vec::new();
    let mut out_of_stock_count = 0usize;
    let mut low_stock_count = 0usize;
    let mut hidden_count = 0usize;
    let mut scanned_rows = 0usize;

    for row in snapshot.rows.values() {
        if leaf_only && snapshot.schema.tree_enabled {
            let has_children = snapshot
                .tree
                .children_by_parent
                .get(&Some(row.id))
                .is_some_and(|c| !c.is_empty());
            if has_children {
                continue;
            }
        }
        scanned_rows += 1;

        let Some(qty) = cell_numeric_value(cell_for_row(snapshot, row, qty_col)) else {
            continue;
        };

        let (threshold, op) = match effective_mode {
            ThresholdMode::Column => {
                let tcol = threshold_col.expect("checked above");
                match cell_numeric_value(cell_for_row(snapshot, row, tcol)) {
                    Some(t) => (t, ThresholdOp::Lte),
                    None => {
                        // Still flag out-of-stock rows even if threshold column is blank.
                        if qty <= 0.0 {
                            (0.0, ThresholdOp::Lte)
                        } else {
                            continue;
                        }
                    }
                }
            }
            ThresholdMode::Fixed => (config.fixed_threshold, config.fixed_op),
        };

        let severity = if qty <= 0.0 {
            Some(AlertSeverity::OutOfStock)
        } else {
            let triggered = match op {
                ThresholdOp::Lte => qty <= threshold,
                ThresholdOp::Lt => qty < threshold,
            };
            if triggered {
                Some(AlertSeverity::LowStock)
            } else {
                None
            }
        };

        if let Some(sev) = severity {
            let deficit = (threshold - qty).max(if qty <= 0.0 { -qty } else { 0.0 });
            let hidden_by_filter = has_active_filter && !matched_set.contains(&row.id);
            if hidden_by_filter {
                hidden_count += 1;
            }
            match sev {
                AlertSeverity::OutOfStock => out_of_stock_count += 1,
                AlertSeverity::LowStock => low_stock_count += 1,
            }
            items.push(InventoryAlertItem {
                row_id: row.id,
                title: row_primary_title(&snapshot.schema, row),
                sku: row_sku_hint(&snapshot.schema, row),
                qty,
                threshold,
                deficit,
                severity: sev,
                hidden_by_filter,
            });
        }
    }

    // OutOfStock first, then largest deficit first, then lowest qty, then row_id.
    items.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| b.deficit.total_cmp(&a.deficit))
            .then_with(|| a.qty.total_cmp(&b.qty))
            .then_with(|| a.row_id.cmp(&b.row_id))
    });

    Some(InventoryAlertSummary {
        qty_column: qty_col.name.clone(),
        qty_display_name: qty_col.display_name.clone(),
        threshold_mode: effective_mode,
        threshold_column: threshold_col.map(|c| c.name.clone()),
        threshold_display_name: threshold_col.map(|c| c.display_name.clone()),
        fixed_threshold: config.fixed_threshold,
        fixed_op: config.fixed_op,
        leaf_only,
        items,
        out_of_stock_count,
        low_stock_count,
        hidden_count,
        scanned_rows,
    })
}

// ---------------------------------------------------------------------------
// Lightweight Pure-Rust Markdown Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownInline {
    Text(String),
    Bold(String),
    Italic(String),
    Code(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    Heading {
        level: u8,
        inlines: Vec<MarkdownInline>,
    },
    Paragraph(Vec<MarkdownInline>),
    BulletItem(Vec<MarkdownInline>),
    OrderedItem {
        number: String,
        inlines: Vec<MarkdownInline>,
    },
    TaskItem {
        checked: bool,
        inlines: Vec<MarkdownInline>,
    },
    Blockquote(Vec<MarkdownInline>),
    CodeBlock {
        lang: Option<String>,
        code: String,
    },
    HorizontalRule,
}

/// Safely truncate UTF-8 text to at most `max_bytes` on a valid char boundary.
/// Returns `(slice, was_truncated)`.
pub fn truncate_markdown_bytes(input: &str, max_bytes: usize) -> (&str, bool) {
    if input.len() <= max_bytes {
        return (input, false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (&input[..end], true)
}

/// Parse inline Markdown spans: `` `code` ``, `**bold**`, `*italic*`.
/// Unclosed delimiters degrade safely to plain text.
pub fn parse_markdown_inlines(input: &str) -> Vec<MarkdownInline> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;

    let flush_buf = |buf: &mut String, out: &mut Vec<MarkdownInline>| {
        if !buf.is_empty() {
            out.push(MarkdownInline::Text(std::mem::take(buf)));
        }
    };

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(rel_end) = input[i + 1..].find('`')
        {
            let code = &input[i + 1..i + 1 + rel_end];
            if !code.is_empty() {
                flush_buf(&mut buf, &mut out);
                out.push(MarkdownInline::Code(code.to_string()));
                i += rel_end + 2;
                continue;
            }
        }
        // Bold: **...**
        if bytes[i] == b'*'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'*'
            && let Some(rel_end) = input[i + 2..].find("**")
        {
            let bold = &input[i + 2..i + 2 + rel_end];
            if !bold.is_empty() {
                flush_buf(&mut buf, &mut out);
                out.push(MarkdownInline::Bold(bold.to_string()));
                i += rel_end + 4;
                continue;
            }
        }
        // Italic: *...*
        if bytes[i] == b'*'
            && let Some(rel_end) = input[i + 1..].find('*')
        {
            let italic = &input[i + 1..i + 1 + rel_end];
            if !italic.is_empty() && !italic.starts_with(' ') && !italic.ends_with(' ') {
                flush_buf(&mut buf, &mut out);
                out.push(MarkdownInline::Italic(italic.to_string()));
                i += rel_end + 2;
                continue;
            }
        }

        let ch = input[i..].chars().next().unwrap();
        buf.push(ch);
        i += ch.len_utf8();
    }

    flush_buf(&mut buf, &mut out);
    out
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let chars: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    chars.len() >= 3 && (chars.iter().all(|&c| c == '-') || chars.iter().all(|&c| c == '*') || chars.iter().all(|&c| c == '_'))
}

fn parse_ordered_list_prefix(trimmed: &str) -> Option<(&str, &str)> {
    let dot_pos = trimmed.find(". ")?;
    let num = &trimmed[..dot_pos];
    if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
        Some((num, &trimmed[dot_pos + 2..]))
    } else {
        None
    }
}

/// Parse lightweight Markdown into blocks.
/// Supports `#`~`###` headings, paragraphs, bullet/ordered/task lists, blockquotes,
/// horizontal rules, fenced code blocks, and inline code/bold/italic.
/// Unknown syntax degrades safely to plain text.
pub fn parse_markdown(input: &str) -> Vec<MarkdownBlock> {
    let mut blocks = Vec::new();
    let mut lines = input.lines().peekable();
    let mut para_lines: Vec<&str> = Vec::new();

    let flush_para = |para: &mut Vec<&str>, blocks: &mut Vec<MarkdownBlock>| {
        if !para.is_empty() {
            let joined = para.join(" ");
            blocks.push(MarkdownBlock::Paragraph(parse_markdown_inlines(&joined)));
            para.clear();
        }
    };

    while let Some(line) = lines.next() {
        let trimmed = line.trim();

        // Fenced code block ```lang
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            flush_para(&mut para_lines, &mut blocks);
            let lang = fence_rest.trim();
            let lang_opt = if lang.is_empty() {
                None
            } else {
                Some(lang.to_string())
            };
            let mut code_lines = Vec::new();
            for next_line in lines.by_ref() {
                if next_line.trim().starts_with("```") {
                    break;
                }
                code_lines.push(next_line);
            }
            blocks.push(MarkdownBlock::CodeBlock {
                lang: lang_opt,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // Blank line terminates paragraph
        if trimmed.is_empty() {
            flush_para(&mut para_lines, &mut blocks);
            continue;
        }

        // Horizontal rule
        if is_horizontal_rule(trimmed) {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MarkdownBlock::HorizontalRule);
            continue;
        }

        // Headings # / ## / ###
        if let Some(rest) = trimmed.strip_prefix("### ") {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MarkdownBlock::Heading {
                level: 3,
                inlines: parse_markdown_inlines(rest.trim()),
            });
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("## ") {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MarkdownBlock::Heading {
                level: 2,
                inlines: parse_markdown_inlines(rest.trim()),
            });
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MarkdownBlock::Heading {
                level: 1,
                inlines: parse_markdown_inlines(rest.trim()),
            });
            continue;
        }

        // Blockquote > ...
        if let Some(rest) = trimmed.strip_prefix("> ") {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MarkdownBlock::Blockquote(parse_markdown_inlines(rest)));
            continue;
        }
        if trimmed == ">" {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MarkdownBlock::Blockquote(Vec::new()));
            continue;
        }

        // Task list - [ ] / - [x] / - [X]
        if let Some(rest) = trimmed
            .strip_prefix("- [ ] ")
            .or_else(|| trimmed.strip_prefix("* [ ] "))
        {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MarkdownBlock::TaskItem {
                checked: false,
                inlines: parse_markdown_inlines(rest),
            });
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- [x] ")
            .or_else(|| trimmed.strip_prefix("- [X] "))
            .or_else(|| trimmed.strip_prefix("* [x] "))
            .or_else(|| trimmed.strip_prefix("* [X] "))
        {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MarkdownBlock::TaskItem {
                checked: true,
                inlines: parse_markdown_inlines(rest),
            });
            continue;
        }

        // Bullet list - / *
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MarkdownBlock::BulletItem(parse_markdown_inlines(rest)));
            continue;
        }

        // Ordered list 1. ...
        if let Some((num, rest)) = parse_ordered_list_prefix(trimmed) {
            flush_para(&mut para_lines, &mut blocks);
            blocks.push(MarkdownBlock::OrderedItem {
                number: num.to_string(),
                inlines: parse_markdown_inlines(rest),
            });
            continue;
        }

        para_lines.push(trimmed);
    }

    flush_para(&mut para_lines, &mut blocks);
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FilterCombinator, FilterGroup, FilterOp, FilterRule, FormulaError, GroupByConfig};
    use crate::seed::{build_sample_inventory_snapshot, build_sample_todos_snapshot};

    #[test]
    fn widgets_config_tolerates_unknown_fields_and_roundtrips() {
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
            }
        });

        let cfg = WorkspaceWidgetsConfig::from_json_value(raw);
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.chart_for("todos").metric, ChartMetric::Sum);
        assert_eq!(cfg.chart_for("todos").orientation, ChartOrientation::Vertical);
        assert_eq!(cfg.note_for(NotesScope::Workspace, ""), "# SOP\n- [x] Ready");
        assert_eq!(cfg.note_for(NotesScope::Table, "inventory"), "Check warehouse A");
        assert_eq!(cfg.notes.last_scope, NotesScope::Workspace);
        assert_eq!(cfg.inventory_alert_for("inventory").fixed_op, ThresholdOp::Lt);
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

    #[test]
    fn inventory_alert_detects_columns_filters_leaves_and_flags_hidden() {
        let mut snap = build_sample_inventory_snapshot();
        let cfg = InventoryAlertConfig::default();

        let summary = compute_inventory_alerts(&snap, &cfg).unwrap();
        assert_eq!(summary.qty_column, "qty");
        assert_eq!(summary.threshold_mode, ThresholdMode::Column);
        assert_eq!(summary.threshold_column.as_deref(), Some("min_qty"));
        assert!(summary.leaf_only);
        assert!(!summary.items.is_empty());
        // Out-of-stock items must come before low-stock items
        if let Some(first_low) = summary
            .items
            .iter()
            .position(|i| i.severity == AlertSeverity::LowStock)
        {
            assert!(summary.items[..first_low]
                .iter()
                .all(|i| i.severity == AlertSeverity::OutOfStock));
        }

        // Apply a restrictive filter that hides alert rows; alert widget must still detect them and mark hidden_by_filter!
        snap.set_structured_filters(Some(FilterGroup {
            combinator: FilterCombinator::And,
            rules: vec![FilterRule {
                column: "name".to_string(),
                op: FilterOp::Contains,
                value: Some(serde_json::json!("NON_EXISTENT_XYZ")),
                value_end: None,
            }],
        }));
        let filtered_summary = compute_inventory_alerts(&snap, &cfg).unwrap();
        assert_eq!(filtered_summary.items.len(), summary.items.len());
        assert_eq!(filtered_summary.hidden_count, filtered_summary.items.len());
        assert!(filtered_summary.items.iter().all(|i| i.hidden_by_filter));
    }

    #[test]
    fn markdown_parser_handles_headings_lists_tasks_code_and_inlines() {
        let md = "\
# Heading 1
## Heading 2
### Heading 3

Paragraph with **bold**, *italic*, and `inline_code`.

- Bullet one
- [ ] Open task
- [x] Done task
1. First ordered
> Quoted line
---
```rust
fn main() {}
```
Unclosed **bold degrades safely
";
        let blocks = parse_markdown(md);
        assert!(matches!(blocks[0], MarkdownBlock::Heading { level: 1, .. }));
        assert!(matches!(blocks[1], MarkdownBlock::Heading { level: 2, .. }));
        assert!(matches!(blocks[2], MarkdownBlock::Heading { level: 3, .. }));
        assert!(matches!(blocks[3], MarkdownBlock::Paragraph(_)));
        if let MarkdownBlock::Paragraph(inlines) = &blocks[3] {
            assert!(inlines.contains(&MarkdownInline::Bold("bold".to_string())));
            assert!(inlines.contains(&MarkdownInline::Italic("italic".to_string())));
            assert!(inlines.contains(&MarkdownInline::Code("inline_code".to_string())));
        }
        assert!(matches!(blocks[4], MarkdownBlock::BulletItem(_)));
        assert!(matches!(blocks[5], MarkdownBlock::TaskItem { checked: false, .. }));
        assert!(matches!(blocks[6], MarkdownBlock::TaskItem { checked: true, .. }));
        assert!(matches!(blocks[7], MarkdownBlock::OrderedItem { .. }));
        assert!(matches!(blocks[8], MarkdownBlock::Blockquote(_)));
        assert!(matches!(blocks[9], MarkdownBlock::HorizontalRule));
        assert!(matches!(blocks[10], MarkdownBlock::CodeBlock { ref lang, .. } if lang.as_deref() == Some("rust")));
        assert!(matches!(blocks[11], MarkdownBlock::Paragraph(_)));
    }

    #[test]
    fn truncate_markdown_bytes_respects_utf8_boundaries() {
        let s = "你好世界"; // 12 bytes
        let (cut, truncated) = truncate_markdown_bytes(s, 7);
        assert!(truncated);
        assert_eq!(cut, "你好");
        let (full, truncated2) = truncate_markdown_bytes(s, 12);
        assert!(!truncated2);
        assert_eq!(full, s);
    }
}
