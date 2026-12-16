use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use chrono::Utc;

use crate::error::CoreError;
use crate::ident::RESERVED_COLUMNS;
use crate::model::{
    CellValue, ColumnSchema, RowData, RowId, TableSchema, build_default_row_values,
};
use crate::tree::{SORT_ORDER_STEP, TableSnapshot};

use super::{
    IMPORT_MAX_COLLECTED_ERRORS, ImportColumnMapping, ImportColumnTarget, ImportCommitPlan,
    ImportErrorKind, ImportMappingConfig, ImportRawCell, ImportRowError, ImportValidationReport,
    MAX_IMPORT_ROWS, ParsedImportTable, PlannedImportRow,
};

/// Automatically match parsed file headers to writable columns of `schema`:
/// 1. When `schema.tree_enabled && restore_hierarchy`: `"id"` -> `SourceId`, `"parent_id"` -> `SourceParentId`.
/// 2. Exact physical column `name` match.
/// 3. Case-insensitive `display_name` match.
/// 4. Everything else defaults to `ImportColumnTarget::Ignore`.
pub fn auto_map_columns(
    schema: &TableSchema,
    headers: &[String],
    restore_hierarchy: bool,
) -> ImportMappingConfig {
    let effective_hierarchy = schema.tree_enabled && restore_hierarchy;
    let writable_cols: Vec<&ColumnSchema> = schema
        .columns
        .iter()
        .filter(|c| !c.is_virtual())
        .filter(|c| !RESERVED_COLUMNS.contains(&c.name.as_str()))
        .collect();

    let mut targets: Vec<ImportColumnTarget> = vec![ImportColumnTarget::Ignore; headers.len()];
    let mut used_cols: HashSet<&str> = HashSet::new();
    let mut used_source_id = false;
    let mut used_parent_id = false;

    // Pass 0: hierarchy metadata columns (`id`, `parent_id`).
    if effective_hierarchy {
        for (idx, raw_header) in headers.iter().enumerate() {
            let trimmed = raw_header.trim();
            if !used_source_id && trimmed.eq_ignore_ascii_case("id") {
                targets[idx] = ImportColumnTarget::SourceId;
                used_source_id = true;
            } else if !used_parent_id && trimmed.eq_ignore_ascii_case("parent_id") {
                targets[idx] = ImportColumnTarget::SourceParentId;
                used_parent_id = true;
            }
        }
    }

    // Pass 1: exact physical `col.name` match.
    for (idx, raw_header) in headers.iter().enumerate() {
        if targets[idx] != ImportColumnTarget::Ignore {
            continue;
        }
        let trimmed = raw_header.trim();
        if let Some(col) = writable_cols
            .iter()
            .find(|c| c.name == trimmed && !used_cols.contains(c.name.as_str()))
        {
            targets[idx] = ImportColumnTarget::Column(col.name.clone());
            used_cols.insert(col.name.as_str());
        }
    }

    // Pass 2: case-insensitive `col.display_name` match.
    for (idx, raw_header) in headers.iter().enumerate() {
        if targets[idx] != ImportColumnTarget::Ignore {
            continue;
        }
        let lower = raw_header.trim().to_lowercase();
        if lower.is_empty() {
            continue;
        }
        if let Some(col) = writable_cols.iter().find(|c| {
            c.display_name.trim().to_lowercase() == lower && !used_cols.contains(c.name.as_str())
        }) {
            targets[idx] = ImportColumnTarget::Column(col.name.clone());
            used_cols.insert(col.name.as_str());
        }
    }

    let mappings = headers
        .iter()
        .enumerate()
        .zip(targets)
        .map(|((source_index, source_header), target)| ImportColumnMapping {
            source_index,
            source_header: source_header.clone(),
            target,
        })
        .collect();

    ImportMappingConfig {
        restore_hierarchy: effective_hierarchy,
        mappings,
    }
}

/// Strictly validate all mappings, cell values (including 2A enum enforcement), and
/// (when `restore_hierarchy` is enabled) tree IDs, parent references, and cycle freedom.
///
/// Enforces decision 1A (All-or-Nothing): returns `plan: Some(...)` only when zero errors occur.
pub fn validate_and_plan_import(
    schema: &TableSchema,
    parsed: &ParsedImportTable,
    mapping: &ImportMappingConfig,
) -> ImportValidationReport {
    let total_rows = parsed.rows.len();
    let mut errors: Vec<ImportRowError> = Vec::new();
    let mut total_error_count: usize = 0;

    let push_error = |errors: &mut Vec<ImportRowError>,
                      total_error_count: &mut usize,
                      err: ImportRowError| {
        *total_error_count += 1;
        if errors.len() < IMPORT_MAX_COLLECTED_ERRORS {
            errors.push(err);
        }
    };

    if total_rows == 0 {
        push_error(
            &mut errors,
            &mut total_error_count,
            ImportRowError {
                kind: ImportErrorKind::EmptyFile,
                source_line: None,
                column: None,
                raw_value: None,
                expected: Some("at least 1 data row".to_string()),
                message: "import file contains no data rows".to_string(),
            },
        );
        return ImportValidationReport {
            total_rows: 0,
            valid_rows: 0,
            total_error_count,
            errors,
            plan: None,
        };
    }

    if total_rows > MAX_IMPORT_ROWS {
        push_error(
            &mut errors,
            &mut total_error_count,
            ImportRowError {
                kind: ImportErrorKind::RowLimitExceeded,
                source_line: None,
                column: None,
                raw_value: Some(total_rows.to_string()),
                expected: Some(format!("<= {MAX_IMPORT_ROWS} rows")),
                message: format!("row count ({total_rows}) exceeds limit of {MAX_IMPORT_ROWS}"),
            },
        );
        return ImportValidationReport {
            total_rows,
            valid_rows: 0,
            total_error_count,
            errors,
            plan: None,
        };
    }

    let effective_hierarchy = schema.tree_enabled && mapping.restore_hierarchy;
    let mut seen_targets: HashSet<ImportColumnTarget> = HashSet::new();
    let mut mapped_data_cols: Vec<(usize, &ColumnSchema)> = Vec::new();
    let mut source_id_col: Option<(usize, &str)> = None;
    let mut parent_id_col: Option<(usize, &str)> = None;

    for m in &mapping.mappings {
        match &m.target {
            ImportColumnTarget::Ignore => continue,
            ImportColumnTarget::SourceId => {
                if !effective_hierarchy {
                    push_error(
                        &mut errors,
                        &mut total_error_count,
                        ImportRowError {
                            kind: ImportErrorKind::ReadOnlyOrReservedTarget,
                            source_line: None,
                            column: Some(m.source_header.clone()),
                            raw_value: None,
                            expected: Some("writable column or ignore".to_string()),
                            message: "source id mapping requires hierarchy restore on a tree table"
                                .to_string(),
                        },
                    );
                    continue;
                }
                if !seen_targets.insert(m.target.clone()) {
                    push_error(
                        &mut errors,
                        &mut total_error_count,
                        ImportRowError {
                            kind: ImportErrorKind::DuplicateTargetMapping,
                            source_line: None,
                            column: Some("id".to_string()),
                            raw_value: Some(m.source_header.clone()),
                            expected: Some("unique target mapping".to_string()),
                            message: "multiple source columns mapped to `id`".to_string(),
                        },
                    );
                    continue;
                }
                source_id_col = Some((m.source_index, m.source_header.as_str()));
            }
            ImportColumnTarget::SourceParentId => {
                if !effective_hierarchy {
                    push_error(
                        &mut errors,
                        &mut total_error_count,
                        ImportRowError {
                            kind: ImportErrorKind::ReadOnlyOrReservedTarget,
                            source_line: None,
                            column: Some(m.source_header.clone()),
                            raw_value: None,
                            expected: Some("writable column or ignore".to_string()),
                            message:
                                "source parent_id mapping requires hierarchy restore on a tree table"
                                    .to_string(),
                        },
                    );
                    continue;
                }
                if !seen_targets.insert(m.target.clone()) {
                    push_error(
                        &mut errors,
                        &mut total_error_count,
                        ImportRowError {
                            kind: ImportErrorKind::DuplicateTargetMapping,
                            source_line: None,
                            column: Some("parent_id".to_string()),
                            raw_value: Some(m.source_header.clone()),
                            expected: Some("unique target mapping".to_string()),
                            message: "multiple source columns mapped to `parent_id`".to_string(),
                        },
                    );
                    continue;
                }
                parent_id_col = Some((m.source_index, m.source_header.as_str()));
            }
            ImportColumnTarget::Column(col_name) => {
                if !seen_targets.insert(m.target.clone()) {
                    push_error(
                        &mut errors,
                        &mut total_error_count,
                        ImportRowError {
                            kind: ImportErrorKind::DuplicateTargetMapping,
                            source_line: None,
                            column: Some(col_name.clone()),
                            raw_value: Some(m.source_header.clone()),
                            expected: Some("unique target column".to_string()),
                            message: format!(
                                "multiple source columns mapped to target column `{col_name}`"
                            ),
                        },
                    );
                    continue;
                }
                if RESERVED_COLUMNS.contains(&col_name.as_str()) {
                    push_error(
                        &mut errors,
                        &mut total_error_count,
                        ImportRowError {
                            kind: ImportErrorKind::ReadOnlyOrReservedTarget,
                            source_line: None,
                            column: Some(col_name.clone()),
                            raw_value: Some(m.source_header.clone()),
                            expected: Some("writable physical column".to_string()),
                            message: format!(
                                "reserved system column `{col_name}` cannot be mapped as a data column"
                            ),
                        },
                    );
                    continue;
                }
                match schema.column_by_name(col_name) {
                    Some(col) if !col.is_virtual() => {
                        mapped_data_cols.push((m.source_index, col));
                    }
                    Some(col) => {
                        push_error(
                            &mut errors,
                            &mut total_error_count,
                            ImportRowError {
                                kind: ImportErrorKind::ReadOnlyOrReservedTarget,
                                source_line: None,
                                column: Some(col.name.clone()),
                                raw_value: Some(m.source_header.clone()),
                                expected: Some("writable physical column".to_string()),
                                message: if col.is_system_timestamp() {
                                    format!(
                                        "system timestamp column `{}` is read-only and cannot be imported",
                                        col.name
                                    )
                                } else {
                                    format!(
                                        "formula column `{}` is read-only and cannot be imported",
                                        col.name
                                    )
                                },
                            },
                        );
                    }
                    None => {
                        push_error(
                            &mut errors,
                            &mut total_error_count,
                            ImportRowError {
                                kind: ImportErrorKind::ReadOnlyOrReservedTarget,
                                source_line: None,
                                column: Some(col_name.clone()),
                                raw_value: Some(m.source_header.clone()),
                                expected: Some("existing column in target table".to_string()),
                                message: format!(
                                    "unknown target column `{col_name}` in table `{}`",
                                    schema.name
                                ),
                            },
                        );
                    }
                }
            }
        }
    }

    if mapped_data_cols.is_empty() {
        push_error(
            &mut errors,
            &mut total_error_count,
            ImportRowError {
                kind: ImportErrorKind::NoMappedColumns,
                source_line: None,
                column: None,
                raw_value: None,
                expected: Some("at least 1 mapped writable column".to_string()),
                message: "map at least one source column to a table column".to_string(),
            },
        );
    }

    if effective_hierarchy && (source_id_col.is_none() || parent_id_col.is_none()) {
        push_error(
            &mut errors,
            &mut total_error_count,
            ImportRowError {
                kind: ImportErrorKind::MissingHierarchyColumn,
                source_line: None,
                column: None,
                raw_value: None,
                expected: Some("both `id` and `parent_id` columns mapped".to_string()),
                message: "hierarchy restore requires mapping both Source ID (`id`) and Source Parent ID (`parent_id`)".to_string(),
            },
        );
    }

    // Stop before cell validation if structural mapping errors exist.
    if total_error_count > 0 {
        return ImportValidationReport {
            total_rows,
            valid_rows: 0,
            total_error_count,
            errors,
            plan: None,
        };
    }

    let default_values = build_default_row_values(schema, None);
    let mut staged_rows: Vec<PlannedImportRow> = Vec::with_capacity(total_rows);
    let mut row_has_error: Vec<bool> = vec![false; total_rows];

    for (row_idx, row) in parsed.rows.iter().enumerate() {
        let mut values: BTreeMap<String, CellValue> = default_values.clone();

        for &(src_idx, col) in &mapped_data_cols {
            let raw_cell = row.cells.get(src_idx);
            let parsed_val = match raw_cell {
                Some(ImportRawCell::Csv(s)) => {
                    CellValue::parse_from_input(&col.name, col.col_type, s, &col.options)
                }
                Some(ImportRawCell::Json(v)) => CellValue::from_json_for_column(col, v),
                None => CellValue::parse_from_input(&col.name, col.col_type, "", &col.options),
            };
            match parsed_val {
                Ok(val) => {
                    values.insert(col.name.clone(), val);
                }
                Err(err) => {
                    row_has_error[row_idx] = true;
                    let (expected, detail) = match err {
                        CoreError::InvalidValue {
                            expected, detail, ..
                        } => (Some(expected), detail),
                        other => (None, other.to_string()),
                    };
                    push_error(
                        &mut errors,
                        &mut total_error_count,
                        ImportRowError {
                            kind: ImportErrorKind::InvalidCellValue,
                            source_line: Some(row.source_line),
                            column: Some(col.name.clone()),
                            raw_value: raw_cell.map(ImportRawCell::preview_string),
                            expected,
                            message: detail,
                        },
                    );
                }
            }
        }

        let mut source_key: Option<String> = None;
        let mut parent_source_key: Option<String> = None;

        if effective_hierarchy {
            if let Some((src_idx, hdr)) = source_id_col {
                let raw_cell = row.cells.get(src_idx);
                match normalize_source_key(raw_cell) {
                    Ok(Some(k)) => source_key = Some(k),
                    Ok(None) => {
                        row_has_error[row_idx] = true;
                        push_error(
                            &mut errors,
                            &mut total_error_count,
                            ImportRowError {
                                kind: ImportErrorKind::InvalidSourceId,
                                source_line: Some(row.source_line),
                                column: Some(hdr.to_string()),
                                raw_value: raw_cell.map(ImportRawCell::preview_string),
                                expected: Some("non-empty integer or text source ID".to_string()),
                                message: "source ID cannot be empty when restoring hierarchy"
                                    .to_string(),
                            },
                        );
                    }
                    Err(msg) => {
                        row_has_error[row_idx] = true;
                        push_error(
                            &mut errors,
                            &mut total_error_count,
                            ImportRowError {
                                kind: ImportErrorKind::InvalidSourceId,
                                source_line: Some(row.source_line),
                                column: Some(hdr.to_string()),
                                raw_value: raw_cell.map(ImportRawCell::preview_string),
                                expected: Some("integer or text source ID".to_string()),
                                message: msg,
                            },
                        );
                    }
                }
            }

            if let Some((src_idx, hdr)) = parent_id_col {
                let raw_cell = row.cells.get(src_idx);
                match normalize_source_key(raw_cell) {
                    Ok(opt) => parent_source_key = opt,
                    Err(msg) => {
                        row_has_error[row_idx] = true;
                        push_error(
                            &mut errors,
                            &mut total_error_count,
                            ImportRowError {
                                kind: ImportErrorKind::InvalidSourceId,
                                source_line: Some(row.source_line),
                                column: Some(hdr.to_string()),
                                raw_value: raw_cell.map(ImportRawCell::preview_string),
                                expected: Some("integer, text, or empty parent ID".to_string()),
                                message: msg,
                            },
                        );
                    }
                }
            }
        }

        staged_rows.push(PlannedImportRow {
            source_line: row.source_line,
            source_key,
            parent_source_key,
            depth: 0,
            values,
        });
    }

    let ordered_rows = if effective_hierarchy {
        let mut key_to_first: HashMap<String, (usize, usize)> = HashMap::with_capacity(total_rows);
        let mut duplicate_indices: HashSet<usize> = HashSet::new();
        let id_col_name = source_id_col.map(|(_, h)| h.to_string());
        let parent_col_name = parent_id_col.map(|(_, h)| h.to_string());

        for (idx, row) in staged_rows.iter().enumerate() {
            if let Some(ref key) = row.source_key {
                if let Some(&(_, first_line)) = key_to_first.get(key) {
                    row_has_error[idx] = true;
                    duplicate_indices.insert(idx);
                    push_error(
                        &mut errors,
                        &mut total_error_count,
                        ImportRowError {
                            kind: ImportErrorKind::DuplicateSourceId,
                            source_line: Some(row.source_line),
                            column: id_col_name.clone(),
                            raw_value: Some(key.clone()),
                            expected: Some("unique source ID within file".to_string()),
                            message: format!(
                                "duplicate source ID `{key}` (first seen on line {first_line})"
                            ),
                        },
                    );
                } else {
                    key_to_first.insert(key.clone(), (idx, row.source_line));
                }
            }
        }

        // Build Kahn topological graph over non-duplicate nodes with valid source keys.
        let mut in_degree: Vec<usize> = vec![0; total_rows];
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); total_rows];
        let mut active_node: Vec<bool> = vec![false; total_rows];

        for (idx, row) in staged_rows.iter().enumerate() {
            if duplicate_indices.contains(&idx) || row.source_key.is_none() {
                continue;
            }
            active_node[idx] = true;
            if let Some(ref pk) = row.parent_source_key {
                if let Some(&(parent_idx, _)) = key_to_first.get(pk) {
                    in_degree[idx] = 1;
                    children[parent_idx].push(idx);
                } else {
                    // Keep `active_node[idx] = true` with `in_degree[idx] == 0` so Kahn BFS
                    // still traverses this dangling root's acyclic descendants instead of
                    // falsely flagging them as `HierarchyCycle`. The overall commit remains
                    // blocked because `total_error_count` is incremented here.
                    row_has_error[idx] = true;
                    push_error(
                        &mut errors,
                        &mut total_error_count,
                        ImportRowError {
                            kind: ImportErrorKind::DanglingParentId,
                            source_line: Some(row.source_line),
                            column: parent_col_name.clone(),
                            raw_value: Some(pk.clone()),
                            expected: Some("an existing source ID in this file".to_string()),
                            message: format!(
                                "parent_id `{pk}` does not match any source ID in this file"
                            ),
                        },
                    );
                }
            }
        }

        // Layered Kahn BFS: parents strictly precede children; children of any parent preserve
        // their exact relative order from the source file.
        let mut queue: VecDeque<(usize, u16)> = VecDeque::new();
        for idx in 0..total_rows {
            if active_node[idx] && in_degree[idx] == 0 {
                queue.push_back((idx, 0));
            }
        }

        let mut topo_order: Vec<(usize, u16)> = Vec::with_capacity(total_rows);
        while let Some((u, depth)) = queue.pop_front() {
            topo_order.push((u, depth));
            for &child in &children[u] {
                if active_node[child] && in_degree[child] > 0 {
                    in_degree[child] -= 1;
                    if in_degree[child] == 0 {
                        queue.push_back((child, depth.saturating_add(1)));
                    }
                }
            }
        }

        // Any remaining active node with `in_degree > 0` belongs to or depends on a cycle.
        for idx in 0..total_rows {
            if active_node[idx] && in_degree[idx] > 0 {
                row_has_error[idx] = true;
                let row = &staged_rows[idx];
                push_error(
                    &mut errors,
                    &mut total_error_count,
                    ImportRowError {
                        kind: ImportErrorKind::HierarchyCycle,
                        source_line: Some(row.source_line),
                        column: parent_col_name.clone(),
                        raw_value: row.parent_source_key.clone(),
                        expected: Some("acyclic parent hierarchy".to_string()),
                        message: format!(
                            "hierarchy cycle detected involving source ID `{}`",
                            row.source_key.as_deref().unwrap_or("")
                        ),
                    },
                );
            }
        }

        if total_error_count == 0 {
            let mut slot_rows: Vec<Option<PlannedImportRow>> =
                staged_rows.into_iter().map(Some).collect();
            let mut out = Vec::with_capacity(topo_order.len());
            for (idx, depth) in topo_order {
                if let Some(mut row) = slot_rows[idx].take() {
                    row.depth = depth;
                    out.push(row);
                }
            }
            out
        } else {
            Vec::new()
        }
    } else {
        staged_rows
    };

    let valid_rows = row_has_error.iter().filter(|&&has_err| !has_err).count();
    let plan = if total_error_count == 0 && !ordered_rows.is_empty() {
        Some(ImportCommitPlan {
            restore_hierarchy: effective_hierarchy,
            rows: ordered_rows,
        })
    } else {
        None
    };

    ImportValidationReport {
        total_rows,
        valid_rows,
        total_error_count,
        errors,
        plan,
    }
}

/// Apply a validated `ImportCommitPlan` directly to an in-memory `TableSnapshot`
/// (used by `DemoInMemory` mode with identical topology, `RowId` remapping, and `sort_order` semantics).
pub fn apply_import_plan_local(
    snapshot: &mut TableSnapshot,
    next_row_id: &mut RowId,
    plan: &ImportCommitPlan,
) -> Vec<RowData> {
    let now = Utc::now();
    let mut source_to_db_id: HashMap<String, RowId> = HashMap::with_capacity(plan.rows.len());
    let mut sort_cache: HashMap<Option<RowId>, f64> = HashMap::new();
    let mut inserted_rows = Vec::with_capacity(plan.rows.len());

    for planned in &plan.rows {
        let parent_id = if plan.restore_hierarchy {
            planned
                .parent_source_key
                .as_deref()
                .and_then(|pk| source_to_db_id.get(pk).copied())
        } else {
            None
        };

        let sort_order = if let Some(last) = sort_cache.get_mut(&parent_id) {
            *last += SORT_ORDER_STEP;
            *last
        } else {
            let next = snapshot.next_sort_order_for_parent(parent_id);
            sort_cache.insert(parent_id, next);
            next
        };

        let row_id = *next_row_id;
        *next_row_id += 1;

        if plan.restore_hierarchy
            && let Some(ref sk) = planned.source_key
        {
            source_to_db_id.insert(sk.clone(), row_id);
        }

        let mut row = RowData {
            id: row_id,
            parent_id,
            sort_order,
            row_version: 1,
            values: planned.values.clone(),
            created_at: now,
            updated_at: now,
        };
        row.sync_system_timestamps(&snapshot.schema);

        if let Some(pid) = parent_id {
            snapshot.tree.expanded.insert(pid);
        }
        snapshot.rows.insert(row_id, row.clone());
        inserted_rows.push(row);
    }

    snapshot.rebuild_index();
    inserted_rows
}

fn normalize_source_key(raw: Option<&ImportRawCell>) -> std::result::Result<Option<String>, String> {
    let Some(cell) = raw else {
        return Ok(None);
    };
    match cell {
        ImportRawCell::Csv(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        ImportRawCell::Json(v) => match v {
            serde_json::Value::Null => Ok(None),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Ok(Some(i.to_string()))
                } else if let Some(u) = n.as_u64() {
                    Ok(Some(u.to_string()))
                } else {
                    Err(format!("source ID `{v}` must be an integer or string"))
                }
            }
            serde_json::Value::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(trimmed.to_string()))
                }
            }
            other => Err(format!("invalid source ID value `{other}`")),
        },
    }
}
