use std::collections::BTreeMap;

use chrono::{NaiveDate, Utc};

use crate::formula::{FormulaEngine, RefTableIndex};
use crate::import_export::*;
use crate::model::{
    CellValue, ColType, ColumnOptions, ColumnSchema, FormulaError, RowData, RowId, SelectOption,
    SortDirection, SortSpec, TableSchema,
};
use crate::tree::TableSnapshot;

fn full_schema(tree_enabled: bool) -> TableSchema {
    TableSchema {
        id: 1,
        name: "items".to_string(),
        display_name: "Items".to_string(),
        tree_enabled,
        primary_col_id: Some(1),
        columns: vec![
            ColumnSchema {
                id: 1,
                table_id: 1,
                name: "title".to_string(),
                display_name: "Item Title".to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                formula_version: 1,
                options: ColumnOptions {
                    default_value: Some(CellValue::Text("Untitled".into())),
                    ..Default::default()
                },
                width_px: 200.0,
                position: 0,
            },
            ColumnSchema {
                id: 2,
                table_id: 1,
                name: "qty".to_string(),
                display_name: "Quantity".to_string(),
                col_type: ColType::Integer,
                is_formula: false,
                formula_expr: None,
                formula_version: 1,
                options: ColumnOptions {
                    default_value: Some(CellValue::Integer(1)),
                    ..Default::default()
                },
                width_px: 90.0,
                position: 1,
            },
            ColumnSchema {
                id: 3,
                table_id: 1,
                name: "price".to_string(),
                display_name: "Unit Price".to_string(),
                col_type: ColType::Number,
                is_formula: false,
                formula_expr: None,
                formula_version: 1,
                options: ColumnOptions::default(),
                width_px: 100.0,
                position: 2,
            },
            ColumnSchema {
                id: 4,
                table_id: 1,
                name: "active".to_string(),
                display_name: "Active".to_string(),
                col_type: ColType::Boolean,
                is_formula: false,
                formula_expr: None,
                formula_version: 1,
                options: ColumnOptions::default(),
                width_px: 80.0,
                position: 3,
            },
            ColumnSchema {
                id: 5,
                table_id: 1,
                name: "due_date".to_string(),
                display_name: "Due Date".to_string(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                formula_version: 1,
                options: ColumnOptions::default(),
                width_px: 110.0,
                position: 4,
            },
            ColumnSchema {
                id: 6,
                table_id: 1,
                name: "status".to_string(),
                display_name: "Status".to_string(),
                col_type: ColType::SingleSelect,
                is_formula: false,
                formula_expr: None,
                formula_version: 1,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("Todo", Some("slate")),
                        SelectOption::new("Doing", Some("blue")),
                        SelectOption::new("Done", Some("green")),
                    ],
                    default_value: Some(CellValue::Text("Todo".into())),
                    ..Default::default()
                },
                width_px: 120.0,
                position: 5,
            },
            ColumnSchema {
                id: 7,
                table_id: 1,
                name: "tags".to_string(),
                display_name: "Tags".to_string(),
                col_type: ColType::MultiSelect,
                is_formula: false,
                formula_expr: None,
                formula_version: 1,
                options: ColumnOptions {
                    choices: vec![
                        SelectOption::new("Core", Some("blue")),
                        SelectOption::new("Urgent", Some("red")),
                        SelectOption::new("QA", Some("green")),
                    ],
                    ..Default::default()
                },
                width_px: 140.0,
                position: 6,
            },
            ColumnSchema {
                id: 8,
                table_id: 1,
                name: "supplier_id".to_string(),
                display_name: "Supplier".to_string(),
                col_type: ColType::Reference,
                is_formula: false,
                formula_expr: None,
                formula_version: 1,
                options: ColumnOptions {
                    ref_table: Some("suppliers".to_string()),
                    ..Default::default()
                },
                width_px: 120.0,
                position: 7,
            },
            ColumnSchema {
                id: 9,
                table_id: 1,
                name: "subtotal".to_string(),
                display_name: "Subtotal".to_string(),
                col_type: ColType::Formula,
                is_formula: true,
                formula_expr: Some(
                    "children.length > 0 ? children.reduce((s, c) => s + (c.subtotal || 0), 0) : (row.qty || 0) * (row.price || 0)".to_string(),
                ),
                formula_version: 1,
                options: ColumnOptions::default(),
                width_px: 120.0,
                position: 8,
            },
        ],
    }
}

fn make_row(
    id: RowId,
    parent_id: Option<RowId>,
    sort_order: f64,
    title: &str,
    qty: i64,
    price: f64,
) -> RowData {
    let mut values = BTreeMap::new();
    values.insert("title".into(), CellValue::Text(title.into()));
    values.insert("qty".into(), CellValue::Integer(qty));
    values.insert("price".into(), CellValue::Number(price));
    values.insert("active".into(), CellValue::Boolean(true));
    values.insert(
        "due_date".into(),
        CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 15).unwrap()),
    );
    values.insert("status".into(), CellValue::Text("Doing".into()));
    values.insert(
        "tags".into(),
        CellValue::MultiSelect(vec!["Core".into(), "QA".into()]),
    );
    values.insert("supplier_id".into(), CellValue::Integer(42));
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
fn csv_export_bom_rfc4180_escaping_and_roundtrip() {
    let schema = full_schema(false);
    let rows = vec![
        make_row(1, None, 1000.0, "茶花, \"精选\"\n多行描述", 3, 12.345),
        make_row(2, None, 2000.0, "Plain Item", 5, 2.5),
    ];
    let mut snap = TableSnapshot::new(schema.clone(), rows);
    let engine = FormulaEngine::new();
    engine
        .evaluate_snapshot(&mut snap, &RefTableIndex::default())
        .unwrap();

    // Inject a formula error on row 2 to verify badge export.
    snap.computed
        .insert((2, 9), CellValue::Error(FormulaError::Timeout));

    let out = export_snapshot_to_bytes(
        &snap,
        &ExportOptions {
            format: DataFileFormat::Csv,
            scope: ExportScope::AllRows,
            include_formulas: true,
            include_hierarchy: false,
            exclude_hidden_columns: false,
            visible_columns: Vec::new(),
            utf8_bom: true,
        },
    )
    .unwrap();

    assert!(out.bytes.starts_with(UTF8_BOM));
    assert_eq!(out.row_count, 2);
    assert_eq!(out.column_count, 9);

    let parsed = parse_import_bytes(&out.bytes, DataFileFormat::Csv).unwrap();
    assert_eq!(parsed.rows.len(), 2);
    assert_eq!(parsed.rows[0].source_line, 2);
    // Row 1 had an embedded newline in title, so row 2 starts on physical line 4!
    assert_eq!(parsed.rows[1].source_line, 4);
    assert_eq!(
        parsed.rows[0].cells[0],
        ImportRawCell::Csv("茶花, \"精选\"\n多行描述".to_string())
    );
    // Full precision number preserved (`12.345`, not rounded to `12.35`).
    assert_eq!(parsed.rows[0].cells[2], ImportRawCell::Csv("12.345".into()));
    // Formula column evaluated & error badge exported.
    assert_eq!(
        parsed.rows[0].cells[8],
        ImportRawCell::Csv((3.0 * 12.345).to_string())
    );
    assert_eq!(
        parsed.rows[1].cells[8],
        ImportRawCell::Csv("#TIMEOUT".into())
    );

    // Re-importing skips formula column automatically and passes all 8 physical types.
    let mapping = auto_map_columns(&schema, &parsed.headers, false);
    assert_eq!(mapping.mappings[8].target, ImportColumnTarget::Ignore);
    let report = validate_and_plan_import(&schema, &parsed, &mapping);
    assert_eq!(report.total_error_count, 0);
    let plan = report.plan.expect("valid plan");
    assert_eq!(plan.rows.len(), 2);
    assert_eq!(
        plan.rows[0].values.get("title"),
        Some(&CellValue::Text("茶花, \"精选\"\n多行描述".into()))
    );
    assert_eq!(
        plan.rows[0].values.get("price"),
        Some(&CellValue::Number(12.345))
    );
    assert_eq!(
        plan.rows[0].values.get("tags"),
        Some(&CellValue::MultiSelect(vec!["Core".into(), "QA".into()]))
    );
    assert_eq!(
        plan.rows[0].values.get("supplier_id"),
        Some(&CellValue::Integer(42))
    );
}

#[test]
fn export_scope_current_view_vs_all_rows_and_formula_toggle() {
    let schema = full_schema(true);
    let rows = vec![
        make_row(1, None, 1000.0, "Alpha", 2, 10.0),
        make_row(2, Some(1), 1000.0, "Beta Child", 3, 20.0),
        make_row(3, None, 2000.0, "Gamma", 1, 5.0),
    ];
    let mut snap = TableSnapshot::new(schema, rows);
    let engine = FormulaEngine::new();
    engine
        .evaluate_snapshot(&mut snap, &RefTableIndex::default())
        .unwrap();

    // Filter to "Gamma" and sort descending.
    snap.set_filter("Gamma");
    snap.set_sort(Some(SortSpec {
        column_name: "title".into(),
        direction: SortDirection::Descending,
    }));

    // CurrentView with hidden columns excluded & formulas disabled.
    let view_out = export_snapshot_to_bytes(
        &snap,
        &ExportOptions {
            format: DataFileFormat::Json,
            scope: ExportScope::CurrentView,
            include_formulas: false,
            include_hierarchy: false,
            exclude_hidden_columns: true,
            visible_columns: vec!["status".into(), "title".into(), "subtotal".into()],
            utf8_bom: false,
        },
    )
    .unwrap();
    assert_eq!(view_out.row_count, 1);
    assert_eq!(view_out.column_count, 2); // subtotal skipped because include_formulas=false
    let view_json: serde_json::Value = serde_json::from_slice(&view_out.bytes).unwrap();
    let arr = view_json.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["title"], "Gamma");
    assert!(arr[0].get("subtotal").is_none());
    assert!(arr[0].get("qty").is_none());

    // AllRows ignores filter and exports all 3 rows with native JSON types & formulas.
    let all_out = export_snapshot_to_bytes(
        &snap,
        &ExportOptions {
            format: DataFileFormat::Json,
            scope: ExportScope::AllRows,
            include_formulas: true,
            include_hierarchy: true,
            exclude_hidden_columns: false,
            visible_columns: Vec::new(),
            utf8_bom: false,
        },
    )
    .unwrap();
    assert_eq!(all_out.row_count, 3);
    let all_json: serde_json::Value = serde_json::from_slice(&all_out.bytes).unwrap();
    let arr = all_json.as_array().unwrap();
    assert_eq!(arr.len(), 3);
    assert_eq!(arr[0]["id"], 1);
    assert!(arr[0]["parent_id"].is_null());
    assert_eq!(arr[0]["active"], true);
    assert_eq!(arr[0]["qty"], 2);
    assert_eq!(arr[0]["tags"], serde_json::json!(["Core", "QA"]));
    // Parent subtotal rolls up child (3 * 20 = 60).
    assert_eq!(arr[0]["subtotal"], 60.0);
}

#[test]
fn auto_map_prefers_exact_name_then_display_name_and_skips_formulas() {
    let schema = full_schema(true);
    let headers = vec![
        "ID".to_string(),
        "parent_id".to_string(),
        "Item Title".to_string(), // display_name match
        "qty".to_string(),        // exact name match
        "subtotal".to_string(),   // formula column -> must stay Ignore
        "row_version".to_string(), // reserved -> must stay Ignore
        "Unknown Col".to_string(),
    ];

    let mapping = auto_map_columns(&schema, &headers, true);
    assert_eq!(mapping.mappings[0].target, ImportColumnTarget::SourceId);
    assert_eq!(
        mapping.mappings[1].target,
        ImportColumnTarget::SourceParentId
    );
    assert_eq!(
        mapping.mappings[2].target,
        ImportColumnTarget::Column("title".into())
    );
    assert_eq!(
        mapping.mappings[3].target,
        ImportColumnTarget::Column("qty".into())
    );
    assert_eq!(mapping.mappings[4].target, ImportColumnTarget::Ignore);
    assert_eq!(mapping.mappings[5].target, ImportColumnTarget::Ignore);
    assert_eq!(mapping.mappings[6].target, ImportColumnTarget::Ignore);
}

#[test]
fn validation_enforces_1a_all_or_nothing_and_2a_strict_select_enums() {
    let schema = full_schema(false);
    let csv = concat!(
        "title,qty,price,active,due_date,status,tags,supplier_id\n",
        "Good Row,10,5.5,yes,2026-12-20,Todo,\"Core, Urgent\",#7\n",
        "Bad Row,not_int,NaN,maybe,2026/12/20,UnlistedStatus,\"Core, BogusTag\",abc\n",
    );
    let parsed = parse_import_bytes(csv.as_bytes(), DataFileFormat::Csv).unwrap();
    let mapping = auto_map_columns(&schema, &parsed.headers, false);
    let report = validate_and_plan_import(&schema, &parsed, &mapping);

    assert_eq!(report.total_rows, 2);
    assert_eq!(report.valid_rows, 1);
    assert_eq!(report.total_error_count, 7);
    assert!(report.plan.is_none(), "1A requires blocking entire commit");
    assert!(report.errors.iter().all(|e| e.source_line == Some(3)));
    assert!(report
        .errors
        .iter()
        .any(|e| e.column.as_deref() == Some("status")
            && e.kind == ImportErrorKind::InvalidCellValue));
    assert!(report
        .errors
        .iter()
        .any(|e| e.column.as_deref() == Some("tags")
            && e.kind == ImportErrorKind::InvalidCellValue));
}

#[test]
fn unmapped_columns_receive_schema_defaults_while_mapped_empty_overwrites() {
    let schema = full_schema(false);
    // Only map `qty` and `title`; `status` is unmapped (should default to "Todo").
    // Row 1 provides empty title -> mapped empty overwrites "Untitled" default with Null.
    let csv = "title,qty\n,9\nCustom,4\n";
    let parsed = parse_import_bytes(csv.as_bytes(), DataFileFormat::Csv).unwrap();
    let mapping = auto_map_columns(&schema, &parsed.headers, false);
    let report = validate_and_plan_import(&schema, &parsed, &mapping);
    assert_eq!(report.total_error_count, 0);
    let plan = report.plan.unwrap();

    assert_eq!(plan.rows[0].values.get("title"), Some(&CellValue::Null));
    assert_eq!(plan.rows[0].values.get("qty"), Some(&CellValue::Integer(9)));
    assert_eq!(
        plan.rows[0].values.get("status"),
        Some(&CellValue::Text("Todo".into()))
    );
    assert_eq!(
        plan.rows[0].values.get("active"),
        Some(&CellValue::Boolean(false))
    );
    assert_eq!(
        plan.rows[1].values.get("title"),
        Some(&CellValue::Text("Custom".into()))
    );
}

#[test]
fn structural_mapping_errors_block_import() {
    let schema = full_schema(true);
    let parsed = parse_import_bytes(b"a,b\n1,2\n", DataFileFormat::Csv).unwrap();

    // Duplicate target mapping
    let dup = ImportMappingConfig {
        restore_hierarchy: false,
        mappings: vec![
            ImportColumnMapping {
                source_index: 0,
                source_header: "a".into(),
                target: ImportColumnTarget::Column("title".into()),
            },
            ImportColumnMapping {
                source_index: 1,
                source_header: "b".into(),
                target: ImportColumnTarget::Column("title".into()),
            },
        ],
    };
    let r = validate_and_plan_import(&schema, &parsed, &dup);
    assert!(r.plan.is_none());
    assert!(r
        .errors
        .iter()
        .any(|e| e.kind == ImportErrorKind::DuplicateTargetMapping));

    // Formula target rejected
    let formula_map = ImportMappingConfig {
        restore_hierarchy: false,
        mappings: vec![ImportColumnMapping {
            source_index: 0,
            source_header: "a".into(),
            target: ImportColumnTarget::Column("subtotal".into()),
        }],
    };
    let r = validate_and_plan_import(&schema, &parsed, &formula_map);
    assert!(r.plan.is_none());
    assert!(r
        .errors
        .iter()
        .any(|e| e.kind == ImportErrorKind::ReadOnlyOrReservedTarget));

    // Missing hierarchy columns when restore_hierarchy = true
    let missing_hier = ImportMappingConfig {
        restore_hierarchy: true,
        mappings: vec![ImportColumnMapping {
            source_index: 0,
            source_header: "a".into(),
            target: ImportColumnTarget::Column("title".into()),
        }],
    };
    let r = validate_and_plan_import(&schema, &parsed, &missing_hier);
    assert!(r.plan.is_none());
    assert!(r
        .errors
        .iter()
        .any(|e| e.kind == ImportErrorKind::MissingHierarchyColumn));
}

#[test]
fn parse_guardrails_reject_oversized_invalid_utf8_empty_and_syntax() {
    // >10 MiB rejected immediately
    let huge = vec![b'a'; MAX_IMPORT_BYTES + 1];
    assert_eq!(
        parse_import_bytes(&huge, DataFileFormat::Csv)
            .unwrap_err()
            .kind,
        ImportErrorKind::FileTooLarge
    );

    // Invalid UTF-8 rejected
    assert_eq!(
        parse_import_bytes(&[0xFF, 0xFE, 0x00], DataFileFormat::Csv)
            .unwrap_err()
            .kind,
        ImportErrorKind::InvalidUtf8
    );

    // Header-only CSV rejected as EmptyFile
    assert_eq!(
        parse_import_bytes(b"title,qty\n", DataFileFormat::Csv)
            .unwrap_err()
            .kind,
        ImportErrorKind::EmptyFile
    );

    // Unclosed quote in CSV reports exact line number
    let err = parse_import_bytes(b"title,qty\nA,1\n\"unterminated,2\n", DataFileFormat::Csv)
        .unwrap_err();
    assert_eq!(err.kind, ImportErrorKind::ParseSyntax);
    assert_eq!(err.source_line, Some(3));

    // >5,000 rows in CSV rejected
    let mut big_csv = String::from("title\n");
    for i in 0..=MAX_IMPORT_ROWS {
        big_csv.push_str(&format!("row-{i}\n"));
    }
    assert_eq!(
        parse_import_bytes(big_csv.as_bytes(), DataFileFormat::Csv)
            .unwrap_err()
            .kind,
        ImportErrorKind::RowLimitExceeded
    );

    // Non-array JSON root rejected
    assert_eq!(
        parse_import_bytes(br#"{"title":"x"}"#, DataFileFormat::Json)
            .unwrap_err()
            .kind,
        ImportErrorKind::ParseSyntax
    );

    // Empty JSON array rejected
    assert_eq!(
        parse_import_bytes(b"[]", DataFileFormat::Json)
            .unwrap_err()
            .kind,
        ImportErrorKind::EmptyFile
    );

    // >5,000 rows in JSON rejected
    let items: Vec<serde_json::Value> = (0..=MAX_IMPORT_ROWS)
        .map(|i| serde_json::json!({"title": format!("r{i}")}))
        .collect();
    let big_json = serde_json::to_vec(&items).unwrap();
    assert_eq!(
        parse_import_bytes(&big_json, DataFileFormat::Json)
            .unwrap_err()
            .kind,
        ImportErrorKind::RowLimitExceeded
    );
}

#[test]
fn three_level_tree_out_of_order_roundtrip_restores_hierarchy_and_sibling_order() {
    let schema = full_schema(true);
    let rows = vec![
        make_row(1, None, 1000.0, "Root", 0, 0.0),
        make_row(2, Some(1), 1000.0, "Child A", 0, 0.0),
        make_row(3, Some(1), 2000.0, "Child B", 2, 10.0),
        make_row(4, Some(2), 1000.0, "Leaf A1", 3, 5.0),
        make_row(5, Some(2), 2000.0, "Leaf A2", 4, 5.0),
    ];
    let mut snap = TableSnapshot::new(schema.clone(), rows);
    let engine = FormulaEngine::new();
    engine
        .evaluate_snapshot(&mut snap, &RefTableIndex::default())
        .unwrap();

    // Export JSON with hierarchy, then reverse the array so grandchildren precede parents,
    // while keeping sibling pairs intact (Leaf A1 before Leaf A2, Child A before Child B).
    let exported = export_snapshot_to_bytes(
        &snap,
        &ExportOptions {
            format: DataFileFormat::Json,
            scope: ExportScope::AllRows,
            include_formulas: true,
            include_hierarchy: true,
            exclude_hidden_columns: false,
            visible_columns: Vec::new(),
            utf8_bom: false,
        },
    )
    .unwrap();
    let arr: Vec<serde_json::Value> = serde_json::from_slice(&exported.bytes).unwrap();
    // Pre-order DFS export order: Root (0), Child A (1), Leaf A1 (2), Leaf A2 (3), Child B (4)
    let exported_titles: Vec<&str> = arr
        .iter()
        .map(|v| v["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        exported_titles,
        vec!["Root", "Child A", "Leaf A1", "Leaf A2", "Child B"]
    );
    // Reorder so grandchildren & children precede parents while preserving sibling order:
    // Leaf A1 (2), Leaf A2 (3), Child A (1), Child B (4), Root (0)
    let reordered = vec![
        arr[2].clone(),
        arr[3].clone(),
        arr[1].clone(),
        arr[4].clone(),
        arr[0].clone(),
    ];
    let reordered_bytes = serde_json::to_vec(&reordered).unwrap();

    let parsed = parse_import_bytes(&reordered_bytes, DataFileFormat::Json).unwrap();
    let mapping = auto_map_columns(&schema, &parsed.headers, true);
    let report = validate_and_plan_import(&schema, &parsed, &mapping);
    assert_eq!(report.total_error_count, 0, "errors: {:?}", report.errors);
    let plan = report.plan.unwrap();

    // Plan must be sorted by depth: Root (0), Child A & B (1), Leaf A1 & A2 (2).
    let titles: Vec<&str> = plan
        .rows
        .iter()
        .map(|r| match r.values.get("title") {
            Some(CellValue::Text(s)) => s.as_str(),
            _ => "",
        })
        .collect();
    assert_eq!(titles, vec!["Root", "Child A", "Child B", "Leaf A1", "Leaf A2"]);

    // Apply back into the SAME snapshot -> must allocate non-colliding new IDs (100..104).
    let mut next_id = 100;
    let inserted = apply_import_plan_local(&mut snap, &mut next_id, &plan);
    assert_eq!(inserted.len(), 5);
    assert_eq!(snap.total_rows(), 10);

    let new_root = &inserted[0];
    let new_child_a = &inserted[1];
    let new_child_b = &inserted[2];
    let new_leaf_a1 = &inserted[3];
    let new_leaf_a2 = &inserted[4];

    assert!(new_root.id >= 100);
    assert_eq!(new_root.parent_id, None);
    assert_eq!(new_child_a.parent_id, Some(new_root.id));
    assert_eq!(new_child_b.parent_id, Some(new_root.id));
    assert!(new_child_a.sort_order < new_child_b.sort_order);
    assert_eq!(new_leaf_a1.parent_id, Some(new_child_a.id));
    assert_eq!(new_leaf_a2.parent_id, Some(new_child_a.id));
    assert!(new_leaf_a1.sort_order < new_leaf_a2.sort_order);

    // Recompute rollup formula: Leaf A1 (15) + Leaf A2 (20) = Child A (35); + Child B (20) = Root (55).
    engine
        .evaluate_snapshot(&mut snap, &RefTableIndex::default())
        .unwrap();
    assert_eq!(
        snap.cell_value_by_name(new_root.id, "subtotal"),
        &CellValue::Integer(55)
    );
    assert_eq!(
        snap.cell_value_by_name(new_child_a.id, "subtotal"),
        &CellValue::Integer(35)
    );

    // Also verify CSV out-of-order tree roundtrip with BOM.
    let csv_out = export_snapshot_to_bytes(
        &snap,
        &ExportOptions {
            format: DataFileFormat::Csv,
            scope: ExportScope::AllRows,
            include_formulas: true,
            include_hierarchy: true,
            exclude_hidden_columns: false,
            visible_columns: Vec::new(),
            utf8_bom: true,
        },
    )
    .unwrap();
    assert!(csv_out.bytes.starts_with(UTF8_BOM));
    let csv_text = std::str::from_utf8(&csv_out.bytes[UTF8_BOM.len()..]).unwrap();
    let mut lines: Vec<&str> = csv_text.lines().collect();
    let header = lines.remove(0);
    // Reverse data lines so all children precede parents.
    lines.reverse();
    let mut shuffled_csv = format!("{header}\r\n");
    for l in lines {
        shuffled_csv.push_str(l);
        shuffled_csv.push_str("\r\n");
    }
    let parsed_csv = parse_import_bytes(shuffled_csv.as_bytes(), DataFileFormat::Csv).unwrap();
    let csv_map = auto_map_columns(&schema, &parsed_csv.headers, true);
    let csv_report = validate_and_plan_import(&schema, &parsed_csv, &csv_map);
    assert_eq!(csv_report.total_error_count, 0, "csv errors: {:?}", csv_report.errors);
    let csv_plan = csv_report.plan.unwrap();
    assert_eq!(csv_plan.rows.len(), 10);
    let csv_inserted = apply_import_plan_local(&mut snap, &mut next_id, &csv_plan);
    assert_eq!(csv_inserted.len(), 10);
    assert_eq!(snap.total_rows(), 20);
}

#[test]
fn tree_validation_detects_cycles_dangling_parents_and_duplicate_ids() {
    let schema = full_schema(true);

    // Self-loop + 2-node mutual cycle + dangling parent + duplicate source ID
    let csv = concat!(
        "id,parent_id,title\n",
        "1,1,SelfLoop\n",
        "2,3,CycleA\n",
        "3,2,CycleB\n",
        "4,999,Dangling\n",
        "5,,ValidRoot\n",
        "5,,DupId\n",
    );
    let parsed = parse_import_bytes(csv.as_bytes(), DataFileFormat::Csv).unwrap();
    let mapping = auto_map_columns(&schema, &parsed.headers, true);
    let report = validate_and_plan_import(&schema, &parsed, &mapping);

    assert!(report.plan.is_none());
    assert!(report
        .errors
        .iter()
        .any(|e| e.kind == ImportErrorKind::DuplicateSourceId && e.source_line == Some(7)));
    assert!(report
        .errors
        .iter()
        .any(|e| e.kind == ImportErrorKind::DanglingParentId && e.source_line == Some(5)));
    let cycle_lines: Vec<usize> = report
        .errors
        .iter()
        .filter(|e| e.kind == ImportErrorKind::HierarchyCycle)
        .filter_map(|e| e.source_line)
        .collect();
    assert_eq!(cycle_lines, vec![2, 3, 4]);

    // 3-node cycle (10 -> 20 -> 30 -> 10)
    let tri_cycle = concat!(
        "id,parent_id,title\n",
        "10,30,A\n",
        "20,10,B\n",
        "30,20,C\n",
    );
    let parsed_tri = parse_import_bytes(tri_cycle.as_bytes(), DataFileFormat::Csv).unwrap();
    let map_tri = auto_map_columns(&schema, &parsed_tri.headers, true);
    let rep_tri = validate_and_plan_import(&schema, &parsed_tri, &map_tri);
    assert!(rep_tri.plan.is_none());
    let tri_lines: Vec<usize> = rep_tri
        .errors
        .iter()
        .filter(|e| e.kind == ImportErrorKind::HierarchyCycle)
        .filter_map(|e| e.source_line)
        .collect();
    assert_eq!(tri_lines, vec![2, 3, 4]);
}

#[test]
fn json_import_rejects_unlisted_select_choices_and_supports_over_200_rows_locally() {
    let schema = full_schema(false);

    // 2A strict enum check on JSON single_select and multi_select arrays
    let bad_json = serde_json::json!([
        {"title": "OK", "status": "Todo", "tags": ["Core"]},
        {"title": "Bad", "status": "UnknownStatus", "tags": ["Core", "BogusTag"]}
    ]);
    let parsed_bad =
        parse_import_bytes(&serde_json::to_vec(&bad_json).unwrap(), DataFileFormat::Json).unwrap();
    let map_bad = auto_map_columns(&schema, &parsed_bad.headers, false);
    let rep_bad = validate_and_plan_import(&schema, &parsed_bad, &map_bad);
    assert!(rep_bad.plan.is_none());
    assert_eq!(rep_bad.valid_rows, 1);
    assert_eq!(rep_bad.total_error_count, 2);
    assert!(rep_bad.errors.iter().all(|e| e.source_line == Some(2)));

    // >200 rows (300 rows) applied locally with monotonically increasing non-colliding IDs
    let mut csv = String::from("title,qty\r\n");
    for i in 1..=300 {
        csv.push_str(&format!("Bulk {i},{i}\r\n"));
    }
    let parsed_300 = parse_import_bytes(csv.as_bytes(), DataFileFormat::Csv).unwrap();
    let map_300 = auto_map_columns(&schema, &parsed_300.headers, false);
    let plan_300 = validate_and_plan_import(&schema, &parsed_300, &map_300)
        .plan
        .expect("valid 300-row plan");
    assert_eq!(plan_300.rows.len(), 300);

    let mut snap = TableSnapshot::new(schema, vec![make_row(1, None, 1000.0, "Existing", 1, 1.0)]);
    let mut next_id = 10;
    let inserted = apply_import_plan_local(&mut snap, &mut next_id, &plan_300);
    assert_eq!(inserted.len(), 300);
    assert_eq!(snap.total_rows(), 301);
    assert_eq!(inserted[0].id, 10);
    assert_eq!(inserted[299].id, 309);
}

#[test]
fn dangling_parent_descendants_are_not_misreported_as_cycles() {
    let schema = full_schema(true);

    // Acyclic subtree rooted at a dangling parent (`1 -> 999`, `2 -> 1`, `3 -> 2`):
    // only row `id=1` should report `DanglingParentId`; its descendants must NOT report `HierarchyCycle`.
    let csv = concat!(
        "id,parent_id,title\n",
        "1,999,OrphanParent\n",
        "2,1,ChildOfOrphan\n",
        "3,2,GrandchildOfOrphan\n",
    );
    let parsed = parse_import_bytes(csv.as_bytes(), DataFileFormat::Csv).unwrap();
    let mapping = auto_map_columns(&schema, &parsed.headers, true);
    let report = validate_and_plan_import(&schema, &parsed, &mapping);

    assert!(report.plan.is_none(), "1A must still block the commit");
    assert_eq!(report.total_error_count, 1);
    assert_eq!(report.errors.len(), 1);
    assert_eq!(report.errors[0].kind, ImportErrorKind::DanglingParentId);
    assert_eq!(report.errors[0].source_line, Some(2));
    assert!(
        !report
            .errors
            .iter()
            .any(|e| e.kind == ImportErrorKind::HierarchyCycle),
        "non-cyclic descendants of a dangling parent must not be flagged as HierarchyCycle: {:?}",
        report.errors
    );

    // Combining a dangling subtree with a real 2-node cycle in the same file:
    // dangling descendants stay clean while the real cycle is still detected accurately.
    let mixed = concat!(
        "id,parent_id,title\n",
        "1,999,OrphanParent\n",
        "2,1,ChildOfOrphan\n",
        "10,11,CycleA\n",
        "11,10,CycleB\n",
    );
    let parsed_mixed = parse_import_bytes(mixed.as_bytes(), DataFileFormat::Csv).unwrap();
    let map_mixed = auto_map_columns(&schema, &parsed_mixed.headers, true);
    let rep_mixed = validate_and_plan_import(&schema, &parsed_mixed, &map_mixed);
    assert!(rep_mixed.plan.is_none());
    let dangling_lines: Vec<usize> = rep_mixed
        .errors
        .iter()
        .filter(|e| e.kind == ImportErrorKind::DanglingParentId)
        .filter_map(|e| e.source_line)
        .collect();
    let cycle_lines: Vec<usize> = rep_mixed
        .errors
        .iter()
        .filter(|e| e.kind == ImportErrorKind::HierarchyCycle)
        .filter_map(|e| e.source_line)
        .collect();
    assert_eq!(dangling_lines, vec![2]);
    assert_eq!(cycle_lines, vec![4, 5]);
}

#[test]
fn csv_trailing_comma_at_eof_without_newline_preserves_empty_field() {
    // Trailing comma at EOF with 2 headers means 3 fields on line 2 -> ParseSyntax,
    // matching the behavior with a trailing newline.
    let err_no_nl = parse_import_bytes(b"a,b\n1,2,", DataFileFormat::Csv).unwrap_err();
    assert_eq!(err_no_nl.kind, ImportErrorKind::ParseSyntax);
    assert_eq!(err_no_nl.source_line, Some(2));

    let err_with_nl = parse_import_bytes(b"a,b\n1,2,\n", DataFileFormat::Csv).unwrap_err();
    assert_eq!(err_with_nl.kind, ImportErrorKind::ParseSyntax);
    assert_eq!(err_with_nl.source_line, Some(2));

    // Quoted field followed by trailing comma at EOF also produces 3 fields -> ParseSyntax.
    let err_quoted = parse_import_bytes(b"a,b\n\"1\",\"2\",", DataFileFormat::Csv).unwrap_err();
    assert_eq!(err_quoted.kind, ImportErrorKind::ParseSyntax);
    assert_eq!(err_quoted.source_line, Some(2));

    // When the trailing empty field matches the header column count, it is preserved as empty.
    let parsed_valid = parse_import_bytes(b"a,b,c\n1,2,", DataFileFormat::Csv).unwrap();
    assert_eq!(parsed_valid.rows.len(), 1);
    assert_eq!(
        parsed_valid.rows[0].cells,
        vec![
            ImportRawCell::Csv("1".into()),
            ImportRawCell::Csv("2".into()),
            ImportRawCell::Csv(String::new()),
        ]
    );

    // Header with trailing comma and no trailing newline keeps the trailing empty header
    // consistently with trailing newline.
    let parsed_hdr = parse_import_bytes(b"a,\n1,2", DataFileFormat::Csv).unwrap();
    assert_eq!(parsed_hdr.headers, vec!["a".to_string(), String::new()]);
    assert_eq!(
        parse_import_bytes(b"a,", DataFileFormat::Csv)
            .unwrap_err()
            .kind,
        ImportErrorKind::EmptyFile
    );
}
