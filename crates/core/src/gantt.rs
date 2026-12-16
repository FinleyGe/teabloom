//! Pure domain projection, timeline math, and drag-date calculation for Gantt views (`ViewType::Gantt`).
//!
//! All date semantics, closed-interval duration math, parent summary bar aggregation,
//! and drag snapping/clamping live here so GUI and MCP/tests observe identical behavior.

use std::collections::{HashMap, HashSet};

use chrono::{Datelike, Duration, NaiveDate, Weekday};

use crate::model::{
    CellValue, ColType, ColumnSchema, GanttScale, GanttViewConfig, RowId, SelectOption,
    TableSchema,
};
use crate::tree::TableSnapshot;

/// Fixed row height (px) shared by the left tree list and right timeline canvas for strict alignment.
pub const GANTT_ROW_HEIGHT_PX: f32 = 32.0;

/// Timeline header height (px) shared by the left header and right scale header.
pub const GANTT_HEADER_HEIGHT_PX: f32 = 44.0;

/// Width (px) of the left and right resize handles on dual-date task bars.
pub const GANTT_RESIZE_HANDLE_PX: f32 = 6.0;

/// Return all non-formula `ColType::Date` columns eligible for Gantt start/end date mapping.
pub fn available_gantt_date_columns(schema: &TableSchema) -> Vec<ColumnSchema> {
    schema
        .columns
        .iter()
        .filter(|c| c.col_type == ColType::Date && !c.is_formula)
        .cloned()
        .collect()
}

/// Return all non-formula `ColType::SingleSelect` columns eligible for Gantt bar coloring.
pub fn available_gantt_color_columns(schema: &TableSchema) -> Vec<ColumnSchema> {
    schema
        .columns
        .iter()
        .filter(|c| c.col_type == ColType::SingleSelect && !c.is_formula)
        .cloned()
        .collect()
}

/// Build a sensible default `GanttViewConfig` for `schema`:
/// - `start_date_col`: first `ColType::Date` column
/// - `end_date_col`: second `ColType::Date` column when at least 2 exist, else `None`
/// - `color_by_column`: `None`
/// - `scale`: `GanttScale::Week`
pub fn default_gantt_config(schema: &TableSchema) -> Option<GanttViewConfig> {
    let date_cols = available_gantt_date_columns(schema);
    let first = date_cols.first()?;
    let second = date_cols.get(1).map(|c| c.name.clone());
    Some(GanttViewConfig {
        start_date_col: first.name.clone(),
        end_date_col: second,
        color_by_column: None,
        scale: GanttScale::Week,
    })
}

/// Horizontal pixel width of a single calendar day for each zoom scale.
pub fn day_width_px(scale: GanttScale) -> f32 {
    match scale {
        GanttScale::Day => 36.0,
        GanttScale::Week => 18.0,
        GanttScale::Month => 6.0,
    }
}

/// Visual bar representation for a single visible row in the Gantt view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GanttRowBar {
    /// Row has no valid date and (if parent) no scheduled descendants.
    None,
    /// Concrete task bar or single-day milestone derived from the row's own date column(s).
    Task {
        /// Normalized visual start date (`min(raw_start, raw_end)` when both are set).
        start: NaiveDate,
        /// Normalized visual end date (`max(raw_start, raw_end)` when both are set).
        end: NaiveDate,
        /// Inclusive duration in days: `(end - start).num_days() + 1` (always >= 1).
        duration_days: i64,
        /// True when rendered as a single-day milestone (single-date mode or only one side populated).
        is_milestone: bool,
        /// True when stored `raw_start > raw_end` (rendered normalized with a warning indicator; never mutates DB silently).
        is_inverted: bool,
        /// Raw parsed date in `start_date_col`.
        raw_start: Option<NaiveDate>,
        /// Raw parsed date in `end_date_col` (always `None` in single-date mode).
        raw_end: Option<NaiveDate>,
    },
    /// Read-only rollup summary bar for an unscheduled parent row whose descendants have dates.
    Summary {
        start: NaiveDate,
        end: NaiveDate,
        duration_days: i64,
    },
}

impl GanttRowBar {
    pub fn date_range(&self) -> Option<(NaiveDate, NaiveDate)> {
        match self {
            Self::None => None,
            Self::Task { start, end, .. } | Self::Summary { start, end, .. } => {
                Some((*start, *end))
            }
        }
    }

    pub fn is_draggable(&self) -> bool {
        matches!(self, Self::Task { .. })
    }
}

/// A single visible row projected for the Gantt split view.
#[derive(Debug, Clone, PartialEq)]
pub struct GanttRow {
    pub row_id: RowId,
    pub depth: usize,
    pub has_children: bool,
    pub is_expanded: bool,
    pub is_context_ancestor: bool,
    pub bar: GanttRowBar,
    /// Resolved `SelectOption` (with custom color metadata) when `color_by_column` matches a choice.
    pub color_option: Option<SelectOption>,
}

/// Top-level projection result for a Gantt view.
#[derive(Debug, Clone, PartialEq)]
pub enum GanttBoardState {
    Ready {
        start_col: Box<ColumnSchema>,
        end_col: Option<Box<ColumnSchema>>,
        color_col: Option<Box<ColumnSchema>>,
        scale: GanttScale,
        rows: Vec<GanttRow>,
        timeline_start: NaiveDate,
        timeline_end: NaiveDate,
        today: NaiveDate,
        scheduled_count: usize,
    },
    MissingStartColumn {
        configured_name: String,
        available_date_cols: Vec<ColumnSchema>,
    },
}

/// Drag interaction mode on a Gantt task bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GanttDragMode {
    Move,
    ResizeStart,
    ResizeEnd,
}

/// Computed date updates and preview geometry for a Gantt bar drag operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GanttDragOutcome {
    /// New value to persist to `start_date_col`, or `None` if `start_date_col` should not be modified.
    pub start_col_value: Option<NaiveDate>,
    /// New value to persist to `end_date_col`, or `None` if `end_date_col` should not be modified.
    pub end_col_value: Option<NaiveDate>,
    /// Preview bar start date.
    pub preview_start: NaiveDate,
    /// Preview bar end date.
    pub preview_end: NaiveDate,
    /// Inclusive preview duration in days (>= 1).
    pub preview_duration_days: i64,
}

/// A single tick cell on the timeline scale header.
#[derive(Debug, Clone, PartialEq)]
pub struct GanttTick {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub x_px: f32,
    pub width_px: f32,
    pub is_weekend: bool,
    pub contains_today: bool,
}

/// A top-tier grouping header span (e.g. Month label above Day/Week ticks, or Year label above Month ticks).
#[derive(Debug, Clone, PartialEq)]
pub struct GanttHeaderGroup {
    pub year: i32,
    pub month: u32,
    pub x_px: f32,
    pub width_px: f32,
}

/// Parse a `CellValue` into a `NaiveDate`.
pub fn parse_cell_date(val: &CellValue) -> Option<NaiveDate> {
    match val {
        CellValue::Date(d) => Some(*d),
        CellValue::Text(s) => NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok(),
        _ => None,
    }
}

/// Convert a date to its horizontal X offset (in pixels) from `timeline_start`.
pub fn date_to_x(date: NaiveDate, timeline_start: NaiveDate, day_w: f32) -> f32 {
    (date - timeline_start).num_days() as f32 * day_w
}

/// Compute `(left_x_px, width_px)` for a closed date interval `[start, end]`.
pub fn bar_span_px(start: NaiveDate, end: NaiveDate, timeline_start: NaiveDate, day_w: f32) -> (f32, f32) {
    let left = date_to_x(start, timeline_start, day_w);
    let days = (end - start).num_days().max(0) + 1;
    let width = days as f32 * day_w;
    (left, width)
}

/// Snap a horizontal pixel drag delta to whole calendar days.
pub fn delta_px_to_days(delta_px: f32, day_w: f32) -> i64 {
    if day_w <= 0.0 || !delta_px.is_finite() {
        return 0;
    }
    (delta_px / day_w).round() as i64
}

/// Compute the target date writes and preview span for dragging a task bar by `delta_days`.
///
/// - Returns `None` for non-draggable bars (`None` / `Summary`), or when resizing in single-date mode.
/// - `Move`: shifts both dates (normalizing any inverted `start > end` pair into a valid interval);
///   in single-sided milestone cases, shifts only the populated column.
/// - `ResizeStart` / `ResizeEnd`: clamps minimum duration to 1 day (`start <= end`) and writes
///   both columns so the resulting interval is always valid.
pub fn compute_gantt_drag_outcome(
    bar: &GanttRowBar,
    has_end_col: bool,
    mode: GanttDragMode,
    delta_days: i64,
) -> Option<GanttDragOutcome> {
    let GanttRowBar::Task {
        start,
        end,
        raw_start,
        raw_end,
        ..
    } = *bar
    else {
        return None;
    };

    let delta = Duration::days(delta_days);
    match mode {
        GanttDragMode::Move => {
            if !has_end_col {
                let next = start + delta;
                return Some(GanttDragOutcome {
                    start_col_value: Some(next),
                    end_col_value: None,
                    preview_start: next,
                    preview_end: next,
                    preview_duration_days: 1,
                });
            }
            match (raw_start, raw_end) {
                (Some(_), Some(_)) => {
                    let next_start = start + delta;
                    let next_end = end + delta;
                    let dur = (next_end - next_start).num_days() + 1;
                    Some(GanttDragOutcome {
                        start_col_value: Some(next_start),
                        end_col_value: Some(next_end),
                        preview_start: next_start,
                        preview_end: next_end,
                        preview_duration_days: dur,
                    })
                }
                (Some(s), None) => {
                    let next = s + delta;
                    Some(GanttDragOutcome {
                        start_col_value: Some(next),
                        end_col_value: None,
                        preview_start: next,
                        preview_end: next,
                        preview_duration_days: 1,
                    })
                }
                (None, Some(e)) => {
                    let next = e + delta;
                    Some(GanttDragOutcome {
                        start_col_value: None,
                        end_col_value: Some(next),
                        preview_start: next,
                        preview_end: next,
                        preview_duration_days: 1,
                    })
                }
                (None, None) => None,
            }
        }
        GanttDragMode::ResizeStart => {
            if !has_end_col {
                return None;
            }
            let next_start = (start + delta).min(end);
            let dur = (end - next_start).num_days() + 1;
            Some(GanttDragOutcome {
                start_col_value: Some(next_start),
                end_col_value: Some(end),
                preview_start: next_start,
                preview_end: end,
                preview_duration_days: dur,
            })
        }
        GanttDragMode::ResizeEnd => {
            if !has_end_col {
                return None;
            }
            let next_end = (end + delta).max(start);
            let dur = (next_end - start).num_days() + 1;
            Some(GanttDragOutcome {
                start_col_value: Some(start),
                end_col_value: Some(next_end),
                preview_start: start,
                preview_end: next_end,
                preview_duration_days: dur,
            })
        }
    }
}

/// Build the pure domain projection of a Gantt view from `snapshot`, `config`, and `today`.
pub fn build_gantt_board(
    snapshot: &TableSnapshot,
    config: &GanttViewConfig,
    today: NaiveDate,
) -> GanttBoardState {
    let available_date_cols = available_gantt_date_columns(&snapshot.schema);
    let configured_start = config.start_date_col.trim();
    let Some(start_col) = available_date_cols
        .iter()
        .find(|c| c.name == configured_start)
        .cloned()
    else {
        return GanttBoardState::MissingStartColumn {
            configured_name: configured_start.to_string(),
            available_date_cols,
        };
    };

    let end_col = config
        .end_date_col
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != start_col.name)
        .and_then(|name| {
            available_date_cols
                .iter()
                .find(|c| c.name == name)
                .cloned()
        });

    let color_col = config
        .color_by_column
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .and_then(|name| {
            snapshot
                .schema
                .columns
                .iter()
                .find(|c| c.name == name && c.col_type == ColType::SingleSelect && !c.is_formula)
                .cloned()
        });

    let color_choice_map: HashMap<&str, &SelectOption> = color_col
        .as_ref()
        .map(|col| {
            col.options
                .choices
                .iter()
                .map(|opt| (opt.value.as_str(), opt))
                .collect()
        })
        .unwrap_or_default();

    // Precompute each row's own concrete date span across the entire snapshot so parent
    // summary bars accurately reflect all descendants even when subtrees are collapsed.
    let mut own_bars: HashMap<RowId, GanttRowBar> = HashMap::with_capacity(snapshot.rows.len());
    for (&row_id, row) in &snapshot.rows {
        let raw_start = parse_cell_date(row.get(&start_col.name));
        let raw_end = end_col
            .as_ref()
            .and_then(|ec| parse_cell_date(row.get(&ec.name)));
        let bar = resolve_own_bar(raw_start, raw_end, end_col.is_some());
        own_bars.insert(row_id, bar);
    }

    // Memoized descendant date-range rollup (cycle-guarded).
    let mut rollup_cache: HashMap<RowId, Option<(NaiveDate, NaiveDate)>> = HashMap::new();
    let mut visiting: HashSet<RowId> = HashSet::new();

    let mut rows = Vec::with_capacity(snapshot.tree.visible_rows.len());
    let mut min_date: Option<NaiveDate> = None;
    let mut max_date: Option<NaiveDate> = None;
    let mut scheduled_count = 0usize;

    for vr in &snapshot.tree.visible_rows {
        let own = own_bars
            .get(&vr.row_id)
            .cloned()
            .unwrap_or(GanttRowBar::None);
        let bar = if matches!(own, GanttRowBar::None) && vr.has_children {
            if let Some((s, e)) = compute_descendant_date_bounds(
                snapshot,
                &own_bars,
                vr.row_id,
                &mut rollup_cache,
                &mut visiting,
            ) {
                GanttRowBar::Summary {
                    start: s,
                    end: e,
                    duration_days: (e - s).num_days() + 1,
                }
            } else {
                GanttRowBar::None
            }
        } else {
            own
        };

        if let Some((s, e)) = bar.date_range() {
            min_date = Some(min_date.map_or(s, |cur| cur.min(s)));
            max_date = Some(max_date.map_or(e, |cur| cur.max(e)));
            if matches!(bar, GanttRowBar::Task { .. }) {
                scheduled_count += 1;
            }
        }

        let color_option = color_col.as_ref().and_then(|cc| {
            let row = snapshot.row(vr.row_id)?;
            match row.get(&cc.name) {
                CellValue::Text(val) => color_choice_map.get(val.as_str()).copied().cloned(),
                _ => None,
            }
        });

        rows.push(GanttRow {
            row_id: vr.row_id,
            depth: vr.depth as usize,
            has_children: vr.has_children,
            is_expanded: vr.is_expanded,
            is_context_ancestor: vr.is_context_ancestor,
            bar,
            color_option,
        });
    }

    let (timeline_start, timeline_end) =
        compute_timeline_bounds(min_date, max_date, today, config.scale);

    GanttBoardState::Ready {
        start_col: Box::new(start_col),
        end_col: end_col.map(Box::new),
        color_col: color_col.map(Box::new),
        scale: config.scale,
        rows,
        timeline_start,
        timeline_end,
        today,
        scheduled_count,
    }
}

fn resolve_own_bar(
    raw_start: Option<NaiveDate>,
    raw_end: Option<NaiveDate>,
    has_end_col: bool,
) -> GanttRowBar {
    if !has_end_col {
        return match raw_start {
            Some(d) => GanttRowBar::Task {
                start: d,
                end: d,
                duration_days: 1,
                is_milestone: true,
                is_inverted: false,
                raw_start: Some(d),
                raw_end: None,
            },
            None => GanttRowBar::None,
        };
    }

    match (raw_start, raw_end) {
        (Some(s), Some(e)) => {
            if s <= e {
                GanttRowBar::Task {
                    start: s,
                    end: e,
                    duration_days: (e - s).num_days() + 1,
                    is_milestone: false,
                    is_inverted: false,
                    raw_start: Some(s),
                    raw_end: Some(e),
                }
            } else {
                GanttRowBar::Task {
                    start: e,
                    end: s,
                    duration_days: (s - e).num_days() + 1,
                    is_milestone: false,
                    is_inverted: true,
                    raw_start: Some(s),
                    raw_end: Some(e),
                }
            }
        }
        (Some(s), None) => GanttRowBar::Task {
            start: s,
            end: s,
            duration_days: 1,
            is_milestone: true,
            is_inverted: false,
            raw_start: Some(s),
            raw_end: None,
        },
        (None, Some(e)) => GanttRowBar::Task {
            start: e,
            end: e,
            duration_days: 1,
            is_milestone: true,
            is_inverted: false,
            raw_start: None,
            raw_end: Some(e),
        },
        (None, None) => GanttRowBar::None,
    }
}

fn compute_descendant_date_bounds(
    snapshot: &TableSnapshot,
    own_bars: &HashMap<RowId, GanttRowBar>,
    parent_id: RowId,
    cache: &mut HashMap<RowId, Option<(NaiveDate, NaiveDate)>>,
    visiting: &mut HashSet<RowId>,
) -> Option<(NaiveDate, NaiveDate)> {
    if let Some(&cached) = cache.get(&parent_id) {
        return cached;
    }
    if !visiting.insert(parent_id) {
        return None;
    }

    let mut acc: Option<(NaiveDate, NaiveDate)> = None;
    if let Some(children) = snapshot.tree.children_by_parent.get(&Some(parent_id)) {
        for &child_id in children {
            if let Some(child_range) = own_bars.get(&child_id).and_then(GanttRowBar::date_range) {
                acc = merge_range(acc, child_range);
            }
            if let Some(desc_range) =
                compute_descendant_date_bounds(snapshot, own_bars, child_id, cache, visiting)
            {
                acc = merge_range(acc, desc_range);
            }
        }
    }

    visiting.remove(&parent_id);
    cache.insert(parent_id, acc);
    acc
}

fn merge_range(
    acc: Option<(NaiveDate, NaiveDate)>,
    next: (NaiveDate, NaiveDate),
) -> Option<(NaiveDate, NaiveDate)> {
    Some(match acc {
        None => next,
        Some((s, e)) => (s.min(next.0), e.max(next.1)),
    })
}

fn start_of_week_monday(date: NaiveDate) -> NaiveDate {
    let offset = date.weekday().num_days_from_monday() as i64;
    date - Duration::days(offset)
}

fn start_of_month(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date)
}

fn next_month_start(date: NaiveDate) -> NaiveDate {
    if date.month() == 12 {
        NaiveDate::from_ymd_opt(date.year() + 1, 1, 1).unwrap_or(date + Duration::days(31))
    } else {
        NaiveDate::from_ymd_opt(date.year(), date.month() + 1, 1)
            .unwrap_or(date + Duration::days(31))
    }
}

/// Compute padded, scale-aligned timeline start and end dates guaranteed to include `today`
/// and all scheduled task bars with comfortable horizontal drag margin.
pub fn compute_timeline_bounds(
    min_task_date: Option<NaiveDate>,
    max_task_date: Option<NaiveDate>,
    today: NaiveDate,
    scale: GanttScale,
) -> (NaiveDate, NaiveDate) {
    let raw_min = min_task_date.map_or(today, |d| d.min(today));
    let raw_max = max_task_date.map_or(today, |d| d.max(today));

    match scale {
        GanttScale::Day => {
            let start = raw_min - Duration::days(14);
            let end = raw_max + Duration::days(21);
            (start, end)
        }
        GanttScale::Week => {
            let start = start_of_week_monday(raw_min - Duration::days(21));
            let end_monday = start_of_week_monday(raw_max + Duration::days(35));
            let end = end_monday + Duration::days(6);
            (start, end)
        }
        GanttScale::Month => {
            let start = start_of_month(raw_min - Duration::days(45));
            let end_next = next_month_start(raw_max + Duration::days(60));
            let end = end_next - Duration::days(1);
            (start, end)
        }
    }
}

/// Generate bottom-tier scale ticks (`Day`, `Week`, or `Month`) covering `[timeline_start, timeline_end]`.
pub fn build_timeline_ticks(
    timeline_start: NaiveDate,
    timeline_end: NaiveDate,
    today: NaiveDate,
    scale: GanttScale,
) -> Vec<GanttTick> {
    let day_w = day_width_px(scale);
    let mut ticks = Vec::new();
    let mut cursor = timeline_start;

    while cursor <= timeline_end {
        let tick_end = match scale {
            GanttScale::Day => cursor,
            GanttScale::Week => (cursor + Duration::days(6)).min(timeline_end),
            GanttScale::Month => (next_month_start(cursor) - Duration::days(1)).min(timeline_end),
        };
        let (x_px, width_px) = bar_span_px(cursor, tick_end, timeline_start, day_w);
        let is_weekend = matches!(scale, GanttScale::Day)
            && matches!(cursor.weekday(), Weekday::Sat | Weekday::Sun);
        let contains_today = today >= cursor && today <= tick_end;
        ticks.push(GanttTick {
            start: cursor,
            end: tick_end,
            x_px,
            width_px,
            is_weekend,
            contains_today,
        });
        cursor = tick_end + Duration::days(1);
    }

    ticks
}

/// Generate top-tier header groups (Months for Day/Week scale, Years for Month scale).
pub fn build_header_groups(
    timeline_start: NaiveDate,
    timeline_end: NaiveDate,
    scale: GanttScale,
) -> Vec<GanttHeaderGroup> {
    let day_w = day_width_px(scale);
    let mut groups = Vec::new();
    let mut cursor = timeline_start;

    while cursor <= timeline_end {
        let group_end = match scale {
            GanttScale::Day | GanttScale::Week => {
                (next_month_start(cursor) - Duration::days(1)).min(timeline_end)
            }
            GanttScale::Month => {
                let next_year = NaiveDate::from_ymd_opt(cursor.year() + 1, 1, 1)
                    .unwrap_or(timeline_end + Duration::days(1));
                (next_year - Duration::days(1)).min(timeline_end)
            }
        };
        let (x_px, width_px) = bar_span_px(cursor, group_end, timeline_start, day_w);
        groups.push(GanttHeaderGroup {
            year: cursor.year(),
            month: cursor.month(),
            x_px,
            width_px,
        });
        cursor = group_end + Duration::days(1);
    }

    groups
}

/// Total horizontal canvas width (px) for `[timeline_start, timeline_end]` at `scale`.
pub fn timeline_total_width_px(
    timeline_start: NaiveDate,
    timeline_end: NaiveDate,
    scale: GanttScale,
) -> f32 {
    let days = (timeline_end - timeline_start).num_days().max(0) + 1;
    days as f32 * day_width_px(scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use chrono::Utc;
    use crate::model::{ColumnOptions, RowData};

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn make_schema(with_end_date: bool) -> TableSchema {
        let mut columns = vec![
            ColumnSchema {
                id: 1,
                table_id: 1,
                name: "title".into(),
                display_name: "Title".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                formula_version: 0,
                options: ColumnOptions::default(),
                width_px: 200.0,
                position: 0,
            },
            ColumnSchema {
                id: 2,
                table_id: 1,
                name: "start_date".into(),
                display_name: "Start".into(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                formula_version: 0,
                options: ColumnOptions::default(),
                width_px: 120.0,
                position: 1,
            },
        ];
        if with_end_date {
            columns.push(ColumnSchema {
                id: 3,
                table_id: 1,
                name: "end_date".into(),
                display_name: "End".into(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                formula_version: 0,
                options: ColumnOptions::default(),
                width_px: 120.0,
                position: 2,
            });
        }
        columns.push(ColumnSchema {
            id: 4,
            table_id: 1,
            name: "status".into(),
            display_name: "Status".into(),
            col_type: ColType::SingleSelect,
            is_formula: false,
            formula_expr: None,
            formula_version: 0,
            options: ColumnOptions {
                choices: vec![
                    SelectOption::new("Doing", Some("blue"))
                        .with_colors(Some("blue"), Some("blue")),
                    SelectOption::new("Done", Some("green"))
                        .with_colors(Some("green"), Some("green")),
                ],
                ..Default::default()
            },
            width_px: 110.0,
            position: 3,
        });
        TableSchema {
            id: 1,
            name: "tasks".into(),
            display_name: "Tasks".into(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns,
        }
    }

    fn make_row(
        id: RowId,
        parent_id: Option<RowId>,
        sort_order: f64,
        title: &str,
        start: Option<NaiveDate>,
        end: Option<NaiveDate>,
        status: Option<&str>,
    ) -> RowData {
        let mut values = BTreeMap::new();
        values.insert("title".into(), CellValue::Text(title.into()));
        if let Some(s) = start {
            values.insert("start_date".into(), CellValue::Date(s));
        }
        if let Some(e) = end {
            values.insert("end_date".into(), CellValue::Date(e));
        }
        if let Some(st) = status {
            values.insert("status".into(), CellValue::Text(st.into()));
        }
        RowData {
            id,
            parent_id,
            sort_order,
            row_version: 1,
            values,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn default_config_picks_first_two_date_columns() {
        let two_dates = make_schema(true);
        let cfg = default_gantt_config(&two_dates).unwrap();
        assert_eq!(cfg.start_date_col, "start_date");
        assert_eq!(cfg.end_date_col.as_deref(), Some("end_date"));
        assert_eq!(cfg.scale, GanttScale::Week);

        let one_date = make_schema(false);
        let cfg1 = default_gantt_config(&one_date).unwrap();
        assert_eq!(cfg1.start_date_col, "start_date");
        assert_eq!(cfg1.end_date_col, None);
    }

    #[test]
    fn dual_date_summary_milestone_and_inverted_projection() {
        let schema = make_schema(true);
        let rows = vec![
            // Unscheduled parent -> should get Summary bar [2026-12-02, 2026-12-12]
            make_row(1, None, 1.0, "Phase 1", None, None, None),
            // Normal dual-date child (5 days inclusive: Dec 2..=Dec 6)
            make_row(
                2,
                Some(1),
                1.0,
                "Design",
                Some(d(2026, 12, 2)),
                Some(d(2026, 12, 6)),
                Some("Doing"),
            ),
            // Single-sided child (only end_date set -> milestone on Dec 10)
            make_row(3, Some(1), 2.0, "Review", None, Some(d(2026, 12, 10)), None),
            // Inverted child (start > end -> normalized [Dec 8, Dec 12], is_inverted = true)
            make_row(
                4,
                Some(1),
                3.0,
                "Dirty",
                Some(d(2026, 12, 12)),
                Some(d(2026, 12, 8)),
                Some("Done"),
            ),
            // Unscheduled leaf
            make_row(5, None, 2.0, "Backlog", None, None, None),
        ];
        let snap = TableSnapshot::new(schema, rows);
        let cfg = GanttViewConfig {
            start_date_col: "start_date".into(),
            end_date_col: Some("end_date".into()),
            color_by_column: Some("status".into()),
            scale: GanttScale::Week,
        };

        let board = build_gantt_board(&snap, &cfg, d(2026, 12, 16));
        let GanttBoardState::Ready {
            rows,
            scheduled_count,
            ..
        } = board
        else {
            panic!("expected Ready");
        };

        assert_eq!(scheduled_count, 3);
        assert_eq!(rows.len(), 5);

        assert_eq!(
            rows[0].bar,
            GanttRowBar::Summary {
                start: d(2026, 12, 2),
                end: d(2026, 12, 12),
                duration_days: 11,
            }
        );
        assert_eq!(
            rows[1].bar,
            GanttRowBar::Task {
                start: d(2026, 12, 2),
                end: d(2026, 12, 6),
                duration_days: 5,
                is_milestone: false,
                is_inverted: false,
                raw_start: Some(d(2026, 12, 2)),
                raw_end: Some(d(2026, 12, 6)),
            }
        );
        assert_eq!(
            rows[1].color_option.as_ref().map(|o| o.value.as_str()),
            Some("Doing")
        );
        assert_eq!(
            rows[2].bar,
            GanttRowBar::Task {
                start: d(2026, 12, 10),
                end: d(2026, 12, 10),
                duration_days: 1,
                is_milestone: true,
                is_inverted: false,
                raw_start: None,
                raw_end: Some(d(2026, 12, 10)),
            }
        );
        assert_eq!(
            rows[3].bar,
            GanttRowBar::Task {
                start: d(2026, 12, 8),
                end: d(2026, 12, 12),
                duration_days: 5,
                is_milestone: false,
                is_inverted: true,
                raw_start: Some(d(2026, 12, 12)),
                raw_end: Some(d(2026, 12, 8)),
            }
        );
        assert_eq!(rows[4].bar, GanttRowBar::None);
    }

    #[test]
    fn missing_start_column_degrades_gracefully() {
        let schema = make_schema(false);
        let snap = TableSnapshot::new(schema, vec![]);
        let cfg = GanttViewConfig {
            start_date_col: "deleted_col".into(),
            end_date_col: None,
            color_by_column: None,
            scale: GanttScale::Day,
        };
        match build_gantt_board(&snap, &cfg, d(2026, 12, 16)) {
            GanttBoardState::MissingStartColumn {
                configured_name,
                available_date_cols,
            } => {
                assert_eq!(configured_name, "deleted_col");
                assert_eq!(available_date_cols.len(), 1);
                assert_eq!(available_date_cols[0].name, "start_date");
            }
            other => panic!("expected MissingStartColumn, got {other:?}"),
        }
    }

    #[test]
    fn drag_move_resize_clamp_and_single_date_rules() {
        let dual_bar = GanttRowBar::Task {
            start: d(2026, 12, 5),
            end: d(2026, 12, 8),
            duration_days: 4,
            is_milestone: false,
            is_inverted: false,
            raw_start: Some(d(2026, 12, 5)),
            raw_end: Some(d(2026, 12, 8)),
        };

        // Move +3 days
        let moved = compute_gantt_drag_outcome(&dual_bar, true, GanttDragMode::Move, 3).unwrap();
        assert_eq!(moved.start_col_value, Some(d(2026, 12, 8)));
        assert_eq!(moved.end_col_value, Some(d(2026, 12, 11)));
        assert_eq!(moved.preview_duration_days, 4);

        // ResizeStart past end -> clamped to 1 day (Dec 8..=Dec 8)
        let rs =
            compute_gantt_drag_outcome(&dual_bar, true, GanttDragMode::ResizeStart, 10).unwrap();
        assert_eq!(rs.start_col_value, Some(d(2026, 12, 8)));
        assert_eq!(rs.end_col_value, Some(d(2026, 12, 8)));
        assert_eq!(rs.preview_duration_days, 1);

        // ResizeEnd before start -> clamped to 1 day (Dec 5..=Dec 5)
        let re =
            compute_gantt_drag_outcome(&dual_bar, true, GanttDragMode::ResizeEnd, -10).unwrap();
        assert_eq!(re.start_col_value, Some(d(2026, 12, 5)));
        assert_eq!(re.end_col_value, Some(d(2026, 12, 5)));
        assert_eq!(re.preview_duration_days, 1);

        // Single-date mode disallows resize, allows move
        let single_bar = GanttRowBar::Task {
            start: d(2026, 12, 5),
            end: d(2026, 12, 5),
            duration_days: 1,
            is_milestone: true,
            is_inverted: false,
            raw_start: Some(d(2026, 12, 5)),
            raw_end: None,
        };
        assert!(compute_gantt_drag_outcome(&single_bar, false, GanttDragMode::ResizeEnd, 2).is_none());
        let sm = compute_gantt_drag_outcome(&single_bar, false, GanttDragMode::Move, -2).unwrap();
        assert_eq!(sm.start_col_value, Some(d(2026, 12, 3)));
        assert_eq!(sm.end_col_value, None);

        // Summary bar is read-only
        let summary = GanttRowBar::Summary {
            start: d(2026, 12, 1),
            end: d(2026, 12, 10),
            duration_days: 10,
        };
        assert!(compute_gantt_drag_outcome(&summary, true, GanttDragMode::Move, 1).is_none());
    }

    #[test]
    fn inverted_bar_normalizes_on_drag() {
        let inverted = GanttRowBar::Task {
            start: d(2026, 12, 8),
            end: d(2026, 12, 12),
            duration_days: 5,
            is_milestone: false,
            is_inverted: true,
            raw_start: Some(d(2026, 12, 12)),
            raw_end: Some(d(2026, 12, 8)),
        };
        let moved = compute_gantt_drag_outcome(&inverted, true, GanttDragMode::Move, 1).unwrap();
        assert_eq!(moved.start_col_value, Some(d(2026, 12, 9)));
        assert_eq!(moved.end_col_value, Some(d(2026, 12, 13)));
    }

    #[test]
    fn timeline_ticks_and_groups_cover_bounds_contiguously() {
        let today = d(2026, 12, 16);
        for scale in [GanttScale::Day, GanttScale::Week, GanttScale::Month] {
            let (ts, te) = compute_timeline_bounds(Some(d(2026, 12, 1)), Some(d(2026, 12, 20)), today, scale);
            assert!(ts <= d(2026, 12, 1));
            assert!(te >= d(2026, 12, 20));
            assert!(today >= ts && today <= te);

            let ticks = build_timeline_ticks(ts, te, today, scale);
            assert!(!ticks.is_empty());
            assert_eq!(ticks.first().unwrap().start, ts);
            assert_eq!(ticks.last().unwrap().end, te);
            assert!(ticks.iter().any(|t| t.contains_today));

            let groups = build_header_groups(ts, te, scale);
            assert!(!groups.is_empty());
            let total_group_w: f32 = groups.iter().map(|g| g.width_px).sum();
            let total_w = timeline_total_width_px(ts, te, scale);
            assert!((total_group_w - total_w).abs() < 0.1);
        }
    }
}
