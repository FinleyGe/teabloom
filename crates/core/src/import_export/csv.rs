use crate::error::Result;
use crate::model::{CellValue, ColumnSchema, RowId};
use crate::tree::TableSnapshot;

use super::{
    DataFileFormat, ExportOptions, ExportOutput, ImportErrorKind, ImportRawCell, ImportRowError,
    MAX_IMPORT_ROWS, ParsedImportRow, ParsedImportTable, UTF8_BOM,
};

pub(crate) fn export_csv(
    snapshot: &TableSnapshot,
    columns: &[&ColumnSchema],
    row_ids: &[RowId],
    options: &ExportOptions,
) -> Result<ExportOutput> {
    let mut out = String::new();
    let mut header_fields: Vec<&str> = Vec::with_capacity(
        columns.len() + if options.include_hierarchy { 2 } else { 0 },
    );
    if options.include_hierarchy {
        header_fields.push("id");
        header_fields.push("parent_id");
    }
    for col in columns {
        header_fields.push(&col.name);
    }

    write_csv_record(&mut out, &header_fields);

    let mut row_buf: Vec<String> = Vec::with_capacity(header_fields.len());
    for &row_id in row_ids {
        let Some(row) = snapshot.row(row_id) else {
            continue;
        };
        row_buf.clear();
        if options.include_hierarchy {
            row_buf.push(row.id.to_string());
            row_buf.push(
                row.parent_id
                    .map(|pid| pid.to_string())
                    .unwrap_or_default(),
            );
        }
        for col in columns {
            let val = snapshot.cell_value(row_id, col);
            row_buf.push(format_csv_cell(val));
        }
        let refs: Vec<&str> = row_buf.iter().map(String::as_str).collect();
        write_csv_record(&mut out, &refs);
    }

    let mut bytes = Vec::with_capacity(
        out.len() + if options.utf8_bom { UTF8_BOM.len() } else { 0 },
    );
    if options.utf8_bom {
        bytes.extend_from_slice(UTF8_BOM);
    }
    bytes.extend_from_slice(out.as_bytes());

    Ok(ExportOutput {
        bytes,
        row_count: row_ids.len(),
        column_count: header_fields.len(),
    })
}

fn format_csv_cell(val: &CellValue) -> String {
    match val {
        CellValue::Null => String::new(),
        CellValue::Text(s) => s.clone(),
        CellValue::Integer(i) => i.to_string(),
        CellValue::Number(n) => {
            if n.is_finite() {
                n.to_string()
            } else {
                String::new()
            }
        }
        CellValue::Boolean(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        CellValue::Date(d) => d.format("%Y-%m-%d").to_string(),
        CellValue::Timestamp(dt) => dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        CellValue::MultiSelect(items) => items.join(", "),
        CellValue::Attachments(items) => items
            .iter()
            .map(|a| a.filename.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        CellValue::Error(err) => err.badge().to_string(),
    }
}

fn write_csv_record(out: &mut String, fields: &[&str]) {
    for (idx, field) in fields.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        if needs_csv_quoting(field) {
            out.push('"');
            for ch in field.chars() {
                if ch == '"' {
                    out.push('"');
                    out.push('"');
                } else {
                    out.push(ch);
                }
            }
            out.push('"');
        } else {
            out.push_str(field);
        }
    }
    out.push_str("\r\n");
}

fn needs_csv_quoting(field: &str) -> bool {
    field
        .bytes()
        .any(|b| matches!(b, b',' | b'"' | b'\r' | b'\n'))
}

/// Pure-Rust RFC 4180 CSV parser with exact 1-based physical line tracking and streaming
/// `MAX_IMPORT_ROWS` enforcement.
pub(crate) fn parse_csv_str(text: &str) -> std::result::Result<ParsedImportTable, ImportRowError> {
    if text.trim().is_empty() {
        return Err(ImportRowError {
            kind: ImportErrorKind::EmptyFile,
            source_line: None,
            column: None,
            raw_value: None,
            expected: Some("header row and at least 1 data row".to_string()),
            message: "CSV file is empty".to_string(),
        });
    }

    let mut chars = text.chars().peekable();
    let mut line: usize = 1;
    let mut headers: Option<Vec<String>> = None;
    let mut rows: Vec<ParsedImportRow> = Vec::new();

    while chars.peek().is_some() {
        let record_start_line = line;
        let mut fields: Vec<String> = Vec::new();

        loop {
            match chars.peek().copied() {
                Some('"') => {
                    // Quoted field
                    let field_start_line = line;
                    chars.next(); // consume opening quote
                    let mut field = String::new();
                    let mut closed = false;
                    while let Some(ch) = chars.next() {
                        if ch == '"' {
                            if chars.peek() == Some(&'"') {
                                chars.next();
                                field.push('"');
                            } else {
                                closed = true;
                                break;
                            }
                        } else if ch == '\r' {
                            if chars.peek() == Some(&'\n') {
                                chars.next();
                                field.push('\n');
                            } else {
                                field.push('\r');
                            }
                            line += 1;
                        } else if ch == '\n' {
                            field.push('\n');
                            line += 1;
                        } else {
                            field.push(ch);
                        }
                    }

                    if !closed {
                        return Err(ImportRowError {
                            kind: ImportErrorKind::ParseSyntax,
                            source_line: Some(field_start_line),
                            column: None,
                            raw_value: None,
                            expected: Some("closing quote `\"`".to_string()),
                            message: format!(
                                "unterminated quoted field starting at line {field_start_line}"
                            ),
                        });
                    }

                    fields.push(field);

                    match chars.peek().copied() {
                        Some(',') => {
                            chars.next();
                            continue;
                        }
                        Some('\r') => {
                            chars.next();
                            if chars.peek() == Some(&'\n') {
                                chars.next();
                            }
                            line += 1;
                            break;
                        }
                        Some('\n') => {
                            chars.next();
                            line += 1;
                            break;
                        }
                        None => break,
                        Some(unexpected) => {
                            return Err(ImportRowError {
                                kind: ImportErrorKind::ParseSyntax,
                                source_line: Some(line),
                                column: None,
                                raw_value: Some(unexpected.to_string()),
                                expected: Some("`,` or end of line after closing quote".to_string()),
                                message: format!(
                                    "unexpected character `{unexpected}` after closing quote"
                                ),
                            });
                        }
                    }
                }
                _ => {
                    // Unquoted field
                    let mut field = String::new();
                    let mut ended_with_comma = false;
                    let mut ended_record = false;
                    while let Some(&ch) = chars.peek() {
                        match ch {
                            ',' => {
                                chars.next();
                                ended_with_comma = true;
                                break;
                            }
                            '\r' => {
                                chars.next();
                                if chars.peek() == Some(&'\n') {
                                    chars.next();
                                }
                                line += 1;
                                ended_record = true;
                                break;
                            }
                            '\n' => {
                                chars.next();
                                line += 1;
                                ended_record = true;
                                break;
                            }
                            '"' => {
                                return Err(ImportRowError {
                                    kind: ImportErrorKind::ParseSyntax,
                                    source_line: Some(line),
                                    column: None,
                                    raw_value: Some(field),
                                    expected: Some("properly quoted CSV field".to_string()),
                                    message: "unexpected `\"` inside unquoted CSV field"
                                        .to_string(),
                                });
                            }
                            _ => {
                                chars.next();
                                field.push(ch);
                            }
                        }
                    }
                    fields.push(field);
                    if ended_record {
                        break;
                    }
                    if chars.peek().is_none() {
                        if ended_with_comma {
                            fields.push(String::new());
                        }
                        break;
                    }
                }
            }
        }

        // Skip completely empty trailing lines.
        if fields.len() == 1 && fields[0].is_empty() && chars.peek().is_none() {
            continue;
        }

        match &headers {
            None => {
                if fields.iter().all(|h| h.trim().is_empty()) {
                    continue;
                }
                headers = Some(fields);
            }
            Some(hdrs) => {
                if fields.len() > hdrs.len() {
                    return Err(ImportRowError {
                        kind: ImportErrorKind::ParseSyntax,
                        source_line: Some(record_start_line),
                        column: None,
                        raw_value: Some(format!("{} columns", fields.len())),
                        expected: Some(format!("at most {} columns", hdrs.len())),
                        message: format!(
                            "row has {} columns, expected at most {}",
                            fields.len(),
                            hdrs.len()
                        ),
                    });
                }
                if rows.len() >= MAX_IMPORT_ROWS {
                    return Err(ImportRowError {
                        kind: ImportErrorKind::RowLimitExceeded,
                        source_line: Some(record_start_line),
                        column: None,
                        raw_value: None,
                        expected: Some(format!("<= {MAX_IMPORT_ROWS} rows")),
                        message: format!(
                            "CSV exceeds maximum limit of {MAX_IMPORT_ROWS} data rows"
                        ),
                    });
                }
                let mut cells: Vec<ImportRawCell> = fields
                    .into_iter()
                    .map(ImportRawCell::Csv)
                    .collect();
                while cells.len() < hdrs.len() {
                    cells.push(ImportRawCell::Csv(String::new()));
                }
                rows.push(ParsedImportRow {
                    source_line: record_start_line,
                    cells,
                });
            }
        }
    }

    let Some(headers) = headers else {
        return Err(ImportRowError {
            kind: ImportErrorKind::EmptyFile,
            source_line: None,
            column: None,
            raw_value: None,
            expected: Some("header row and at least 1 data row".to_string()),
            message: "CSV file has no header row".to_string(),
        });
    };

    if rows.is_empty() {
        return Err(ImportRowError {
            kind: ImportErrorKind::EmptyFile,
            source_line: None,
            column: None,
            raw_value: None,
            expected: Some("at least 1 data row".to_string()),
            message: "CSV file contains a header row but no data rows".to_string(),
        });
    }

    Ok(ParsedImportTable {
        format: DataFileFormat::Csv,
        headers,
        rows,
    })
}
