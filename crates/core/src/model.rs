use std::cmp::Ordering;
use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

pub type RowId = i64;
pub type ColId = i64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColType {
    Text,
    Number,
    Integer,
    Boolean,
    Date,
    SingleSelect,
    MultiSelect,
    Reference,
    Formula,
}

impl ColType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Date => "date",
            Self::SingleSelect => "single_select",
            Self::MultiSelect => "multi_select",
            Self::Reference => "reference",
            Self::Formula => "formula",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "text" => Ok(Self::Text),
            "number" => Ok(Self::Number),
            "integer" => Ok(Self::Integer),
            "boolean" => Ok(Self::Boolean),
            "date" => Ok(Self::Date),
            "single_select" => Ok(Self::SingleSelect),
            "multi_select" => Ok(Self::MultiSelect),
            "reference" => Ok(Self::Reference),
            "formula" => Ok(Self::Formula),
            other => Err(CoreError::InvalidValue {
                column: "col_type".to_string(),
                expected: "known column type".to_string(),
                detail: format!("unsupported column type `{other}`"),
            }),
        }
    }

    pub fn pg_sql_type(&self) -> &'static str {
        match self {
            Self::Text | Self::SingleSelect | Self::Formula => "TEXT",
            Self::Number => "DOUBLE PRECISION",
            Self::Integer | Self::Reference => "BIGINT",
            Self::Boolean => "BOOLEAN",
            Self::Date => "DATE",
            Self::MultiSelect => "TEXT[]",
        }
    }

    pub fn is_numeric(&self) -> bool {
        matches!(self, Self::Number | Self::Integer)
    }

    pub fn is_formula_type(&self) -> bool {
        matches!(self, Self::Formula)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectOption {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Optional custom background color (named preset or `#RRGGBB` hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_color: Option<String>,
    /// Optional custom text color (named preset or `#RRGGBB` hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_color: Option<String>,
}

impl SelectOption {
    pub fn new(value: impl Into<String>, color: Option<&str>) -> Self {
        Self {
            value: value.into(),
            color: color.map(ToString::to_string),
            bg_color: None,
            text_color: None,
        }
    }

    pub fn with_colors(
        mut self,
        bg_color: Option<impl Into<String>>,
        text_color: Option<impl Into<String>>,
    ) -> Self {
        self.bg_color = bg_color.map(Into::into);
        self.text_color = text_color.map(Into::into);
        self
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StyleConditionOp {
    #[default]
    Equals,
    NotEquals,
    Contains,
    Gt,
    Gte,
    Lt,
    Lte,
    IsTrue,
    IsFalse,
    IsEmpty,
    IsNotEmpty,
}

impl StyleConditionOp {
    pub const ALL: &'static [Self] = &[
        Self::Equals,
        Self::NotEquals,
        Self::Contains,
        Self::Gt,
        Self::Gte,
        Self::Lt,
        Self::Lte,
        Self::IsTrue,
        Self::IsFalse,
        Self::IsEmpty,
        Self::IsNotEmpty,
    ];

    pub fn needs_value(self) -> bool {
        !matches!(
            self,
            Self::IsTrue | Self::IsFalse | Self::IsEmpty | Self::IsNotEmpty
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StyleTarget {
    #[default]
    Cell,
    Row,
}

/// Conditional visual styling rule attached to a column.
/// When `op` matches the cell's value, applies `bg_color` / `text_color` / `bold` / `strikethrough`
/// to either the cell itself or the entire row.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ConditionalStyleRule {
    pub op: StyleConditionOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default)]
    pub target: StyleTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_color: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub strikethrough: bool,
}

impl ConditionalStyleRule {
    pub fn matches(&self, cell: &CellValue) -> bool {
        let target = self.value.as_deref().unwrap_or("").trim();
        match self.op {
            StyleConditionOp::IsEmpty => match cell {
                CellValue::Null => true,
                CellValue::Text(s) => s.trim().is_empty(),
                CellValue::MultiSelect(v) => v.is_empty(),
                _ => false,
            },
            StyleConditionOp::IsNotEmpty => !Self {
                op: StyleConditionOp::IsEmpty,
                ..self.clone()
            }
            .matches(cell),
            StyleConditionOp::IsTrue => matches!(cell, CellValue::Boolean(true)),
            StyleConditionOp::IsFalse => matches!(cell, CellValue::Boolean(false)),
            StyleConditionOp::Equals => match cell {
                CellValue::MultiSelect(items) => items.iter().any(|s| s.eq_ignore_ascii_case(target)),
                CellValue::Null => target.is_empty(),
                other => {
                    if let (Some(a), Ok(b)) = (cell_as_f64(other), target.parse::<f64>()) {
                        (a - b).abs() < 1e-9
                    } else {
                        other.display_string().eq_ignore_ascii_case(target)
                    }
                }
            },
            StyleConditionOp::NotEquals => !Self {
                op: StyleConditionOp::Equals,
                ..self.clone()
            }
            .matches(cell),
            StyleConditionOp::Contains => {
                if target.is_empty() {
                    return false;
                }
                let needle = target.to_lowercase();
                match cell {
                    CellValue::MultiSelect(items) => {
                        items.iter().any(|s| s.to_lowercase().contains(&needle))
                    }
                    CellValue::Null => false,
                    other => other.display_string().to_lowercase().contains(&needle),
                }
            }
            StyleConditionOp::Gt => compare_cell_with_str(cell, target)
                .is_some_and(|ord| ord == Ordering::Greater),
            StyleConditionOp::Gte => compare_cell_with_str(cell, target)
                .is_some_and(|ord| matches!(ord, Ordering::Greater | Ordering::Equal)),
            StyleConditionOp::Lt => compare_cell_with_str(cell, target)
                .is_some_and(|ord| ord == Ordering::Less),
            StyleConditionOp::Lte => compare_cell_with_str(cell, target)
                .is_some_and(|ord| matches!(ord, Ordering::Less | Ordering::Equal)),
        }
    }
}

fn cell_as_f64(v: &CellValue) -> Option<f64> {
    match v {
        CellValue::Integer(i) => Some(*i as f64),
        CellValue::Number(n) if n.is_finite() => Some(*n),
        _ => None,
    }
}

fn compare_cell_with_str(cell: &CellValue, target: &str) -> Option<Ordering> {
    if target.is_empty() {
        return None;
    }
    match cell {
        CellValue::Integer(i) => target
            .parse::<f64>()
            .ok()
            .and_then(|b| (*i as f64).partial_cmp(&b)),
        CellValue::Number(n) if n.is_finite() => {
            target.parse::<f64>().ok().and_then(|b| n.partial_cmp(&b))
        }
        CellValue::Date(d) => NaiveDate::parse_from_str(target, "%Y-%m-%d")
            .ok()
            .map(|b| d.cmp(&b)),
        CellValue::Text(s) => Some(s.as_str().cmp(target)),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ColumnOptions {
    #[serde(default)]
    pub choices: Vec<SelectOption>,
    #[serde(default)]
    pub precision: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<CellValue>,
    /// Target physical table name for `ColType::Reference`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_table: Option<String>,
    /// Optional display column in the referenced table (defaults to target table's primary column).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_display_col: Option<String>,
    /// Optional formatting suffix for formula/numeric cells (e.g. "%", "¥").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Render inline `- / +` atomic stepper buttons on numeric/integer cells.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stepper: bool,
    /// Conditional styling rules evaluated against this column's values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_rules: Vec<ConditionalStyleRule>,
}

/// Build default initial physical cell values for a newly created row using each column's
/// configured `options.default_value` (falling back to type-safe defaults when omitted).
pub fn build_default_row_values(
    schema: &TableSchema,
    primary_fallback_label: Option<&str>,
) -> BTreeMap<String, CellValue> {
    let mut values = BTreeMap::new();
    let primary_name = schema.primary_column().map(|c| c.name.as_str());
    for col in &schema.columns {
        if col.is_formula || col.col_type == ColType::Formula {
            continue;
        }
        if let Some(default_val) = &col.options.default_value
            && !default_val.is_null()
        {
            values.insert(col.name.clone(), default_val.clone());
            continue;
        }
        if primary_name == Some(col.name.as_str())
            && let Some(label) = primary_fallback_label
            && !label.is_empty()
        {
            values.insert(col.name.clone(), CellValue::Text(label.to_string()));
            continue;
        }
        match col.col_type {
            ColType::Boolean => {
                values.insert(col.name.clone(), CellValue::Boolean(false));
            }
            ColType::SingleSelect => {
                if let Some(first) = col.options.choices.first() {
                    values.insert(col.name.clone(), CellValue::Text(first.value.clone()));
                }
            }
            ColType::Integer => {
                values.insert(col.name.clone(), CellValue::Integer(0));
            }
            _ => {}
        }
    }
    values
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnSchema {
    pub id: ColId,
    pub table_id: i64,
    pub name: String,
    pub display_name: String,
    pub col_type: ColType,
    pub is_formula: bool,
    pub formula_expr: Option<String>,
    pub formula_version: i32,
    pub options: ColumnOptions,
    pub width_px: f32,
    pub position: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSummary {
    pub id: i64,
    pub name: String,
    pub display_name: String,
    pub tree_enabled: bool,
    pub primary_col_id: Option<ColId>,
    pub row_count: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableSchema {
    pub id: i64,
    pub name: String,
    pub display_name: String,
    pub tree_enabled: bool,
    pub primary_col_id: Option<ColId>,
    pub columns: Vec<ColumnSchema>,
}

impl TableSchema {
    pub fn column_by_name(&self, name: &str) -> Option<&ColumnSchema> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn column_by_id(&self, id: ColId) -> Option<&ColumnSchema> {
        self.columns.iter().find(|c| c.id == id)
    }

    pub fn primary_column(&self) -> Option<&ColumnSchema> {
        self.primary_col_id
            .and_then(|id| self.column_by_id(id))
            .or_else(|| self.columns.first())
    }

    pub fn has_formula_columns(&self) -> bool {
        self.columns.iter().any(|c| c.is_formula)
    }

    pub fn referenced_tables(&self) -> Vec<String> {
        let mut out = Vec::new();
        for col in &self.columns {
            if col.col_type == ColType::Reference
                && let Some(target) = col.options.ref_table.as_deref()
                && !out.iter().any(|t| t == target)
            {
                out.push(target.to_string());
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", content = "message", rename_all = "snake_case")]
pub enum FormulaError {
    Timeout,
    MemoryLimit,
    Syntax(String),
    Runtime(String),
    Cycle(String),
    ReferenceMissing(String),
}

impl FormulaError {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::Timeout => "#TIMEOUT",
            Self::MemoryLimit => "#MEM",
            Self::Cycle(_) => "#CYCLE",
            Self::ReferenceMissing(_) => "#REF",
            Self::Syntax(_) | Self::Runtime(_) => "#ERR",
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::Timeout => "Formula execution timed out (>50ms)".to_string(),
            Self::MemoryLimit => "Formula exceeded 32MB sandbox memory limit".to_string(),
            Self::Syntax(msg) => format!("Syntax error: {msg}"),
            Self::Runtime(msg) => msg.clone(),
            Self::Cycle(msg) => format!("Dependency cycle: {msg}"),
            Self::ReferenceMissing(msg) => format!("Reference error: {msg}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum CellValue {
    Null,
    Text(String),
    Number(f64),
    Integer(i64),
    Boolean(bool),
    Date(NaiveDate),
    MultiSelect(Vec<String>),
    Error(FormulaError),
}

impl CellValue {
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Self::Error(_))
    }

    pub fn as_error(&self) -> Option<&FormulaError> {
        match self {
            Self::Error(err) => Some(err),
            _ => None,
        }
    }

    pub fn as_row_id(&self) -> Option<RowId> {
        match self {
            Self::Integer(i) => Some(*i),
            Self::Number(n) if n.is_finite() && n.fract() == 0.0 => Some(*n as i64),
            _ => None,
        }
    }

    pub fn display_string(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Text(s) => s.clone(),
            Self::Number(n) => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    format!("{:.0}", n)
                } else {
                    format!("{:.2}", n)
                }
            }
            Self::Integer(i) => i.to_string(),
            Self::Boolean(b) => {
                if *b {
                    "true".to_string()
                } else {
                    "false".to_string()
                }
            }
            Self::Date(d) => d.format("%Y-%m-%d").to_string(),
            Self::MultiSelect(items) => items.join(", "),
            Self::Error(err) => err.badge().to_string(),
        }
    }

    pub fn to_plain_json(&self) -> serde_json::Value {
        match self {
            Self::Null => serde_json::Value::Null,
            Self::Text(s) => serde_json::Value::String(s.clone()),
            Self::Number(n) => serde_json::Number::from_f64(*n)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Self::Integer(i) => serde_json::Value::Number((*i).into()),
            Self::Boolean(b) => serde_json::Value::Bool(*b),
            Self::Date(d) => serde_json::Value::String(d.format("%Y-%m-%d").to_string()),
            Self::MultiSelect(items) => serde_json::Value::Array(
                items
                    .iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            ),
            Self::Error(err) => serde_json::json!({
                "__error": err.badge(),
                "detail": err.detail(),
            }),
        }
    }

    pub fn from_json_for_column(col: &ColumnSchema, raw: &serde_json::Value) -> Result<Self> {
        if raw.is_null() {
            return Ok(Self::Null);
        }
        match col.col_type {
            ColType::Text => match raw {
                serde_json::Value::String(s) => Ok(if s.is_empty() {
                    Self::Null
                } else {
                    Self::Text(s.clone())
                }),
                other => Ok(Self::Text(other.to_string())),
            },
            ColType::Number => match raw {
                serde_json::Value::Number(n) => {
                    let f = n.as_f64().ok_or_else(|| CoreError::InvalidValue {
                        column: col.name.clone(),
                        expected: "number".to_string(),
                        detail: "cannot convert JSON number to f64".to_string(),
                    })?;
                    if !f.is_finite() {
                        return Err(CoreError::InvalidValue {
                            column: col.name.clone(),
                            expected: "finite number".to_string(),
                            detail: "NaN/Infinity is not allowed".to_string(),
                        });
                    }
                    Ok(Self::Number(f))
                }
                serde_json::Value::String(s) => {
                    Self::parse_from_input(&col.name, col.col_type, s, &col.options)
                }
                _ => Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "number".to_string(),
                    detail: format!("unexpected JSON value `{raw}`"),
                }),
            },
            ColType::Integer | ColType::Reference => match raw {
                serde_json::Value::Number(n) => {
                    let i = n.as_i64().ok_or_else(|| CoreError::InvalidValue {
                        column: col.name.clone(),
                        expected: "integer".to_string(),
                        detail: format!("`{raw}` is not an integer"),
                    })?;
                    Ok(Self::Integer(i))
                }
                serde_json::Value::String(s) => {
                    Self::parse_from_input(&col.name, col.col_type, s, &col.options)
                }
                _ => Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "integer".to_string(),
                    detail: format!("unexpected JSON value `{raw}`"),
                }),
            },
            ColType::Boolean => match raw {
                serde_json::Value::Bool(b) => Ok(Self::Boolean(*b)),
                serde_json::Value::String(s) => {
                    Self::parse_from_input(&col.name, col.col_type, s, &col.options)
                }
                _ => Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "boolean".to_string(),
                    detail: format!("unexpected JSON value `{raw}`"),
                }),
            },
            ColType::Date => match raw {
                serde_json::Value::String(s) => {
                    Self::parse_from_input(&col.name, col.col_type, s, &col.options)
                }
                _ => Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "YYYY-MM-DD".to_string(),
                    detail: format!("unexpected JSON value `{raw}`"),
                }),
            },
            ColType::SingleSelect => match raw {
                serde_json::Value::String(s) => {
                    Self::parse_from_input(&col.name, col.col_type, s, &col.options)
                }
                _ => Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "single_select string".to_string(),
                    detail: format!("unexpected JSON value `{raw}`"),
                }),
            },
            ColType::MultiSelect => match raw {
                serde_json::Value::Array(arr) => {
                    let mut items = Vec::with_capacity(arr.len());
                    for entry in arr {
                        let s = entry.as_str().ok_or_else(|| CoreError::InvalidValue {
                            column: col.name.clone(),
                            expected: "array of strings".to_string(),
                            detail: format!("non-string item `{entry}`"),
                        })?;
                        if !col.options.choices.is_empty()
                            && !col.options.choices.iter().any(|c| c.value == s)
                        {
                            return Err(CoreError::InvalidValue {
                                column: col.name.clone(),
                                expected: "configured choice values".to_string(),
                                detail: format!("`{s}` is not a configured choice"),
                            });
                        }
                        items.push(s.to_string());
                    }
                    Ok(Self::MultiSelect(items))
                }
                serde_json::Value::String(s) => {
                    Self::parse_from_input(&col.name, col.col_type, s, &col.options)
                }
                _ => Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "array of strings".to_string(),
                    detail: format!("unexpected JSON value `{raw}`"),
                }),
            },
            ColType::Formula => Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "formula columns are read-only".to_string(),
            }),
        }
    }

    pub fn parse_from_input(
        column_name: &str,
        col_type: ColType,
        raw: &str,
        options: &ColumnOptions,
    ) -> Result<Self> {
        let trimmed = raw.trim();
        match col_type {
            ColType::Text => {
                if raw.is_empty() {
                    Ok(Self::Null)
                } else {
                    Ok(Self::Text(raw.to_string()))
                }
            }
            ColType::Number => {
                if trimmed.is_empty() {
                    Ok(Self::Null)
                } else {
                    let parsed = trimmed.parse::<f64>().map_err(|e| CoreError::InvalidValue {
                        column: column_name.to_string(),
                        expected: "number".to_string(),
                        detail: e.to_string(),
                    })?;
                    if !parsed.is_finite() {
                        return Err(CoreError::InvalidValue {
                            column: column_name.to_string(),
                            expected: "finite number".to_string(),
                            detail: "NaN/Infinity is not allowed".to_string(),
                        });
                    }
                    Ok(Self::Number(parsed))
                }
            }
            ColType::Integer | ColType::Reference => {
                if trimmed.is_empty() {
                    Ok(Self::Null)
                } else {
                    let clean = trimmed.strip_prefix('#').unwrap_or(trimmed);
                    let parsed = clean.parse::<i64>().map_err(|e| CoreError::InvalidValue {
                        column: column_name.to_string(),
                        expected: if col_type == ColType::Reference {
                            "row id integer".to_string()
                        } else {
                            "integer".to_string()
                        },
                        detail: e.to_string(),
                    })?;
                    Ok(Self::Integer(parsed))
                }
            }
            ColType::Boolean => {
                if trimmed.is_empty() {
                    Ok(Self::Boolean(false))
                } else {
                    match trimmed.to_ascii_lowercase().as_str() {
                        "true" | "1" | "yes" | "y" | "on" => Ok(Self::Boolean(true)),
                        "false" | "0" | "no" | "n" | "off" => Ok(Self::Boolean(false)),
                        _ => Err(CoreError::InvalidValue {
                            column: column_name.to_string(),
                            expected: "boolean (true/false)".to_string(),
                            detail: format!("cannot parse `{trimmed}`"),
                        }),
                    }
                }
            }
            ColType::Date => {
                if trimmed.is_empty() {
                    Ok(Self::Null)
                } else {
                    let date = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").map_err(|e| {
                        CoreError::InvalidValue {
                            column: column_name.to_string(),
                            expected: "YYYY-MM-DD".to_string(),
                            detail: e.to_string(),
                        }
                    })?;
                    Ok(Self::Date(date))
                }
            }
            ColType::SingleSelect => {
                if trimmed.is_empty() {
                    Ok(Self::Null)
                } else {
                    if !options.choices.is_empty()
                        && !options.choices.iter().any(|c| c.value == trimmed)
                    {
                        let valid = options
                            .choices
                            .iter()
                            .map(|c| c.value.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(CoreError::InvalidValue {
                            column: column_name.to_string(),
                            expected: format!("one of [{valid}]"),
                            detail: format!("`{trimmed}` is not a configured choice"),
                        });
                    }
                    Ok(Self::Text(trimmed.to_string()))
                }
            }
            ColType::MultiSelect => {
                if trimmed.is_empty() {
                    Ok(Self::MultiSelect(Vec::new()))
                } else {
                    let items: Vec<String> = trimmed
                        .split(',')
                        .map(|part| part.trim().to_string())
                        .filter(|part| !part.is_empty())
                        .collect();
                    if !options.choices.is_empty() {
                        for item in &items {
                            if !options.choices.iter().any(|c| &c.value == item) {
                                return Err(CoreError::InvalidValue {
                                    column: column_name.to_string(),
                                    expected: "configured choice values".to_string(),
                                    detail: format!("`{item}` is not a configured choice"),
                                });
                            }
                        }
                    }
                    Ok(Self::MultiSelect(items))
                }
            }
            ColType::Formula => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "writable column".to_string(),
                detail: "formula columns are read-only".to_string(),
            }),
        }
    }

    pub fn matches_query(&self, query_lower: &str) -> bool {
        if query_lower.is_empty() {
            return true;
        }
        self.display_string().to_lowercase().contains(query_lower)
    }

    pub fn cmp_value(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Null, _) => Ordering::Greater,
            (_, Self::Null) => Ordering::Less,
            (Self::Error(_), Self::Error(_)) => Ordering::Equal,
            (Self::Error(_), _) => Ordering::Greater,
            (_, Self::Error(_)) => Ordering::Less,
            (Self::Text(a), Self::Text(b)) => a.to_lowercase().cmp(&b.to_lowercase()),
            (Self::Number(a), Self::Number(b)) => a.total_cmp(b),
            (Self::Integer(a), Self::Integer(b)) => a.cmp(b),
            (Self::Number(a), Self::Integer(b)) => a.total_cmp(&(*b as f64)),
            (Self::Integer(a), Self::Number(b)) => (*a as f64).total_cmp(b),
            (Self::Boolean(a), Self::Boolean(b)) => a.cmp(b),
            (Self::Date(a), Self::Date(b)) => a.cmp(b),
            (Self::MultiSelect(a), Self::MultiSelect(b)) => a.cmp(b),
            (a, b) => a.display_string().cmp(&b.display_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RowData {
    pub id: RowId,
    pub parent_id: Option<RowId>,
    pub sort_order: f64,
    pub row_version: i64,
    pub values: BTreeMap<String, CellValue>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl RowData {
    pub fn get(&self, col_name: &str) -> &CellValue {
        self.values.get(col_name).unwrap_or(&CellValue::Null)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortDirection {
    None,
    Ascending,
    Descending,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SortSpec {
    pub column_name: String,
    pub direction: SortDirection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildDeletePolicy {
    Reject,
    Reparent,
    Cascade,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewColumnDef {
    pub name: String,
    pub display_name: String,
    pub col_type: ColType,
    #[serde(default)]
    pub is_formula: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula_expr: Option<String>,
    pub options: ColumnOptions,
    pub width_px: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewTableDef {
    pub name: String,
    pub display_name: String,
    pub tree_enabled: bool,
    pub primary_column_name: Option<String>,
    pub columns: Vec<NewColumnDef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageLayout {
    pub id: i64,
    pub name: String,
    pub dock_state_json: serde_json::Value,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetLinkKind {
    DetailOfSelected,
    FilterByForeignKey,
}

impl WidgetLinkKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DetailOfSelected => "detail_of_selected",
            Self::FilterByForeignKey => "filter_by_foreign_key",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "detail_of_selected" => Ok(Self::DetailOfSelected),
            "filter_by_foreign_key" => Ok(Self::FilterByForeignKey),
            other => Err(CoreError::InvalidValue {
                column: "link_kind".to_string(),
                expected: "detail_of_selected | filter_by_foreign_key".to_string(),
                detail: format!("unknown link kind `{other}`"),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetLink {
    pub id: i64,
    pub page_id: i64,
    pub source_widget_id: String,
    pub target_widget_id: String,
    pub link_kind: WidgetLinkKind,
    pub target_column_name: Option<String>,
}

/// Partial update patch for editing a column's metadata and/or physical SQL type in place.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ColumnUpdatePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col_type: Option<ColType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<ColumnOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_px: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewType {
    #[default]
    TreeGrid,
    Grid,
    Kanban,
    Gantt,
}

impl ViewType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TreeGrid => "tree_grid",
            Self::Grid => "grid",
            Self::Kanban => "kanban",
            Self::Gantt => "gantt",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "tree_grid" => Ok(Self::TreeGrid),
            "grid" => Ok(Self::Grid),
            "kanban" => Ok(Self::Kanban),
            "gantt" => Ok(Self::Gantt),
            other => Err(CoreError::InvalidValue {
                column: "view_type".to_string(),
                expected: "tree_grid | grid | kanban | gantt".to_string(),
                detail: format!("unknown view type `{other}`"),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GanttScale {
    Day,
    #[default]
    Week,
    Month,
}

impl GanttScale {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "day" => Ok(Self::Day),
            "week" => Ok(Self::Week),
            "month" => Ok(Self::Month),
            other => Err(CoreError::InvalidValue {
                column: "gantt.scale".to_string(),
                expected: "day | week | month".to_string(),
                detail: format!("unknown gantt scale `{other}`"),
            }),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GanttViewConfig {
    /// Physical name of the `ColType::Date` column used as bar start date (or single date).
    #[serde(default)]
    pub start_date_col: String,
    /// Optional physical name of the `ColType::Date` column used as bar end date.
    /// When `None`, rows render as single-day milestones using `start_date_col`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_date_col: Option<String>,
    /// Optional physical name of a `ColType::SingleSelect` column used to color task bars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_by_column: Option<String>,
    /// Timeline zoom scale (`day` | `week` | `month`), defaulting to `week`.
    #[serde(default)]
    pub scale: GanttScale,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KanbanViewConfig {
    /// Physical name of the `ColType::SingleSelect` column used to generate lanes.
    #[serde(default)]
    pub group_by_column: String,
    /// Additional physical or formula column names rendered on each card
    /// (when empty, defaults to the first 3 visible non-primary, non-group columns).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub card_columns: Vec<String>,
    /// When true, hide lanes with zero matching cards (including Ungrouped).
    #[serde(default, skip_serializing_if = "is_false")]
    pub hide_empty_lanes: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterCombinator {
    #[default]
    And,
    Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    Eq,
    Ne,
    Contains,
    Gt,
    Gte,
    Lt,
    Lte,
    Between,
    IsTrue,
    IsFalse,
    IsEmpty,
    IsNotEmpty,
}

impl FilterOp {
    pub fn needs_value(self) -> bool {
        !matches!(
            self,
            Self::IsTrue | Self::IsFalse | Self::IsEmpty | Self::IsNotEmpty
        )
    }

    pub fn is_between(self) -> bool {
        matches!(self, Self::Between)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterRule {
    pub column: String,
    pub op: FilterOp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_end: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct FilterGroup {
    #[serde(default)]
    pub combinator: FilterCombinator,
    #[serde(default)]
    pub rules: Vec<FilterRule>,
}

impl FilterGroup {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupAggOp {
    #[default]
    None,
    CountNonEmpty,
    Sum,
    Avg,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupByConfig {
    pub column: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aggregations: BTreeMap<String, GroupAggOp>,
}

pub const MIN_COLUMN_WIDTH_PX: f32 = 64.0;
pub const MAX_COLUMN_WIDTH_PX: f32 = 960.0;

/// Clamp a logical pixel column width into `[64.0, 960.0]`, returning `None`
/// for non-finite or non-positive values.
pub fn clamp_column_width(width: f32) -> Option<f32> {
    if !width.is_finite() || width <= 0.0 {
        return None;
    }
    Some(width.clamp(MIN_COLUMN_WIDTH_PX, MAX_COLUMN_WIDTH_PX))
}

/// Sanitize a column-width map: drop empty/synthetic keys (`__*`) and non-finite/non-positive
/// widths, clamping valid widths into `[64.0, 960.0]`.
pub fn sanitize_column_widths(widths: &BTreeMap<String, f32>) -> BTreeMap<String, f32> {
    widths
        .iter()
        .filter_map(|(k, &v)| {
            let key = k.trim();
            if key.is_empty() || key.starts_with("__") {
                return None;
            }
            clamp_column_width(v).map(|clamped| (key.to_string(), clamped))
        })
        .collect()
}

fn deserialize_column_widths<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, f32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<BTreeMap<String, f32>>::deserialize(deserializer)?;
    Ok(raw
        .as_ref()
        .map(sanitize_column_widths)
        .unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewConfig {
    #[serde(default)]
    pub filter_query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<SortSpec>,
    #[serde(default)]
    pub hidden_columns: Vec<String>,
    #[serde(default)]
    pub column_order: Vec<String>,
    #[serde(default = "default_true")]
    pub show_row_numbers: bool,
    /// Freeze the left gutter (selection + row numbers) and primary column while scrolling horizontally.
    #[serde(default = "default_true")]
    pub freeze_first_column: bool,
    /// Per-view persisted logical pixel column widths keyed by physical column name.
    #[serde(
        default,
        deserialize_with = "deserialize_column_widths",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub column_widths: BTreeMap<String, f32>,
    /// Kanban-specific view settings (isolated top-level namespace).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kanban: Option<KanbanViewConfig>,
    /// Gantt-specific view settings (isolated top-level namespace).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gantt: Option<GanttViewConfig>,
    /// Structured field filter group persisted with the view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<FilterGroup>,
    /// Single-select Group By & subtotal aggregation configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<GroupByConfig>,
    /// Unknown/parallel top-level view config namespaces preserved across read/write round-trips
    /// so concurrent or future view types never overwrite each other.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ViewConfig {
    /// Resolve the effective logical width for `col`: view override (clamped) -> schema default (clamped) -> 160px.
    pub fn resolved_column_width(&self, col: &ColumnSchema) -> f32 {
        self.column_widths
            .get(&col.name)
            .copied()
            .and_then(clamp_column_width)
            .or_else(|| clamp_column_width(col.width_px))
            .unwrap_or(160.0)
    }
}

impl Default for ViewConfig {
    fn default() -> Self {
        Self {
            filter_query: String::new(),
            sort: None,
            hidden_columns: Vec::new(),
            column_order: Vec::new(),
            show_row_numbers: true,
            freeze_first_column: true,
            column_widths: BTreeMap::new(),
            kanban: None,
            gantt: None,
            filters: None,
            group_by: None,
            extra: BTreeMap::new(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewDef {
    pub id: i64,
    pub table_id: i64,
    pub name: String,
    pub view_type: ViewType,
    pub config: ViewConfig,
    pub position: i32,
}

// ---------------------------------------------------------------------------
// Row-Level Change Audit & Provenance
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorSource {
    Desktop,
    Mcp,
    Rollback,
    #[default]
    External,
}

impl ActorSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Mcp => "mcp",
            Self::Rollback => "rollback",
            Self::External => "external",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "desktop" => Self::Desktop,
            "mcp" => Self::Mcp,
            "rollback" => Self::Rollback,
            _ => Self::External,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditContext {
    pub source: ActorSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_override: Option<String>,
}

impl AuditContext {
    pub fn desktop() -> Self {
        Self {
            source: ActorSource::Desktop,
            detail: Some("teabloom-app".to_string()),
            batch_id: None,
            op_override: None,
        }
    }

    pub fn mcp() -> Self {
        Self {
            source: ActorSource::Mcp,
            detail: Some("teabloom-mcp".to_string()),
            batch_id: None,
            op_override: None,
        }
    }

    pub fn rollback(detail: impl Into<String>) -> Self {
        Self {
            source: ActorSource::Rollback,
            detail: Some(detail.into()),
            batch_id: None,
            op_override: Some("rollback".to_string()),
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn with_batch_id(mut self, batch_id: impl Into<String>) -> Self {
        self.batch_id = Some(batch_id.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RowAuditEntry {
    pub id: i64,
    pub table_name: String,
    pub row_id: RowId,
    pub op: String,
    pub actor_source: ActorSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_data: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_data: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    pub changed_fields: Vec<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RollbackResult {
    pub audit_id: i64,
    pub table_name: String,
    pub row_id: RowId,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_row: Option<RowData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_row_id: Option<RowId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_columns: Vec<String>,
    #[serde(default)]
    pub parent_reset_to_root: bool,
}

// ---------------------------------------------------------------------------
// Transactional Batch Row Operations & Query Options
// ---------------------------------------------------------------------------

pub const MAX_BATCH_ROW_OPS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BatchRowOp {
    Create {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<RowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sort_order: Option<f64>,
        values: serde_json::Map<String, serde_json::Value>,
    },
    Update {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<RowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_row_version: Option<i64>,
        patch: serde_json::Map<String, serde_json::Value>,
    },
    Delete {
        id: RowId,
        child_policy: ChildDeletePolicy,
    },
    MoveNode {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<RowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_parent_id: Option<RowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_parent_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_sort_order: Option<f64>,
    },
    AdjustNumeric {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<RowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_ref: Option<String>,
        column: String,
        delta: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_value: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_value: Option<f64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchOpResult {
    pub op_index: usize,
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_id: Option<RowId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_count: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchWriteResult {
    pub table: String,
    pub batch_id: String,
    pub applied_count: usize,
    pub ref_map: BTreeMap<String, RowId>,
    pub results: Vec<BatchOpResult>,
}

#[derive(Debug, Clone, Default)]
pub struct QueryRowsOptions {
    pub filters: Option<serde_json::Map<String, serde_json::Value>>,
    pub sort: Option<SortSpec>,
    pub limit: usize,
    pub offset: usize,
    pub include_formulas: bool,
    pub columns: Option<Vec<String>>,
    pub omit_nulls: bool,
    pub view_id: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct GetTreeOptions {
    pub root_id: Option<RowId>,
    pub max_depth: Option<u32>,
    pub include_formulas: bool,
    pub columns: Option<Vec<String>>,
    pub omit_nulls: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditional_style_rule_matches_common_operators() {
        let eq_done = ConditionalStyleRule {
            op: StyleConditionOp::Equals,
            value: Some("done".to_string()),
            ..Default::default()
        };
        assert!(eq_done.matches(&CellValue::Text("Done".into())));
        assert!(eq_done.matches(&CellValue::MultiSelect(vec!["Urgent".into(), "Done".into()])));
        assert!(!eq_done.matches(&CellValue::Text("Todo".into())));

        let lt_ten = ConditionalStyleRule {
            op: StyleConditionOp::Lt,
            value: Some("10".to_string()),
            ..Default::default()
        };
        assert!(lt_ten.matches(&CellValue::Integer(5)));
        assert!(!lt_ten.matches(&CellValue::Integer(10)));

        let is_true = ConditionalStyleRule {
            op: StyleConditionOp::IsTrue,
            ..Default::default()
        };
        assert!(is_true.matches(&CellValue::Boolean(true)));
        assert!(!is_true.matches(&CellValue::Boolean(false)));

        let is_empty = ConditionalStyleRule {
            op: StyleConditionOp::IsEmpty,
            ..Default::default()
        };
        assert!(is_empty.matches(&CellValue::Null));
        assert!(is_empty.matches(&CellValue::Text("  ".into())));
        assert!(is_empty.matches(&CellValue::MultiSelect(Vec::new())));
        assert!(!is_empty.matches(&CellValue::Text("ok".into())));
    }

    #[test]
    fn view_config_deserializes_legacy_json_with_row_numbers_enabled() {
        let cfg: ViewConfig = serde_json::from_str(r#"{"filter_query":"abc"}"#).unwrap();
        assert!(cfg.show_row_numbers);
        assert!(cfg.freeze_first_column);
        assert!(cfg.column_widths.is_empty());
        assert_eq!(cfg.filter_query, "abc");
        assert!(cfg.gantt.is_none());
    }

    #[test]
    fn view_config_gantt_round_trips_without_clobbering_kanban_or_extra() {
        let raw = r#"{
            "filter_query": "release",
            "kanban": {"group_by_column": "status"},
            "gantt": {"start_date_col": "start_date", "end_date_col": "due_date", "color_by_column": "status", "scale": "month"},
            "future_plugin": {"enabled": true}
        }"#;
        let cfg: ViewConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(
            cfg.kanban.as_ref().map(|k| k.group_by_column.as_str()),
            Some("status")
        );
        let gantt = cfg.gantt.as_ref().expect("gantt config");
        assert_eq!(gantt.start_date_col, "start_date");
        assert_eq!(gantt.end_date_col.as_deref(), Some("due_date"));
        assert_eq!(gantt.color_by_column.as_deref(), Some("status"));
        assert_eq!(gantt.scale, GanttScale::Month);
        assert!(cfg.extra.contains_key("future_plugin"));

        let serialized = serde_json::to_string(&cfg).unwrap();
        let reparsed: ViewConfig = serde_json::from_str(&serialized).unwrap();
        assert_eq!(reparsed, cfg);
        assert_eq!(ViewType::parse("gantt").unwrap(), ViewType::Gantt);
        assert_eq!(ViewType::Gantt.as_str(), "gantt");
    }

    #[test]
    fn view_config_column_widths_sanitizes_clamps_and_preserves_extra() {
        let cfg: ViewConfig = serde_json::from_str(
            r#"{
                "freeze_first_column": false,
                "column_widths": {
                    "title": 32.0,
                    "notes": 2400.0,
                    "status": 180.0,
                    "zero": 0.0,
                    "neg": -10.0,
                    "__select__": 40.0
                },
                "future_ns": {"v": 1}
            }"#,
        )
        .unwrap();
        assert!(!cfg.freeze_first_column);
        assert_eq!(cfg.column_widths.get("title"), Some(&MIN_COLUMN_WIDTH_PX));
        assert_eq!(cfg.column_widths.get("notes"), Some(&MAX_COLUMN_WIDTH_PX));
        assert_eq!(cfg.column_widths.get("status"), Some(&180.0));
        assert!(!cfg.column_widths.contains_key("zero"));
        assert!(!cfg.column_widths.contains_key("neg"));
        assert!(!cfg.column_widths.contains_key("__select__"));
        assert!(cfg.extra.contains_key("future_ns"));

        let default_json = serde_json::to_value(ViewConfig::default()).unwrap();
        assert!(default_json.get("column_widths").is_none());
        assert_eq!(default_json.get("freeze_first_column"), Some(&serde_json::Value::Bool(true)));
    }

    #[test]
    fn clamp_column_width_filters_invalid_values() {
        assert_eq!(clamp_column_width(f32::NAN), None);
        assert_eq!(clamp_column_width(f32::INFINITY), None);
        assert_eq!(clamp_column_width(0.0), None);
        assert_eq!(clamp_column_width(-5.0), None);
        assert_eq!(clamp_column_width(20.0), Some(MIN_COLUMN_WIDTH_PX));
        assert_eq!(clamp_column_width(220.0), Some(220.0));
        assert_eq!(clamp_column_width(2000.0), Some(MAX_COLUMN_WIDTH_PX));
    }

    #[test]
    fn build_default_row_values_honors_column_defaults() {
        let schema = TableSchema {
            id: 1,
            name: "t".into(),
            display_name: "T".into(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "title".into(),
                    display_name: "Title".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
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
                    name: "status".into(),
                    display_name: "Status".into(),
                    col_type: ColType::SingleSelect,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions {
                        choices: vec![
                            SelectOption::new("Todo", Some("slate")),
                            SelectOption::new("Doing", Some("blue")),
                        ],
                        default_value: Some(CellValue::Text("Doing".into())),
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 1,
                },
            ],
        };
        let vals = build_default_row_values(&schema, Some("Fallback"));
        assert_eq!(vals.get("title"), Some(&CellValue::Text("Untitled".into())));
        assert_eq!(vals.get("status"), Some(&CellValue::Text("Doing".into())));
    }
}
