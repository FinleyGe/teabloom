//! Pure domain projection for Kanban views (`ViewType::Kanban`).
//!
//! Groups matching rows into ordered lanes by a `ColType::SingleSelect` column:
//! 1. `Ungrouped` (leftmost, holds `NULL` / empty values; subject to `hide_empty_lanes`).
//! 2. Configured `SelectOption` choices in their exact schema order.
//! 3. `Orphan(value)` fallback lanes at the end for stored values no longer present in `choices`.
//!
//! Within each lane, cards follow the active view's `SortSpec` (or `sort_order`, then `id` when
//! unsorted), without mutating tree `parent_id` or `sort_order`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::model::{
    CellValue, ColType, ColumnSchema, KanbanViewConfig, RowId, SelectOption, SortDirection,
    TableSchema,
};
use crate::tree::TableSnapshot;

/// Default number of preview fields shown on each Kanban card when `card_columns` is empty.
pub const DEFAULT_KANBAN_CARD_FIELD_LIMIT: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum KanbanLaneKey {
    /// Empty / `NULL` value in the grouping column.
    Ungrouped,
    /// Defined `SelectOption` value in the grouping column.
    Option(String),
    /// Stored value that is no longer present in the grouping column's `choices`.
    Orphan(String),
}

impl KanbanLaneKey {
    /// Target `CellValue` written to the grouping column when dragging a card into this lane
    /// or creating a new row inside this lane.
    pub fn target_cell_value(&self) -> CellValue {
        match self {
            Self::Ungrouped => CellValue::Null,
            Self::Option(v) | Self::Orphan(v) => CellValue::Text(v.clone()),
        }
    }

    pub fn is_ungrouped(&self) -> bool {
        matches!(self, Self::Ungrouped)
    }

    pub fn is_orphan(&self) -> bool {
        matches!(self, Self::Orphan(_))
    }

    /// Stable string identifier suitable for GPUI element IDs.
    pub fn stable_id(&self) -> String {
        match self {
            Self::Ungrouped => "__ungrouped__".to_string(),
            Self::Option(v) => format!("opt:{v}"),
            Self::Orphan(v) => format!("orphan:{v}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct KanbanLane {
    pub key: KanbanLaneKey,
    /// Display label for the lane header (`None` for `Ungrouped`, which the UI localizes).
    pub label: Option<String>,
    /// Matching `SelectOption` metadata (custom colors) when `key` is `KanbanLaneKey::Option`.
    pub option: Option<SelectOption>,
    /// Ordered row IDs belonging to this lane.
    pub row_ids: Vec<RowId>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum KanbanBoardState {
    Ready {
        group_col: Box<ColumnSchema>,
        card_cols: Vec<ColumnSchema>,
        lanes: Vec<KanbanLane>,
        total_cards: usize,
        hidden_empty_lane_count: usize,
    },
    MissingGroupColumn {
        configured_name: String,
        available_select_cols: Vec<ColumnSchema>,
    },
}

/// Return all non-formula `ColType::SingleSelect` columns eligible for Kanban grouping.
pub fn available_kanban_group_columns(schema: &TableSchema) -> Vec<ColumnSchema> {
    schema
        .columns
        .iter()
        .filter(|c| c.col_type == ColType::SingleSelect && !c.is_formula)
        .cloned()
        .collect()
}

/// Resolve the default preview columns shown on each Kanban card when `card_columns` is empty:
/// the first 3 non-primary, non-group columns not listed in `hidden_columns`.
pub fn default_kanban_card_columns(
    schema: &TableSchema,
    group_col_name: &str,
    hidden_columns: &[String],
) -> Vec<ColumnSchema> {
    let primary_name = schema.primary_column().map(|c| c.name.as_str());
    let hidden: HashSet<&str> = hidden_columns.iter().map(String::as_str).collect();
    schema
        .columns
        .iter()
        .filter(|c| {
            Some(c.name.as_str()) != primary_name
                && c.name != group_col_name
                && !hidden.contains(c.name.as_str())
        })
        .take(DEFAULT_KANBAN_CARD_FIELD_LIMIT)
        .cloned()
        .collect()
}

/// Resolve the effective card preview columns for a Kanban board.
///
/// When `configured` is non-empty, resolves valid columns in `configured` order (deduplicated,
/// excluding the primary title column and the grouping column). When `configured` is empty,
/// falls back to [`default_kanban_card_columns`].
pub fn resolve_kanban_card_columns(
    schema: &TableSchema,
    group_col_name: &str,
    configured: &[String],
    hidden_columns: &[String],
) -> Vec<ColumnSchema> {
    if configured.is_empty() {
        return default_kanban_card_columns(schema, group_col_name, hidden_columns);
    }
    let primary_name = schema.primary_column().map(|c| c.name.as_str());
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for name in configured {
        if Some(name.as_str()) == primary_name || name == group_col_name {
            continue;
        }
        if !seen.insert(name.as_str()) {
            continue;
        }
        if let Some(col) = schema.column_by_name(name) {
            out.push(col.clone());
        }
    }
    out
}

/// Project `snapshot` into a deterministic [`KanbanBoardState`] according to `config`.
pub fn build_kanban_board(
    snapshot: &TableSnapshot,
    config: &KanbanViewConfig,
    hidden_columns: &[String],
) -> KanbanBoardState {
    let group_name = config.group_by_column.trim();
    let Some(group_col) = snapshot
        .schema
        .column_by_name(group_name)
        .filter(|c| c.col_type == ColType::SingleSelect && !c.is_formula)
        .cloned()
    else {
        return KanbanBoardState::MissingGroupColumn {
            configured_name: config.group_by_column.clone(),
            available_select_cols: available_kanban_group_columns(&snapshot.schema),
        };
    };

    let card_cols = resolve_kanban_card_columns(
        &snapshot.schema,
        &group_col.name,
        &config.card_columns,
        hidden_columns,
    );

    let ordered_row_ids = collect_flat_filtered_sorted_rows(snapshot);
    let total_cards = ordered_row_ids.len();

    let mut ungrouped_rows: Vec<RowId> = Vec::new();
    let mut choice_index: HashMap<&str, usize> =
        HashMap::with_capacity(group_col.options.choices.len());
    let mut option_lanes: Vec<KanbanLane> = group_col
        .options
        .choices
        .iter()
        .enumerate()
        .map(|(idx, opt)| {
            choice_index.insert(opt.value.as_str(), idx);
            KanbanLane {
                key: KanbanLaneKey::Option(opt.value.clone()),
                label: Some(opt.value.clone()),
                option: Some(opt.clone()),
                row_ids: Vec::new(),
            }
        })
        .collect();
    let mut orphan_buckets: BTreeMap<String, Vec<RowId>> = BTreeMap::new();

    for row_id in ordered_row_ids {
        let raw_val = snapshot
            .row(row_id)
            .map(|r| r.get(&group_col.name))
            .unwrap_or(&CellValue::Null);
        let value_str = match raw_val {
            CellValue::Null => None,
            CellValue::Text(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(s.as_str())
                }
            }
            other => {
                let disp = other.display_string();
                if disp.trim().is_empty() {
                    None
                } else {
                    orphan_buckets.entry(disp).or_default().push(row_id);
                    continue;
                }
            }
        };

        match value_str {
            None => ungrouped_rows.push(row_id),
            Some(v) => {
                if let Some(&idx) = choice_index.get(v) {
                    option_lanes[idx].row_ids.push(row_id);
                } else {
                    orphan_buckets
                        .entry(v.to_string())
                        .or_default()
                        .push(row_id);
                }
            }
        }
    }

    let mut all_lanes = Vec::with_capacity(1 + option_lanes.len() + orphan_buckets.len());
    // Decision 1A: Ungrouped lane is always leftmost (and subject to `hide_empty_lanes`).
    all_lanes.push(KanbanLane {
        key: KanbanLaneKey::Ungrouped,
        label: None,
        option: None,
        row_ids: ungrouped_rows,
    });
    all_lanes.extend(option_lanes);
    for (orphan_val, row_ids) in orphan_buckets {
        all_lanes.push(KanbanLane {
            key: KanbanLaneKey::Orphan(orphan_val.clone()),
            label: Some(orphan_val),
            option: None,
            row_ids,
        });
    }

    let mut hidden_empty_lane_count = 0usize;
    let lanes = if config.hide_empty_lanes {
        all_lanes
            .into_iter()
            .filter(|lane| {
                if lane.row_ids.is_empty() {
                    hidden_empty_lane_count += 1;
                    false
                } else {
                    true
                }
            })
            .collect()
    } else {
        all_lanes
    };

    KanbanBoardState::Ready {
        group_col: Box::new(group_col),
        card_cols,
        lanes,
        total_cards,
        hidden_empty_lane_count,
    }
}

/// Collect all rows matching `snapshot.filter_query` and `snapshot.foreign_key_filter` in flat
/// view-sort order (Decision 2A: active view `sort`, then `sort_order`, then `id`).
///
/// When `snapshot.flat_mode` is already true, `snapshot.tree.visible_rows` already contains this
/// exact sequence with zero context ancestors; otherwise we compute it directly so callers and
/// unit tests never depend on tree expansion state.
fn collect_flat_filtered_sorted_rows(snapshot: &TableSnapshot) -> Vec<RowId> {
    if snapshot.flat_mode {
        return snapshot
            .tree
            .visible_rows
            .iter()
            .filter(|vr| !vr.is_context_ancestor)
            .map(|vr| vr.row_id)
            .collect();
    }

    let query = snapshot.filter_query.trim().to_lowercase();
    let has_text_filter = !query.is_empty();
    let fk_filter = snapshot.foreign_key_filter.as_ref();

    let mut row_ids: Vec<RowId> = snapshot
        .rows
        .iter()
        .filter_map(|(&id, row)| {
            if let Some((col_name, target_id)) = fk_filter
                && row.get(col_name).as_row_id() != Some(*target_id)
            {
                return None;
            }
            if has_text_filter
                && !snapshot
                    .schema
                    .columns
                    .iter()
                    .any(|col| snapshot.cell_value(id, col).matches_query(&query))
            {
                return None;
            }
            Some(id)
        })
        .collect();

    let active_sorts: Vec<(
        &crate::model::ColumnSchema,
        crate::model::ColumnSortKey<'_>,
        SortDirection,
    )> = snapshot
        .sorts
        .iter()
        .filter(|s| s.direction != SortDirection::None)
        .filter_map(|s| {
            snapshot.schema.column_by_name(&s.column_name).map(|col| {
                (
                    col,
                    crate::model::ColumnSortKey::for_column(col),
                    s.direction,
                )
            })
        })
        .collect();

    row_ids.sort_by(|a_id, b_id| {
        let a = &snapshot.rows[a_id];
        let b = &snapshot.rows[b_id];
        for (col, sort_key, direction) in &active_sorts {
            let va = snapshot.cell_value(*a_id, col);
            let vb = snapshot.cell_value(*b_id, col);
            let ord = sort_key.compare(va, vb, *direction);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        a.sort_order
            .total_cmp(&b.sort_order)
            .then_with(|| a.id.cmp(&b.id))
    });

    row_ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ColumnOptions, RowData, SortSpec, ViewConfig, ViewType};
    use crate::seed::build_sample_todos_snapshot;

    #[test]
    fn view_config_namespace_round_trip_preserves_parallel_keys() {
        // Legacy JSON without `kanban` deserializes cleanly.
        let legacy_json = r#"{"filter_query":"tea","hidden_columns":["notes"]}"#;
        let legacy: ViewConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.filter_query, "tea");
        assert!(legacy.kanban.is_none());
        assert!(legacy.extra.is_empty());

        // Parallel P1-1 (`filters`, `group_by`) + P1-3a (`kanban`) + unknown future namespaces coexist without loss.
        let combined_json = serde_json::json!({
            "filter_query": "urgent",
            "show_row_numbers": true,
            "filters": {
                "combinator": "and",
                "rules": [{"column": "priority", "op": "eq", "value": "High"}]
            },
            "group_by": {"column": "status"},
            "kanban": {
                "group_by_column": "status",
                "card_columns": ["priority", "due_date"],
                "hide_empty_lanes": true
            },
            "future_view": {"zoom": "week"}
        });
        let parsed: ViewConfig = serde_json::from_value(combined_json).unwrap();
        assert_eq!(parsed.filter_query, "urgent");
        assert_eq!(
            parsed.kanban,
            Some(KanbanViewConfig {
                group_by_column: "status".to_string(),
                card_columns: vec!["priority".to_string(), "due_date".to_string()],
                hide_empty_lanes: true,
            })
        );
        assert!(parsed.filters.is_some());
        assert_eq!(
            parsed.group_by.as_ref().map(|g| g.column.as_str()),
            Some("status")
        );
        assert!(parsed.extra.contains_key("future_view"));

        let reserialized = serde_json::to_value(&parsed).unwrap();
        assert_eq!(
            reserialized["filters"]["rules"][0]["column"],
            serde_json::json!("priority")
        );
        assert_eq!(reserialized["group_by"]["column"], serde_json::json!("status"));
        assert_eq!(reserialized["kanban"]["group_by_column"], "status");
        assert_eq!(reserialized["kanban"]["hide_empty_lanes"], true);
        assert_eq!(reserialized["future_view"]["zoom"], "week");
    }

    #[test]
    fn view_type_kanban_parse_and_serde() {
        assert_eq!(ViewType::parse("kanban").unwrap(), ViewType::Kanban);
        assert_eq!(ViewType::Kanban.as_str(), "kanban");
        let json = serde_json::to_string(&ViewType::Kanban).unwrap();
        assert_eq!(json, "\"kanban\"");
        let parsed: ViewType = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ViewType::Kanban);
    }

    #[test]
    fn build_kanban_board_orders_lanes_handles_ungrouped_and_orphans() {
        let mut snap = build_sample_todos_snapshot();
        // Inject an ungrouped row and an orphan-status row.
        let ungrouped = RowData {
            id: 9001,
            parent_id: None,
            sort_order: 50.0,
            row_version: 1,
            values: BTreeMap::from([
                ("title".to_string(), CellValue::Text("Inbox item".into())),
                ("status".to_string(), CellValue::Null),
            ]),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        snap.upsert_row(ungrouped);

        let orphan = RowData {
            id: 9002,
            parent_id: None,
            sort_order: 60.0,
            row_version: 1,
            values: BTreeMap::from([
                ("title".to_string(), CellValue::Text("Archived task".into())),
                (
                    "status".to_string(),
                    CellValue::Text("LegacyArchived".into()),
                ),
            ]),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        snap.upsert_row(orphan);

        let cfg = KanbanViewConfig {
            group_by_column: "status".to_string(),
            card_columns: Vec::new(),
            hide_empty_lanes: false,
        };
        let state = build_kanban_board(&snap, &cfg, &[]);
        let KanbanBoardState::Ready {
            group_col,
            card_cols,
            lanes,
            total_cards,
            hidden_empty_lane_count,
        } = state
        else {
            panic!("expected Ready board");
        };

        assert_eq!(group_col.name, "status");
        assert_eq!(hidden_empty_lane_count, 0);
        assert_eq!(total_cards, snap.total_rows());
        // Card cols should exclude primary ("title") and group col ("status"), max 3.
        assert!(!card_cols.is_empty() && card_cols.len() <= 3);
        assert!(card_cols.iter().all(|c| c.name != "title" && c.name != "status"));

        // Lane 0 is always Ungrouped (Decision 1A).
        assert_eq!(lanes[0].key, KanbanLaneKey::Ungrouped);
        assert!(lanes[0].row_ids.contains(&9001));

        // Middle lanes follow schema choices order exactly.
        let choice_names: Vec<String> = group_col
            .options
            .choices
            .iter()
            .map(|c| c.value.clone())
            .collect();
        for (i, expected) in choice_names.iter().enumerate() {
            assert_eq!(lanes[i + 1].key, KanbanLaneKey::Option(expected.clone()));
        }

        // Last lane is the Orphan lane.
        let last = lanes.last().unwrap();
        assert_eq!(last.key, KanbanLaneKey::Orphan("LegacyArchived".into()));
        assert_eq!(last.row_ids, vec![9002]);
    }

    #[test]
    fn build_kanban_board_respects_hide_empty_lanes_filter_and_sort() {
        let mut snap = build_sample_todos_snapshot();
        snap.set_flat_mode(true);
        // Set sort descending by title.
        snap.set_sort(Some(SortSpec {
            column_name: "title".to_string(),
            direction: SortDirection::Descending,
        }));

        let cfg = KanbanViewConfig {
            group_by_column: "status".to_string(),
            card_columns: vec!["priority".to_string(), "status".to_string()],
            hide_empty_lanes: true,
        };
        let state = build_kanban_board(&snap, &cfg, &[]);
        let KanbanBoardState::Ready {
            card_cols,
            lanes,
            hidden_empty_lane_count,
            ..
        } = state
        else {
            panic!("expected Ready board");
        };

        // Ungrouped is empty in sample todos, so hide_empty_lanes hides it.
        assert!(hidden_empty_lane_count >= 1);
        assert!(lanes.iter().all(|l| !l.row_ids.is_empty()));
        // `status` (group col) is filtered out from card_cols.
        assert_eq!(card_cols.len(), 1);
        assert_eq!(card_cols[0].name, "priority");

        // Within each lane, cards are sorted descending by title.
        for lane in &lanes {
            let titles: Vec<String> = lane
                .row_ids
                .iter()
                .map(|id| snap.row(*id).unwrap().get("title").display_string())
                .collect();
            let mut sorted = titles.clone();
            sorted.sort_by_key(|a| std::cmp::Reverse(a.to_lowercase()));
            assert_eq!(titles, sorted);
        }
    }

    #[test]
    fn build_kanban_board_degrades_gracefully_when_group_column_missing_or_wrong_type() {
        let snap = build_sample_todos_snapshot();
        // Missing column
        let cfg = KanbanViewConfig {
            group_by_column: "deleted_col".to_string(),
            ..Default::default()
        };
        match build_kanban_board(&snap, &cfg, &[]) {
            KanbanBoardState::MissingGroupColumn {
                configured_name,
                available_select_cols,
            } => {
                assert_eq!(configured_name, "deleted_col");
                assert!(!available_select_cols.is_empty());
            }
            KanbanBoardState::Ready { .. } => panic!("expected MissingGroupColumn"),
        }

        // Wrong type (Text column "title")
        let cfg_text = KanbanViewConfig {
            group_by_column: "title".to_string(),
            ..Default::default()
        };
        assert!(matches!(
            build_kanban_board(&snap, &cfg_text, &[]),
            KanbanBoardState::MissingGroupColumn { .. }
        ));
    }

    #[test]
    fn lane_key_target_cell_value_maps_ungrouped_to_null() {
        assert_eq!(KanbanLaneKey::Ungrouped.target_cell_value(), CellValue::Null);
        assert_eq!(
            KanbanLaneKey::Option("Done".into()).target_cell_value(),
            CellValue::Text("Done".into())
        );
        assert_eq!(
            KanbanLaneKey::Orphan("Old".into()).target_cell_value(),
            CellValue::Text("Old".into())
        );

        let _ = ColumnOptions::default();
    }

    #[test]
    fn build_kanban_board_descending_sort_keeps_nulls_and_errors_last() {
        let mut snap = build_sample_todos_snapshot();
        // Keep tree mode (flat_mode = false) so kanban exercises collect_flat_filtered_sorted_rows.
        snap.set_flat_mode(false);
        let mut rows_to_insert = Vec::new();
        for (id, title, due) in [
            (9101, "Null Due", CellValue::Null),
            (
                9102,
                "Err Due",
                CellValue::Error(crate::model::FormulaError::Runtime("bad".into())),
            ),
            (
                9103,
                "Late Due",
                CellValue::Date(chrono::NaiveDate::from_ymd_opt(2099, 12, 31).unwrap()),
            ),
        ] {
            rows_to_insert.push(RowData {
                id,
                parent_id: None,
                sort_order: id as f64,
                row_version: 1,
                values: BTreeMap::from([
                    ("title".to_string(), CellValue::Text(title.into())),
                    ("status".to_string(), CellValue::Text("Todo".into())),
                    ("due_date".to_string(), due),
                ]),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            });
        }
        for r in rows_to_insert {
            snap.upsert_row(r);
        }

        snap.set_sort(Some(SortSpec {
            column_name: "due_date".to_string(),
            direction: SortDirection::Descending,
        }));

        let cfg = KanbanViewConfig {
            group_by_column: "status".to_string(),
            card_columns: vec!["due_date".to_string()],
            hide_empty_lanes: false,
        };
        let KanbanBoardState::Ready { lanes, .. } = build_kanban_board(&snap, &cfg, &[]) else {
            panic!("expected Ready board");
        };
        let todo_lane = lanes
            .iter()
            .find(|l| l.key == KanbanLaneKey::Option("Todo".into()))
            .expect("Todo lane");
        assert_eq!(todo_lane.row_ids.first().copied(), Some(9103));
        let len = todo_lane.row_ids.len();
        assert_eq!(todo_lane.row_ids[len - 2], 9102); // Error before Null, both last
        assert_eq!(todo_lane.row_ids[len - 1], 9101); // Null strictly last
    }

    #[test]
    fn kanban_lane_supports_multi_column_sort_with_nulls_last() {
        let mut snap = build_sample_todos_snapshot();
        for (id, title, due, est) in [
            (
                9201,
                "A",
                CellValue::Date(chrono::NaiveDate::from_ymd_opt(2026, 6, 1).unwrap()),
                CellValue::Number(10.0),
            ),
            (
                9202,
                "B",
                CellValue::Date(chrono::NaiveDate::from_ymd_opt(2026, 6, 1).unwrap()),
                CellValue::Number(2.0),
            ),
            (
                9203,
                "C",
                CellValue::Date(chrono::NaiveDate::from_ymd_opt(2026, 6, 1).unwrap()),
                CellValue::Null,
            ),
            (
                9204,
                "D",
                CellValue::Date(chrono::NaiveDate::from_ymd_opt(2026, 5, 1).unwrap()),
                CellValue::Number(99.0),
            ),
        ] {
            snap.upsert_row(RowData {
                id,
                parent_id: None,
                sort_order: id as f64,
                row_version: 1,
                values: BTreeMap::from([
                    ("title".to_string(), CellValue::Text(title.into())),
                    ("status".to_string(), CellValue::Text("Todo".into())),
                    ("due_date".to_string(), due),
                    ("est_hours".to_string(), est),
                ]),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            });
        }

        snap.set_sorts(vec![
            SortSpec {
                column_name: "due_date".into(),
                direction: SortDirection::Ascending,
            },
            SortSpec {
                column_name: "est_hours".into(),
                direction: SortDirection::Descending,
            },
        ]);

        let cfg = KanbanViewConfig {
            group_by_column: "status".into(),
            card_columns: vec!["due_date".into(), "est_hours".into()],
            hide_empty_lanes: false,
        };
        let KanbanBoardState::Ready { lanes, .. } = build_kanban_board(&snap, &cfg, &[]) else {
            panic!("expected Ready board");
        };
        let todo_lane = lanes
            .iter()
            .find(|l| l.key == KanbanLaneKey::Option("Todo".into()))
            .expect("Todo lane");
        let pos = |id: RowId| todo_lane.row_ids.iter().position(|&r| r == id).unwrap();
        // 9204 (05-01) < 9201 (06-01, 10h) < 9202 (06-01, 2h) < 9203 (06-01, Null)
        assert!(pos(9204) < pos(9201));
        assert!(pos(9201) < pos(9202));
        assert!(pos(9202) < pos(9203));
    }

    #[test]
    fn kanban_lane_sorts_cards_by_single_select_custom_choice_order() {
        let mut snap = build_sample_todos_snapshot();
        // Ensure priority choices are non-alphabetical: High (0) -> Medium (1) -> Low (2)
        snap.update_column_local(
            "priority",
            &crate::model::ColumnUpdatePatch {
                display_name: None,
                col_type: None,
                options: Some(ColumnOptions {
                    choices: vec![
                        SelectOption::new("High", Some("red")),
                        SelectOption::new("Medium", Some("amber")),
                        SelectOption::new("Low", Some("blue")),
                    ],
                    ..Default::default()
                }),
                width_px: None,
            },
        )
        .expect("update priority choices");

        for (id, title, prio) in [
            (9301, "CardNull", CellValue::Null),
            (9302, "CardLow", CellValue::Text("Low".into())),
            (9303, "CardOrphan", CellValue::Text("LegacyPrio".into())),
            (9304, "CardHigh", CellValue::Text("High".into())),
            (9305, "CardMed", CellValue::Text("Medium".into())),
        ] {
            snap.upsert_row(RowData {
                id,
                parent_id: None,
                sort_order: id as f64,
                row_version: 1,
                values: BTreeMap::from([
                    ("title".to_string(), CellValue::Text(title.into())),
                    ("status".to_string(), CellValue::Text("Done".into())),
                    ("priority".to_string(), prio),
                ]),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            });
        }

        let cfg = KanbanViewConfig {
            group_by_column: "status".into(),
            card_columns: vec!["priority".into()],
            hide_empty_lanes: false,
        };

        // Ascending: High (9304) < Medium (9305) < Low (9302) < Orphan (9303) < Null (9301)
        snap.set_sorts(vec![SortSpec {
            column_name: "priority".into(),
            direction: SortDirection::Ascending,
        }]);
        let KanbanBoardState::Ready { lanes, .. } = build_kanban_board(&snap, &cfg, &[]) else {
            panic!("expected Ready board");
        };
        let done_lane = lanes
            .iter()
            .find(|l| l.key == KanbanLaneKey::Option("Done".into()))
            .expect("Done lane");
        let pos = |id: RowId| done_lane.row_ids.iter().position(|&r| r == id).unwrap();
        assert!(pos(9304) < pos(9305));
        assert!(pos(9305) < pos(9302));
        assert!(pos(9302) < pos(9303));
        assert!(pos(9303) < pos(9301));

        // Descending: Low (9302) < Medium (9305) < High (9304) < Orphan (9303) < Null (9301)
        snap.set_sorts(vec![SortSpec {
            column_name: "priority".into(),
            direction: SortDirection::Descending,
        }]);
        let KanbanBoardState::Ready { lanes, .. } = build_kanban_board(&snap, &cfg, &[]) else {
            panic!("expected Ready board");
        };
        let done_lane = lanes
            .iter()
            .find(|l| l.key == KanbanLaneKey::Option("Done".into()))
            .expect("Done lane");
        let pos = |id: RowId| done_lane.row_ids.iter().position(|&r| r == id).unwrap();
        assert!(pos(9302) < pos(9305));
        assert!(pos(9305) < pos(9304));
        assert!(pos(9304) < pos(9303));
        assert!(pos(9303) < pos(9301));
    }
}
