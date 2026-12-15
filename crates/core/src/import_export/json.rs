use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::error::Result;
use crate::model::{CellValue, ColumnSchema, RowId};
use crate::tree::TableSnapshot;

use super::{
    DataFileFormat, ExportOptions, ExportOutput, ImportErrorKind, ImportRawCell, ImportRowError,
    MAX_IMPORT_ROWS, ParsedImportRow, ParsedImportTable,
};

pub(crate) fn export_json(
    snapshot: &TableSnapshot,
    columns: &[&ColumnSchema],
    row_ids: &[RowId],
    options: &ExportOptions,
) -> Result<ExportOutput> {
    let mut records: Vec<Value> = Vec::with_capacity(row_ids.len());
    let col_count = columns.len() + if options.include_hierarchy { 2 } else { 0 };

    for &row_id in row_ids {
        let Some(row) = snapshot.row(row_id) else {
            continue;
        };
        let mut obj = Map::with_capacity(col_count);
        if options.include_hierarchy {
            obj.insert("id".to_string(), Value::Number(row.id.into()));
            obj.insert(
                "parent_id".to_string(),
                row.parent_id
                    .map(|pid| Value::Number(pid.into()))
                    .unwrap_or(Value::Null),
            );
        }
        for col in columns {
            let val = snapshot.cell_value(row_id, col);
            let json_val = match val {
                CellValue::Error(err) => Value::String(err.badge().to_string()),
                other => other.to_plain_json(),
            };
            obj.insert(col.name.clone(), json_val);
        }
        records.push(Value::Object(obj));
    }

    let bytes = serde_json::to_vec_pretty(&records)?;
    Ok(ExportOutput {
        bytes,
        row_count: records.len(),
        column_count: col_count,
    })
}

pub(crate) fn parse_json_str(text: &str) -> std::result::Result<ParsedImportTable, ImportRowError> {
    if text.trim().is_empty() {
        return Err(ImportRowError {
            kind: ImportErrorKind::EmptyFile,
            source_line: None,
            column: None,
            raw_value: None,
            expected: Some("non-empty JSON array of objects".to_string()),
            message: "JSON file is empty".to_string(),
        });
    }

    let root: Value = serde_json::from_str(text).map_err(|err| ImportRowError {
        kind: ImportErrorKind::ParseSyntax,
        source_line: Some(err.line()),
        column: None,
        raw_value: None,
        expected: Some("valid JSON".to_string()),
        message: format!("invalid JSON syntax: {err}"),
    })?;

    let Value::Array(items) = root else {
        return Err(ImportRowError {
            kind: ImportErrorKind::ParseSyntax,
            source_line: Some(1),
            column: None,
            raw_value: None,
            expected: Some("JSON array of objects (`[{...}]`)".to_string()),
            message: "JSON root must be an array of row objects".to_string(),
        });
    };

    if items.is_empty() {
        return Err(ImportRowError {
            kind: ImportErrorKind::EmptyFile,
            source_line: None,
            column: None,
            raw_value: None,
            expected: Some("at least 1 object in JSON array".to_string()),
            message: "JSON array contains no rows".to_string(),
        });
    }

    if items.len() > MAX_IMPORT_ROWS {
        return Err(ImportRowError {
            kind: ImportErrorKind::RowLimitExceeded,
            source_line: None,
            column: None,
            raw_value: Some(items.len().to_string()),
            expected: Some(format!("<= {MAX_IMPORT_ROWS} rows")),
            message: format!(
                "JSON array has {} rows, exceeding limit of {MAX_IMPORT_ROWS}",
                items.len()
            ),
        });
    }

    let mut objects: Vec<Map<String, Value>> = Vec::with_capacity(items.len());
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut raw_keys: Vec<String> = Vec::new();

    for (idx, item) in items.into_iter().enumerate() {
        let Value::Object(map) = item else {
            return Err(ImportRowError {
                kind: ImportErrorKind::ParseSyntax,
                source_line: Some(idx + 1),
                column: None,
                raw_value: Some(item.to_string()),
                expected: Some("JSON object".to_string()),
                message: format!("JSON item #{} must be an object", idx + 1),
            });
        };
        for key in map.keys() {
            if seen_keys.insert(key.clone()) {
                raw_keys.push(key.clone());
            }
        }
        objects.push(map);
    }

    if raw_keys.is_empty() {
        return Err(ImportRowError {
            kind: ImportErrorKind::EmptyFile,
            source_line: None,
            column: None,
            raw_value: None,
            expected: Some("objects with at least 1 key".to_string()),
            message: "JSON objects contain no fields".to_string(),
        });
    }

    // Place `id` and `parent_id` first when present for predictable mapping display.
    let mut headers: Vec<String> = Vec::with_capacity(raw_keys.len());
    for special in ["id", "parent_id"] {
        if let Some(pos) = raw_keys
            .iter()
            .position(|k| k.eq_ignore_ascii_case(special))
        {
            headers.push(raw_keys.remove(pos));
        }
    }
    headers.extend(raw_keys);

    let mut rows = Vec::with_capacity(objects.len());
    for (idx, mut obj) in objects.into_iter().enumerate() {
        let mut cells = Vec::with_capacity(headers.len());
        for key in &headers {
            let val = obj.remove(key).unwrap_or(Value::Null);
            cells.push(ImportRawCell::Json(val));
        }
        rows.push(ParsedImportRow {
            source_line: idx + 1,
            cells,
        });
    }

    Ok(ParsedImportTable {
        format: DataFileFormat::Json,
        headers,
        rows,
    })
}
