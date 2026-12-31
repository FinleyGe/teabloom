use std::cmp::Ordering;
use std::collections::BTreeMap;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{CoreError, Result};

/// Maximum allowed size of a single uploaded or downloaded attachment (25 MiB).
pub const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// Maximum number of attachments permitted in a single cell.
pub const MAX_ATTACHMENTS_PER_CELL: usize = 20;

/// Strict allowlist of image MIME types eligible for inline thumbnail/lightbox rendering.
/// `image/svg+xml` is intentionally excluded to prevent script/XSS execution.
pub const PREVIEWABLE_IMAGE_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
];

/// Returns true iff `s` is a 64-character lowercase hexadecimal string.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Returns true iff `content_type` is in the strict inline-previewable image allowlist
/// (`image/png`, `image/jpeg`, `image/webp`, `image/gif`).
/// `image/svg+xml` and all other MIME types return `false`.
pub fn is_previewable_image_mime(content_type: &str) -> bool {
    let base = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    PREVIEWABLE_IMAGE_MIMES.contains(&base.as_str())
}

pub type RowId = i64;
pub type ColId = i64;

/// Allowed URL schemes for `ColType::Url` columns.
pub const ALLOWED_URL_SCHEMES: &[&str] = &["http", "https", "mailto"];

/// Check whether `raw` is a safe, already-normalized URL with an allowed scheme
/// (`http`, `https`, or `mailto`) and no control characters or whitespace.
///
/// Desktop UI MUST call this right before invoking `cx.open_url(...)` as a second line of defense.
pub fn is_safe_url(raw: &str) -> bool {
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    match parsed.scheme() {
        "http" | "https" => parsed.host_str().is_some_and(|h| !h.is_empty()),
        "mailto" => is_valid_mailto_path(parsed.path()),
        _ => false,
    }
}

fn is_valid_mailto_path(path: &str) -> bool {
    if path.is_empty() || path.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some((local, domain)) = path.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

fn has_explicit_scheme(s: &str) -> bool {
    let Some(colon) = s.find(':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    let before = &s[..colon];
    if before.contains('/') || before.contains('?') || before.contains('#') {
        return false;
    }
    let mut bytes = before.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
        return false;
    }
    // Distinguish `example.com:8080/path` (host:port without scheme) from `scheme:rest`.
    let after = &s[colon + 1..];
    if before.contains('.') {
        let port_part = after
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("");
        if !port_part.is_empty() && port_part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    true
}

fn looks_like_bare_domain(s: &str) -> bool {
    if s.is_empty() || s.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let host_port = s.split(['/', '?', '#']).next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    if host.is_empty()
        || !host.contains('.')
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
    {
        return false;
    }
    host.split('.')
        .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'))
}

/// Validate and normalize user/MCP/import input for a `ColType::Url` column.
///
/// - Blank/whitespace-only input becomes `Ok(None)` (`CellValue::Null`).
/// - Control characters or embedded whitespace are rejected.
/// - Explicit schemes must be in `http` / `https` / `mailto` (case-insensitive, normalized to lowercase).
/// - Dangerous schemes (`javascript:`, `file:`, `data:`, `vbscript:`, `ftp:`, `tel:`, etc.) are rejected.
/// - Scheme-less domain inputs (e.g. `example.com/docs`) are auto-prefixed with `https://`.
pub fn validate_and_normalize_url(column_name: &str, raw: &str) -> Result<Option<String>> {
    if raw.chars().any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r')) {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "valid http://, https://, or mailto: URL".to_string(),
            detail: "URL cannot contain control characters".to_string(),
        });
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "valid http://, https://, or mailto: URL".to_string(),
            detail: "URL cannot contain whitespace or control characters".to_string(),
        });
    }

    let candidate = if has_explicit_scheme(trimmed) {
        trimmed.to_string()
    } else if looks_like_bare_domain(trimmed) {
        format!("https://{trimmed}")
    } else {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "valid http://, https://, or mailto: URL".to_string(),
            detail: format!("`{trimmed}` is not a valid URL"),
        });
    };

    let parsed = Url::parse(&candidate).map_err(|e| CoreError::InvalidValue {
        column: column_name.to_string(),
        expected: "valid http://, https://, or mailto: URL".to_string(),
        detail: format!("invalid URL `{trimmed}`: {e}"),
    })?;

    let scheme = parsed.scheme();
    if !ALLOWED_URL_SCHEMES.contains(&scheme) {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "http, https, or mailto URL".to_string(),
            detail: format!("disallowed URL scheme `{scheme}:`"),
        });
    }

    match scheme {
        "http" | "https" => {
            if parsed.host_str().is_none_or(|h| h.is_empty()) {
                return Err(CoreError::InvalidValue {
                    column: column_name.to_string(),
                    expected: "valid http:// or https:// URL with host".to_string(),
                    detail: format!("URL `{trimmed}` is missing a host"),
                });
            }
        }
        "mailto" => {
            if !is_valid_mailto_path(parsed.path()) {
                return Err(CoreError::InvalidValue {
                    column: column_name.to_string(),
                    expected: "valid mailto:user@domain address".to_string(),
                    detail: format!("invalid mailto URL `{trimmed}`"),
                });
            }
        }
        _ => unreachable!(),
    }

    let normalized = parsed.as_str().to_string();
    if !is_safe_url(&normalized) {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "valid http://, https://, or mailto: URL".to_string(),
            detail: format!("URL `{trimmed}` failed safety validation"),
        });
    }
    Ok(Some(normalized))
}

/// Compact display label for a URL in table cells / cards: strips `https://`, `http://`, or `mailto:`
/// prefix and a lone trailing slash when there is no path/query/fragment.
pub fn display_url_text(raw: &str) -> &str {
    let stripped = if raw.len() >= 8 && raw[..8].eq_ignore_ascii_case("https://") {
        &raw[8..]
    } else if raw.len() >= 7
        && (raw[..7].eq_ignore_ascii_case("http://") || raw[..7].eq_ignore_ascii_case("mailto:"))
    {
        &raw[7..]
    } else {
        raw
    };
    if let Some(without_slash) = stripped.strip_suffix('/')
        && !without_slash.contains('/')
        && !without_slash.contains('?')
        && !without_slash.contains('#')
    {
        return without_slash;
    }
    stripped
}

/// Inclusive UTC timestamp range parsed from a filter input string.
///
/// - RFC 3339 (`2026-12-16T08:00:00Z`, `2026-12-16T16:00:00+08:00`): exact instant (`start == end`).
/// - Local `YYYY-MM-DD HH:mm:ss`: `[ts, ts + 999_999_999ns]`.
/// - Local `YYYY-MM-DD HH:mm`: `[ts, ts + 59.999_999_999s]`.
/// - Local `YYYY-MM-DD`: `[00:00:00, 23:59:59.999_999_999]` in local timezone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimestampFilterRange {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

pub fn parse_timestamp_filter_range(raw: &str) -> Option<TimestampFilterRange> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        let utc = dt.with_timezone(&Utc);
        return Some(TimestampFilterRange {
            start: utc,
            end: utc,
        });
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        let start = local_naive_to_utc(ndt)?;
        let end = start + chrono::Duration::nanoseconds(999_999_999);
        return Some(TimestampFilterRange { start, end });
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S") {
        let start = local_naive_to_utc(ndt)?;
        let end = start + chrono::Duration::nanoseconds(999_999_999);
        return Some(TimestampFilterRange { start, end });
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M") {
        let start = local_naive_to_utc(ndt)?;
        let end = start + chrono::Duration::seconds(59) + chrono::Duration::nanoseconds(999_999_999);
        return Some(TimestampFilterRange { start, end });
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M") {
        let start = local_naive_to_utc(ndt)?;
        let end = start + chrono::Duration::seconds(59) + chrono::Duration::nanoseconds(999_999_999);
        return Some(TimestampFilterRange { start, end });
    }
    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let start_naive = date.and_hms_opt(0, 0, 0)?;
        let end_naive = date.and_hms_nano_opt(23, 59, 59, 999_999_999)?;
        let start = local_naive_to_utc(start_naive)?;
        let end = local_naive_to_utc(end_naive)?;
        return Some(TimestampFilterRange { start, end });
    }
    None
}

fn local_naive_to_utc(ndt: NaiveDateTime) -> Option<DateTime<Utc>> {
    Local
        .from_local_datetime(&ndt)
        .earliest()
        .or_else(|| Local.from_local_datetime(&ndt).latest())
        .map(|dt| dt.with_timezone(&Utc))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColType {
    Text,
    Url,
    Number,
    Integer,
    Boolean,
    Date,
    CreatedAt,
    UpdatedAt,
    SingleSelect,
    MultiSelect,
    Attachment,
    Reference,
    Formula,
}

impl ColType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Url => "url",
            Self::Number => "number",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Date => "date",
            Self::CreatedAt => "created_at",
            Self::UpdatedAt => "updated_at",
            Self::SingleSelect => "single_select",
            Self::MultiSelect => "multi_select",
            Self::Attachment => "attachment",
            Self::Reference => "reference",
            Self::Formula => "formula",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "text" => Ok(Self::Text),
            "url" => Ok(Self::Url),
            "number" => Ok(Self::Number),
            "integer" => Ok(Self::Integer),
            "boolean" => Ok(Self::Boolean),
            "date" => Ok(Self::Date),
            "created_at" => Ok(Self::CreatedAt),
            "updated_at" => Ok(Self::UpdatedAt),
            "single_select" => Ok(Self::SingleSelect),
            "multi_select" => Ok(Self::MultiSelect),
            "attachment" => Ok(Self::Attachment),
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
            Self::Text | Self::Url | Self::SingleSelect | Self::Formula => "TEXT",
            Self::Number => "DOUBLE PRECISION",
            Self::Integer | Self::Reference => "BIGINT",
            Self::Boolean => "BOOLEAN",
            Self::Date => "DATE",
            Self::CreatedAt | Self::UpdatedAt => "TIMESTAMPTZ",
            Self::MultiSelect => "TEXT[]",
            Self::Attachment => "JSONB",
        }
    }

    pub fn is_numeric(&self) -> bool {
        matches!(self, Self::Number | Self::Integer)
    }

    pub fn is_formula_type(&self) -> bool {
        matches!(self, Self::Formula)
    }

    /// True for zero-migration read-only system timestamp projection columns.
    pub fn is_system_timestamp(&self) -> bool {
        matches!(self, Self::CreatedAt | Self::UpdatedAt)
    }

    /// True for columns that have no dedicated user-owned physical column in `teabloom_data.*`
    /// (formula columns and system timestamp projection columns).
    pub fn is_virtual(&self) -> bool {
        matches!(self, Self::Formula | Self::CreatedAt | Self::UpdatedAt)
    }

    /// True for read-only columns that reject direct user/MCP edits.
    pub fn is_read_only(&self) -> bool {
        self.is_virtual()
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
                CellValue::Attachments(v) => v.is_empty(),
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
        CellValue::Timestamp(dt) => parse_timestamp_filter_range(target).map(|range| {
            if *dt < range.start {
                Ordering::Less
            } else if *dt > range.end {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }),
        CellValue::Text(s) => Some(s.as_str().cmp(target)),
        _ => None,
    }
}

/// Maximum default-value formula length in bytes to prevent pathological inputs.
pub const MAX_DEFAULT_FORMULA_LEN: usize = 2048;

/// Maximum trigger-formula length in bytes to prevent pathological inputs.
pub const MAX_TRIGGER_FORMULA_LEN: usize = 2048;

/// Returns `true` if `col_type` is allowed to configure `ColumnOptions::default_formula`.
///
/// Virtual/read-only columns (`Formula`, `CreatedAt`, `UpdatedAt`), `Attachment`, and
/// `Reference` are explicitly disallowed.
pub fn supports_default_formula(col_type: ColType) -> bool {
    matches!(
        col_type,
        ColType::Date
            | ColType::Text
            | ColType::Url
            | ColType::Number
            | ColType::Integer
            | ColType::Boolean
            | ColType::SingleSelect
            | ColType::MultiSelect
    )
}

/// Returns `true` if `col_type` is allowed to configure `ColumnOptions::trigger_formula`.
///
/// Only editable physical columns are allowed; virtual/read-only columns (`Formula`,
/// `CreatedAt`, `UpdatedAt`) and `Attachment` are disallowed.
pub fn supports_trigger_formula(col_type: ColType) -> bool {
    matches!(
        col_type,
        ColType::Date
            | ColType::Text
            | ColType::Url
            | ColType::Number
            | ColType::Integer
            | ColType::Boolean
            | ColType::SingleSelect
            | ColType::MultiSelect
            | ColType::Reference
    )
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ColumnOptions {
    #[serde(default)]
    pub choices: Vec<SelectOption>,
    #[serde(default)]
    pub precision: Option<u8>,
    /// Static default cell value for newly created rows (mutually exclusive with `default_formula`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<CellValue>,
    /// Dynamic default-value formula evaluated once at row creation time via QuickJS
    /// (e.g. `today()`, `addDays(today(), 7)`, `startOfMonth()`). Mutually exclusive with `default_value`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_formula: Option<String>,
    /// QuickJS trigger formula evaluated on row writes when watched columns change (or on create).
    /// May coexist with `default_value` / `default_formula` on editable physical columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_formula: Option<String>,
    /// Physical column names whose value changes fire `trigger_formula`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trigger_watch_columns: Vec<String>,
    /// Whether `trigger_formula` also runs on row creation (after defaults, with `old === null`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub trigger_on_create: bool,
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
    /// Render and edit this `ColType::Text` column as WYSIWYG Markdown.
    #[serde(default, skip_serializing_if = "is_false")]
    pub markdown: bool,
    /// Conditional styling rules evaluated against this column's values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_rules: Vec<ConditionalStyleRule>,
}

impl ColumnOptions {
    pub fn has_trigger_formula(&self) -> bool {
        self.trigger_formula
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }
}

/// Validate `ColumnOptions` structural invariants for a column of `col_type`.
///
/// Pure synchronous structural validation (never invokes QuickJS `FormulaEngine`; full QuickJS
/// syntax, schema-level watch-column & DAG validation is performed in `CoreService` on
/// `create_table`, `add_column`, and `update_column`):
/// - `options.markdown` may only be `true` on `ColType::Text` columns.
/// - `options.default_formula` and non-null `options.default_value` are mutually exclusive.
/// - `options.default_formula` (when set) must be on a supported column type, non-empty, within
///   `MAX_DEFAULT_FORMULA_LEN`, and statically row-context-free.
/// - `options.trigger_formula` (when set) must be on a supported editable physical column type,
///   non-empty, within `MAX_TRIGGER_FORMULA_LEN`, and must not watch itself or use tree/ref helpers.
pub fn validate_column_options(
    column_name: &str,
    col_type: ColType,
    options: &ColumnOptions,
) -> Result<()> {
    if options.markdown && col_type != ColType::Text {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "markdown option is only allowed on text columns".to_string(),
            detail: format!(
                "cannot enable `markdown` on `{}` column `{column_name}`",
                col_type.as_str()
            ),
        });
    }
    if let Some(expr) = options.default_formula.as_deref() {
        let has_static_default = options
            .default_value
            .as_ref()
            .is_some_and(|v| !v.is_null());
        if has_static_default {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "either default_value or default_formula, not both".to_string(),
                detail: format!(
                    "column `{column_name}` cannot set both `default_value` and `default_formula`"
                ),
            });
        }
        crate::formula::validate_default_formula_static(column_name, col_type, expr)?;
    }
    if let Some(expr) = options.trigger_formula.as_deref() {
        crate::formula::validate_trigger_formula_static(
            column_name,
            col_type,
            expr,
            &options.trigger_watch_columns,
        )?;
    } else if !supports_trigger_formula(col_type)
        && (!options.trigger_watch_columns.is_empty() || options.trigger_on_create)
    {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "column type supporting trigger_formula".to_string(),
            detail: format!(
                "`trigger_formula` is not supported on `{}` column `{column_name}`",
                col_type.as_str()
            ),
        });
    }
    Ok(())
}

/// Compute and validate the effective `ColumnOptions` for an `update_column` operation:
///
/// - When `patch_options` is `Some(opts)`, validates `opts` structurally against `next_type`.
/// - When `patch_options` is `None`, inherits `cur_opts` and automatically clears
///   `markdown = false` if `next_type != ColType::Text`, clears `default_formula` if
///   `next_type` does not support default formulas, and clears `trigger_formula` config if
///   `next_type` does not support trigger formulas.
pub fn resolve_updated_column_options(
    column_name: &str,
    cur_opts: &ColumnOptions,
    next_type: ColType,
    patch_options: Option<&ColumnOptions>,
) -> Result<ColumnOptions> {
    match patch_options {
        Some(opts) => {
            validate_column_options(column_name, next_type, opts)?;
            Ok(opts.clone())
        }
        None => {
            let mut next = cur_opts.clone();
            if next_type != ColType::Text {
                next.markdown = false;
            }
            if let Some(expr) = next.default_formula.as_deref()
                && crate::formula::validate_default_formula_static(column_name, next_type, expr)
                    .is_err()
            {
                next.default_formula = None;
            }
            if !supports_trigger_formula(next_type) {
                next.trigger_formula = None;
                next.trigger_watch_columns.clear();
                next.trigger_on_create = false;
            }
            Ok(next)
        }
    }
}

/// Build default initial physical cell values for a newly created row using each column's
/// static `options.default_value` (falling back to type-safe UI defaults when unconfigured).
///
/// Columns with `options.default_formula` configured are intentionally omitted (never filled with
/// `CellValue::Null` or unrelated UI fallbacks) so the authoritative `CoreService` (local QuickJS
/// or `teabloom-server`) evaluates and writes their default values on row creation.
pub fn build_default_row_values(
    schema: &TableSchema,
    primary_fallback_label: Option<&str>,
) -> BTreeMap<String, CellValue> {
    let mut values = BTreeMap::new();
    let primary_name = schema.primary_column().map(|c| c.name.as_str());
    for col in &schema.columns {
        if col.is_virtual() {
            continue;
        }
        let has_default_formula = col
            .options
            .default_formula
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        if has_default_formula {
            // Leave omitted so authoritative CoreService / teabloom-server evaluates the
            // QuickJS default_formula once at row creation (and never substitutes a UI fallback).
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

impl ColumnSchema {
    pub fn is_system_timestamp(&self) -> bool {
        self.col_type.is_system_timestamp()
    }

    pub fn is_virtual(&self) -> bool {
        self.is_formula || self.col_type.is_virtual()
    }

    pub fn is_read_only(&self) -> bool {
        self.is_virtual()
    }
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

/// Metadata for a single uploaded attachment stored in a `ColType::Attachment` JSONB cell.
/// Binary payloads live in the configured `ObjectStore`; credentials and signed URLs are never
/// persisted inside `AttachmentItem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentItem {
    pub id: String,
    pub key: String,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub uploaded_at: String,
}

impl AttachmentItem {
    /// True only for allowlisted raster image MIME types (`png`, `jpeg`, `webp`, `gif`).
    /// Explicitly returns `false` for `image/svg+xml`.
    pub fn is_previewable_image(&self) -> bool {
        is_previewable_image_mime(&self.content_type)
    }

    pub fn validate(&self, column_name: &str) -> Result<()> {
        if self.id.trim().is_empty() || self.id.chars().any(|c| c.is_control()) {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "valid attachment metadata".to_string(),
                detail: "attachment `id` cannot be empty".to_string(),
            });
        }
        if self.key.trim().is_empty()
            || self.key.contains("..")
            || self.key.contains('\\')
            || self.key.chars().any(|c| c.is_control())
        {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "valid attachment object key".to_string(),
                detail: format!("invalid attachment key `{}`", self.key),
            });
        }
        if self.filename.trim().is_empty()
            || self.filename.contains('/')
            || self.filename.contains('\\')
            || self.filename.contains("..")
            || self.filename.chars().any(|c| c.is_control())
        {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "safe attachment filename".to_string(),
                detail: format!("invalid attachment filename `{}`", self.filename),
            });
        }
        if self.content_type.trim().is_empty() || self.content_type.chars().any(|c| c.is_control())
        {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "valid MIME content_type".to_string(),
                detail: "attachment `content_type` cannot be empty".to_string(),
            });
        }
        if self.size_bytes == 0 {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "non-empty file".to_string(),
                detail: format!("attachment `{}` cannot be empty (0 bytes)", self.filename),
            });
        }
        if self.size_bytes > MAX_ATTACHMENT_BYTES {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: format!("file size <= {MAX_ATTACHMENT_BYTES} bytes (25 MiB)"),
                detail: format!(
                    "attachment `{}` is {} bytes, exceeding 25 MiB limit",
                    self.filename, self.size_bytes
                ),
            });
        }
        if !is_valid_sha256_hex(&self.sha256) {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "64-character lowercase hex sha256".to_string(),
                detail: format!("invalid attachment sha256 `{}`", self.sha256),
            });
        }
        if DateTime::parse_from_rfc3339(&self.uploaded_at).is_err() {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "RFC 3339 UTC timestamp".to_string(),
                detail: format!("invalid attachment uploaded_at `{}`", self.uploaded_at),
            });
        }
        Ok(())
    }
}

/// Validate a slice of `AttachmentItem` metadata against per-cell count and per-item invariants.
pub fn validate_attachments(column_name: &str, items: &[AttachmentItem]) -> Result<()> {
    if items.len() > MAX_ATTACHMENTS_PER_CELL {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: format!("at most {MAX_ATTACHMENTS_PER_CELL} attachments per cell"),
            detail: format!(
                "cell contains {} attachments, exceeding limit of {MAX_ATTACHMENTS_PER_CELL}",
                items.len()
            ),
        });
    }
    for item in items {
        item.validate(column_name)?;
    }
    Ok(())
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
    Timestamp(DateTime<Utc>),
    MultiSelect(Vec<String>),
    Attachments(Vec<AttachmentItem>),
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

    pub fn as_attachments(&self) -> &[AttachmentItem] {
        match self {
            Self::Attachments(items) => items.as_slice(),
            _ => &[],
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
            Self::Timestamp(dt) => dt.to_rfc3339_opts(SecondsFormat::AutoSi, true),
            Self::MultiSelect(items) => items.join(", "),
            Self::Attachments(items) => items
                .iter()
                .map(|a| a.filename.as_str())
                .collect::<Vec<_>>()
                .join(", "),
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
            Self::Timestamp(dt) => {
                serde_json::Value::String(dt.to_rfc3339_opts(SecondsFormat::AutoSi, true))
            }
            Self::MultiSelect(items) => serde_json::Value::Array(
                items
                    .iter()
                    .map(|s| serde_json::Value::String(s.clone()))
                    .collect(),
            ),
            Self::Attachments(items) => {
                serde_json::to_value(items).unwrap_or_else(|_| serde_json::Value::Array(Vec::new()))
            }
            Self::Error(err) => serde_json::json!({
                "__error": err.badge(),
                "detail": err.detail(),
            }),
        }
    }

    pub fn from_json_for_column(col: &ColumnSchema, raw: &serde_json::Value) -> Result<Self> {
        if col.col_type.is_system_timestamp() {
            return Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "system timestamp columns are read-only".to_string(),
            });
        }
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
            ColType::Url => match raw {
                serde_json::Value::String(s) => {
                    Ok(validate_and_normalize_url(&col.name, s)?
                        .map(Self::Text)
                        .unwrap_or(Self::Null))
                }
                _ => Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "valid http://, https://, or mailto: URL string".to_string(),
                    detail: format!("unexpected JSON value `{raw}`"),
                }),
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
            ColType::Attachment => match raw {
                serde_json::Value::Array(_) => {
                    let items: Vec<AttachmentItem> =
                        serde_json::from_value(raw.clone()).map_err(|e| {
                            CoreError::InvalidValue {
                                column: col.name.clone(),
                                expected: "array of attachment metadata objects".to_string(),
                                detail: format!("invalid attachment metadata: {e}"),
                            }
                        })?;
                    validate_attachments(&col.name, &items)?;
                    Ok(Self::Attachments(items))
                }
                _ => Err(CoreError::InvalidValue {
                    column: col.name.clone(),
                    expected: "array of attachment metadata objects".to_string(),
                    detail: format!("unexpected JSON value `{raw}`"),
                }),
            },
            ColType::Formula => Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "formula columns are read-only".to_string(),
            }),
            ColType::CreatedAt | ColType::UpdatedAt => Err(CoreError::InvalidValue {
                column: col.name.clone(),
                expected: "writable column".to_string(),
                detail: "system timestamp columns are read-only".to_string(),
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
            ColType::Url => Ok(validate_and_normalize_url(column_name, raw)?
                .map(Self::Text)
                .unwrap_or(Self::Null)),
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
            ColType::Attachment => {
                if trimmed.is_empty() {
                    Ok(Self::Null)
                } else if trimmed.starts_with('[') {
                    let items: Vec<AttachmentItem> =
                        serde_json::from_str(trimmed).map_err(|e| CoreError::InvalidValue {
                            column: column_name.to_string(),
                            expected: "JSON array of attachment metadata objects".to_string(),
                            detail: format!("invalid attachment JSON: {e}"),
                        })?;
                    validate_attachments(column_name, &items)?;
                    Ok(Self::Attachments(items))
                } else {
                    Err(CoreError::InvalidValue {
                        column: column_name.to_string(),
                        expected: "attachment metadata array".to_string(),
                        detail: "attachments must be uploaded via object storage or provided as valid metadata JSON".to_string(),
                    })
                }
            }
            ColType::Formula => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "writable column".to_string(),
                detail: "formula columns are read-only".to_string(),
            }),
            ColType::CreatedAt | ColType::UpdatedAt => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "writable column".to_string(),
                detail: "system timestamp columns are read-only".to_string(),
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
            (Self::Timestamp(a), Self::Timestamp(b)) => a.cmp(b),
            (Self::MultiSelect(a), Self::MultiSelect(b)) => a.cmp(b),
            (Self::Attachments(a), Self::Attachments(b)) => a.len().cmp(&b.len()).then_with(|| {
                let first_a = a.first().map(|item| item.filename.to_lowercase());
                let first_b = b.first().map(|item| item.filename.to_lowercase());
                first_a.cmp(&first_b)
            }),
            (a, b) => a.display_string().cmp(&b.display_string()),
        }
    }

    /// Returns `true` when the cell value is missing or an evaluation error
    /// (`Null` or `Error`), which always sorts last regardless of direction.
    pub fn is_sort_missing(&self) -> bool {
        matches!(self, Self::Null | Self::Error(_))
    }

    /// Compare two cell values in the given `SortDirection` with strict
    /// `NULLS LAST` semantics: both `Null` and `Error(_)` always sort after
    /// valid values in both `Ascending` and `Descending` order.
    pub fn cmp_for_sort(&self, other: &Self, direction: SortDirection) -> Ordering {
        match direction {
            SortDirection::None => Ordering::Equal,
            SortDirection::Ascending => self.cmp_value(other),
            SortDirection::Descending => match (self.is_sort_missing(), other.is_sort_missing()) {
                (true, true) => self.cmp_value(other),
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.cmp_value(other).reverse(),
            },
        }
    }
}

/// Precomputed per-column comparator for sorting hot paths.
///
/// For `ColType::SingleSelect`, prebuilds a `HashMap<&str, usize>` mapping each
/// defined `SelectOption.value` to its first-occurrence index `0..N`, avoiding
/// O(N·M) linear scans during sorting:
/// - Defined options sort by index `0 -> N-1` (Ascending) or `N-1 -> 0` (Descending).
/// - Legacy/orphan non-missing values not present in `choices` always sort **after**
///   all defined options regardless of direction, ordered stably ascending by
///   `to_lowercase()` then original string.
/// - `Null` and `Error(_)` always sort strictly last (`NULLS LAST`) after orphans.
/// - All other column types (including `MultiSelect`) delegate directly to
///   [`CellValue::cmp_for_sort`].
pub struct ColumnSortKey<'a> {
    single_select_rank: Option<std::collections::HashMap<&'a str, usize>>,
}

impl<'a> ColumnSortKey<'a> {
    pub fn for_column(col: &'a ColumnSchema) -> Self {
        let single_select_rank = if col.col_type == ColType::SingleSelect {
            let mut ranks = std::collections::HashMap::with_capacity(col.options.choices.len());
            for (idx, opt) in col.options.choices.iter().enumerate() {
                ranks.entry(opt.value.as_str()).or_insert(idx);
            }
            Some(ranks)
        } else {
            None
        };
        Self { single_select_rank }
    }

    pub fn compare(&self, a: &CellValue, b: &CellValue, direction: SortDirection) -> Ordering {
        if direction == SortDirection::None {
            return Ordering::Equal;
        }
        let Some(ranks) = &self.single_select_rank else {
            return a.cmp_for_sort(b, direction);
        };
        match (a.is_sort_missing(), b.is_sort_missing()) {
            (true, true) => return a.cmp_value(b),
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            (false, false) => {}
        }
        let rank_of = |v: &CellValue| -> Option<usize> {
            match v {
                CellValue::Text(s) => ranks.get(s.as_str()).copied(),
                _ => None,
            }
        };
        match (rank_of(a), rank_of(b)) {
            (Some(ra), Some(rb)) => match direction {
                SortDirection::Ascending => ra.cmp(&rb),
                SortDirection::Descending => rb.cmp(&ra),
                SortDirection::None => Ordering::Equal,
            },
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => match (a, b) {
                (CellValue::Text(sa), CellValue::Text(sb)) => sa
                    .to_lowercase()
                    .cmp(&sb.to_lowercase())
                    .then_with(|| sa.cmp(sb)),
                _ => {
                    let sa = a.display_string();
                    let sb = b.display_string();
                    sa.to_lowercase()
                        .cmp(&sb.to_lowercase())
                        .then_with(|| sa.cmp(&sb))
                }
            },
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

/// Wire-compatible single-row write response carrying optional non-fatal trigger warnings.
///
/// Serializes identically to [`RowData`] when `trigger_warnings` is empty (`#[serde(flatten)]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RowWriteResult {
    #[serde(flatten)]
    pub row: RowData,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trigger_warnings: Vec<crate::formula::TriggerWarning>,
}

impl RowWriteResult {
    pub fn ok(row: RowData) -> Self {
        Self {
            row,
            trigger_warnings: Vec::new(),
        }
    }

    pub fn with_warnings(
        row: RowData,
        trigger_warnings: Vec<crate::formula::TriggerWarning>,
    ) -> Self {
        Self {
            row,
            trigger_warnings,
        }
    }
}

impl RowData {
    pub fn get(&self, col_name: &str) -> &CellValue {
        self.values.get(col_name).unwrap_or(&CellValue::Null)
    }

    /// Synchronize projected `ColType::CreatedAt` / `ColType::UpdatedAt` cell values in
    /// `self.values` from `self.created_at` and `self.updated_at`.
    pub fn sync_system_timestamps(&mut self, schema: &TableSchema) {
        for col in &schema.columns {
            match col.col_type {
                ColType::CreatedAt => {
                    self.values
                        .insert(col.name.clone(), CellValue::Timestamp(self.created_at));
                }
                ColType::UpdatedAt => {
                    self.values
                        .insert(col.name.clone(), CellValue::Timestamp(self.updated_at));
                }
                _ => {}
            }
        }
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

/// Maximum number of active sort levels supported in a view or query.
pub const MAX_SORT_SPECS: usize = 8;

/// Normalize a list of sort specifications:
/// - drop `SortDirection::None` and empty column names,
/// - deduplicate by `column_name` preserving first occurrence,
/// - cap at [`MAX_SORT_SPECS`].
pub fn normalize_sort_specs(specs: impl IntoIterator<Item = SortSpec>) -> Vec<SortSpec> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for spec in specs {
        if spec.direction == SortDirection::None || spec.column_name.trim().is_empty() {
            continue;
        }
        if seen.insert(spec.column_name.clone()) {
            out.push(spec);
            if out.len() >= MAX_SORT_SPECS {
                break;
            }
        }
    }
    out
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
    /// Multi-column sort rules in priority order (capped at `MAX_SORT_SPECS`).
    /// When written via `set_sorts`, `sort` is kept synchronized with `sorts.first()`
    /// for backward compatibility with legacy clients.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sorts: Vec<SortSpec>,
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
    /// Optional JavaScript filter formula expression evaluated per row via QuickJS
    /// (`row.<col>` + `HELPER_PRELUDE`). Intersected (`AND`) with `filters` and `filter_query`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_formula: Option<String>,
    /// Single-select Group By & subtotal aggregation configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<GroupByConfig>,
    /// Whether this view's presentation/layout configuration is locked against accidental edits.
    #[serde(default)]
    pub locked: bool,
    /// Unknown/parallel top-level view config namespaces preserved across read/write round-trips
    /// so concurrent or future view types never overwrite each other.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ViewConfig {
    /// Resolve the effective multi-column sort list:
    /// prefers non-empty `sorts` (filtering `SortDirection::None` and deduplicating
    /// by column name), falling back to legacy single-column `sort`.
    pub fn effective_sorts(&self) -> Vec<SortSpec> {
        let from_sorts = normalize_sort_specs(self.sorts.iter().cloned());
        if !from_sorts.is_empty() {
            return from_sorts;
        }
        normalize_sort_specs(self.sort.iter().cloned())
    }

    /// Normalize, deduplicate, cap at `MAX_SORT_SPECS`, and write `sorts` while
    /// keeping legacy `sort` synchronized with `sorts.first()`.
    pub fn set_sorts(&mut self, sorts: Vec<SortSpec>) {
        let normalized = normalize_sort_specs(sorts);
        self.sort = normalized.first().cloned();
        self.sorts = normalized;
    }

    /// Resolve the effective logical width for `col`: view override (clamped) -> schema default (clamped) -> 160px.
    pub fn resolved_column_width(&self, col: &ColumnSchema) -> f32 {
        self.column_widths
            .get(&col.name)
            .copied()
            .and_then(clamp_column_width)
            .or_else(|| clamp_column_width(col.width_px))
            .unwrap_or(160.0)
    }

    /// Deep-clone this view configuration for a newly duplicated view, preserving all
    /// presentation/layout settings and unknown `extra` namespaces while resetting
    /// `locked` to `false` so the copy is immediately editable.
    pub fn cloned_for_duplicate(&self) -> Self {
        let mut copy = self.clone();
        copy.locked = false;
        copy
    }

    /// Remove all references to a dropped column from this view configuration.
    /// Returns `true` if any field was modified.
    pub fn prune_dropped_column(&mut self, col_name: &str) -> bool {
        let mut changed = false;

        let prev_sorts = self.sorts.len();
        self.sorts.retain(|s| s.column_name != col_name);
        if self.sorts.len() != prev_sorts {
            self.sort = self.sorts.first().cloned();
            changed = true;
        } else if self
            .sort
            .as_ref()
            .is_some_and(|s| s.column_name == col_name)
        {
            self.sort = None;
            changed = true;
        }

        let prev_hidden = self.hidden_columns.len();
        self.hidden_columns.retain(|n| n != col_name);
        if self.hidden_columns.len() != prev_hidden {
            changed = true;
        }

        let prev_order = self.column_order.len();
        self.column_order.retain(|n| n != col_name);
        if self.column_order.len() != prev_order {
            changed = true;
        }

        if self.column_widths.remove(col_name).is_some() {
            changed = true;
        }

        if let Some(group) = &mut self.filters {
            let prev_rules = group.rules.len();
            group.rules.retain(|r| r.column != col_name);
            if group.rules.len() != prev_rules {
                changed = true;
            }
            if group.rules.is_empty() {
                self.filters = None;
                changed = true;
            }
        }

        if let Some(gb) = &mut self.group_by {
            if gb.column == col_name {
                self.group_by = None;
                changed = true;
            } else if gb.aggregations.remove(col_name).is_some() {
                changed = true;
            }
        }

        if let Some(kb) = &mut self.kanban {
            if kb.group_by_column == col_name {
                kb.group_by_column.clear();
                changed = true;
            }
            let prev_cards = kb.card_columns.len();
            kb.card_columns.retain(|c| c != col_name);
            if kb.card_columns.len() != prev_cards {
                changed = true;
            }
        }

        if let Some(gt) = &mut self.gantt {
            if gt.start_date_col == col_name {
                gt.start_date_col.clear();
                changed = true;
            }
            if gt.end_date_col.as_deref() == Some(col_name) {
                gt.end_date_col = None;
                changed = true;
            }
            if gt.color_by_column.as_deref() == Some(col_name) {
                gt.color_by_column = None;
                changed = true;
            }
        }

        changed
    }
}

/// Generate a unique name for a duplicated view based on `source_name` and a localized
/// `copy_suffix` (e.g. `"Copy"` or `"副本"`), deduplicating case-insensitively against
/// `existing_names` (`"<Name> Copy"`, `"<Name> Copy 2"`, ...).
pub fn duplicate_view_name(
    source_name: &str,
    copy_suffix: &str,
    existing_names: &[String],
) -> String {
    let base_src = source_name.trim();
    let suffix = match copy_suffix.trim() {
        "" => "Copy",
        s => s,
    };
    let base_candidate = if base_src.is_empty() {
        suffix.to_string()
    } else {
        format!("{base_src} {suffix}")
    };
    if !existing_names
        .iter()
        .any(|existing| existing.trim().eq_ignore_ascii_case(&base_candidate))
    {
        return base_candidate;
    }
    for n in 2usize..=9999 {
        let candidate = format!("{base_candidate} {n}");
        if !existing_names
            .iter()
            .any(|existing| existing.trim().eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
    }
    base_candidate
}

impl Default for ViewConfig {
    fn default() -> Self {
        Self {
            filter_query: String::new(),
            sort: None,
            sorts: Vec::new(),
            hidden_columns: Vec::new(),
            column_order: Vec::new(),
            show_row_numbers: true,
            freeze_first_column: true,
            column_widths: BTreeMap::new(),
            kanban: None,
            gantt: None,
            filters: None,
            filter_formula: None,
            group_by: None,
            locked: false,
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

    /// Build a desktop `AuditContext` attributing writes to an optional configured operator name.
    /// Falls back to `"teabloom-app"` when `actor_name` is `None` or blank.
    pub fn desktop_with_actor(actor_name: Option<&str>) -> Self {
        let detail = actor_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|name| format!("{name} (desktop)"))
            .unwrap_or_else(|| "teabloom-app".to_string());
        Self {
            source: ActorSource::Desktop,
            detail: Some(detail),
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

    /// Build an MCP `AuditContext` attributing writes to an optional configured operator name.
    /// Falls back to `"teabloom-mcp"` when `actor_name` is `None` or blank.
    pub fn mcp_with_actor(actor_name: Option<&str>) -> Self {
        let detail = actor_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|name| format!("{name} (mcp)"))
            .unwrap_or_else(|| "teabloom-mcp".to_string());
        Self {
            source: ActorSource::Mcp,
            detail: Some(detail),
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trigger_warnings: Vec<crate::formula::TriggerWarning>,
}

#[derive(Debug, Clone, Default)]
pub struct QueryRowsOptions {
    pub filters: Option<serde_json::Map<String, serde_json::Value>>,
    pub sort: Option<SortSpec>,
    pub sorts: Option<Vec<SortSpec>>,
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

/// Pure structural validation of a `batch_write_rows` operation list (size bounds, `client_ref`
/// uniqueness & ordering, and mutually exclusive ID/ref selectors).
pub fn validate_batch_ops_structure(ops: &[BatchRowOp]) -> Result<()> {
    if ops.is_empty() {
        return Err(CoreError::InvalidValue {
            column: "ops".to_string(),
            expected: format!("1..={MAX_BATCH_ROW_OPS} operations"),
            detail: "batch ops cannot be empty".to_string(),
        });
    }
    if ops.len() > MAX_BATCH_ROW_OPS {
        return Err(CoreError::InvalidValue {
            column: "ops".to_string(),
            expected: format!("at most {MAX_BATCH_ROW_OPS} operations"),
            detail: format!("received {} operations", ops.len()),
        });
    }

    let mut seen_refs = std::collections::HashSet::new();
    for (idx, op) in ops.iter().enumerate() {
        match op {
            BatchRowOp::Create {
                client_ref,
                parent_id,
                parent_ref,
                ..
            } => {
                if parent_id.is_some() && parent_ref.is_some() {
                    return Err(CoreError::ConstraintViolation(format!(
                        "batch op #{idx}: cannot specify both `parent_id` and `parent_ref`"
                    )));
                }
                if let Some(pref) = parent_ref {
                    let trimmed = pref.trim();
                    if trimmed.is_empty() || !seen_refs.contains(trimmed) {
                        return Err(CoreError::ConstraintViolation(format!(
                            "batch op #{idx}: `parent_ref` `{pref}` must reference an earlier `create` op's `client_ref`"
                        )));
                    }
                }
                if let Some(cref) = client_ref {
                    let trimmed = cref.trim();
                    if trimmed.is_empty() {
                        return Err(CoreError::InvalidValue {
                            column: "client_ref".to_string(),
                            expected: "non-empty string".to_string(),
                            detail: format!("batch op #{idx}: client_ref cannot be empty"),
                        });
                    }
                    if !seen_refs.insert(trimmed.to_string()) {
                        return Err(CoreError::ConstraintViolation(format!(
                            "batch op #{idx}: duplicate `client_ref` `{trimmed}`"
                        )));
                    }
                }
            }
            BatchRowOp::Update { id, client_ref, .. }
            | BatchRowOp::AdjustNumeric { id, client_ref, .. } => {
                validate_target_selector(idx, *id, client_ref.as_deref(), &seen_refs)?;
            }
            BatchRowOp::MoveNode {
                id,
                client_ref,
                new_parent_id,
                new_parent_ref,
                ..
            } => {
                validate_target_selector(idx, *id, client_ref.as_deref(), &seen_refs)?;
                if new_parent_id.is_some() && new_parent_ref.is_some() {
                    return Err(CoreError::ConstraintViolation(format!(
                        "batch op #{idx}: cannot specify both `new_parent_id` and `new_parent_ref`"
                    )));
                }
                if let Some(pref) = new_parent_ref {
                    let trimmed = pref.trim();
                    if trimmed.is_empty() || !seen_refs.contains(trimmed) {
                        return Err(CoreError::ConstraintViolation(format!(
                            "batch op #{idx}: `new_parent_ref` `{pref}` must reference an earlier `create` op's `client_ref`"
                        )));
                    }
                }
            }
            BatchRowOp::Delete { .. } => {}
        }
    }

    Ok(())
}

fn validate_target_selector(
    idx: usize,
    id: Option<RowId>,
    client_ref: Option<&str>,
    seen_refs: &std::collections::HashSet<String>,
) -> Result<()> {
    match (id, client_ref) {
        (Some(_), Some(_)) => Err(CoreError::ConstraintViolation(format!(
            "batch op #{idx}: cannot specify both `id` and `client_ref`"
        ))),
        (None, None) => Err(CoreError::ConstraintViolation(format!(
            "batch op #{idx}: must specify either `id` or `client_ref`"
        ))),
        (None, Some(cref)) => {
            let trimmed = cref.trim();
            if trimmed.is_empty() || !seen_refs.contains(trimmed) {
                return Err(CoreError::ConstraintViolation(format!(
                    "batch op #{idx}: `client_ref` `{cref}` must reference an earlier `create` op"
                )));
            }
            Ok(())
        }
        (Some(_), None) => Ok(()),
    }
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

    #[test]
    fn view_config_prune_dropped_column_clears_all_dangling_references() {
        let mut cfg = ViewConfig {
            filter_query: "keep".to_string(),
            sort: Some(SortSpec {
                column_name: "status".to_string(),
                direction: SortDirection::Ascending,
            }),
            hidden_columns: vec!["status".to_string(), "notes".to_string()],
            column_order: vec!["title".to_string(), "status".to_string()],
            column_widths: BTreeMap::from([
                ("status".to_string(), 140.0),
                ("title".to_string(), 240.0),
            ]),
            filters: Some(FilterGroup {
                combinator: FilterCombinator::And,
                rules: vec![FilterRule {
                    column: "status".to_string(),
                    op: FilterOp::Eq,
                    value: Some(serde_json::json!("Done")),
                    value_end: None,
                }],
            }),
            group_by: Some(GroupByConfig {
                column: "status".to_string(),
                aggregations: BTreeMap::from([("hours".to_string(), GroupAggOp::Sum)]),
            }),
            kanban: Some(KanbanViewConfig {
                group_by_column: "status".to_string(),
                card_columns: vec!["status".to_string(), "hours".to_string()],
                hide_empty_lanes: false,
            }),
            gantt: Some(GanttViewConfig {
                start_date_col: "due_date".to_string(),
                end_date_col: Some("end_date".to_string()),
                color_by_column: Some("status".to_string()),
                scale: GanttScale::Week,
            }),
            ..Default::default()
        };

        assert!(cfg.prune_dropped_column("status"));
        assert!(cfg.sort.is_none());
        assert_eq!(cfg.hidden_columns, vec!["notes".to_string()]);
        assert_eq!(cfg.column_order, vec!["title".to_string()]);
        assert!(!cfg.column_widths.contains_key("status"));
        assert_eq!(cfg.column_widths.get("title"), Some(&240.0));
        assert!(cfg.filters.is_none());
        assert!(cfg.group_by.is_none());
        let kb = cfg.kanban.as_ref().unwrap();
        assert!(kb.group_by_column.is_empty());
        assert_eq!(kb.card_columns, vec!["hours".to_string()]);
        let gt = cfg.gantt.as_ref().unwrap();
        assert_eq!(gt.start_date_col, "due_date");
        assert_eq!(gt.end_date_col.as_deref(), Some("end_date"));
        assert!(gt.color_by_column.is_none());

        // Pruning a Gantt start/end date column clears start_date_col / end_date_col.
        assert!(cfg.prune_dropped_column("due_date"));
        assert!(cfg.gantt.as_ref().unwrap().start_date_col.is_empty());
        assert!(cfg.prune_dropped_column("end_date"));
        assert!(cfg.gantt.as_ref().unwrap().end_date_col.is_none());

        // Pruning an unreferenced column is a no-op returning false.
        assert!(!cfg.prune_dropped_column("nonexistent"));
    }

    #[test]
    fn view_config_multi_sort_compat_dedup_cap_and_prune() {
        // 1. Legacy JSON with only `sort` + unknown `extra` key deserializes cleanly.
        let legacy_json = r#"{
            "sort": {"column_name": "due_date", "direction": "Ascending"},
            "future_plugin_ns": {"flag": true}
        }"#;
        let legacy: ViewConfig = serde_json::from_str(legacy_json).expect("deserialize legacy");
        assert!(legacy.sorts.is_empty());
        assert_eq!(
            legacy.effective_sorts(),
            vec![SortSpec {
                column_name: "due_date".into(),
                direction: SortDirection::Ascending,
            }]
        );
        assert!(legacy.extra.contains_key("future_plugin_ns"));

        // 2. `sorts` takes precedence over `sort`, filtering `None` and deduping by column name.
        let mut cfg = legacy.clone();
        cfg.sorts = vec![
            SortSpec {
                column_name: "ignored".into(),
                direction: SortDirection::None,
            },
            SortSpec {
                column_name: "status".into(),
                direction: SortDirection::Ascending,
            },
            SortSpec {
                column_name: "status".into(),
                direction: SortDirection::Descending,
            },
            SortSpec {
                column_name: "priority".into(),
                direction: SortDirection::Descending,
            },
        ];
        assert_eq!(
            cfg.effective_sorts(),
            vec![
                SortSpec {
                    column_name: "status".into(),
                    direction: SortDirection::Ascending,
                },
                SortSpec {
                    column_name: "priority".into(),
                    direction: SortDirection::Descending,
                },
            ]
        );

        // 3. `set_sorts` caps at MAX_SORT_SPECS (8), dedups, and dual-writes `sort = sorts.first()`.
        let many: Vec<SortSpec> = (0..12)
            .map(|i| SortSpec {
                column_name: format!("col_{i}"),
                direction: if i % 2 == 0 {
                    SortDirection::Ascending
                } else {
                    SortDirection::Descending
                },
            })
            .collect();
        cfg.set_sorts(many);
        assert_eq!(cfg.sorts.len(), MAX_SORT_SPECS);
        assert_eq!(cfg.sort.as_ref(), cfg.sorts.first());

        // Round-trip preserves `sorts`, `sort`, and `extra`.
        let serialized = serde_json::to_string(&cfg).expect("serialize");
        let round_trip: ViewConfig = serde_json::from_str(&serialized).expect("round-trip");
        assert_eq!(round_trip.sorts.len(), MAX_SORT_SPECS);
        assert_eq!(round_trip.sort.as_ref(), round_trip.sorts.first());
        assert!(round_trip.extra.contains_key("future_plugin_ns"));

        // 4. `prune_dropped_column` removes from `sorts` and re-syncs `sort` to new first element.
        assert!(cfg.prune_dropped_column("col_0"));
        assert_eq!(cfg.sorts.len(), MAX_SORT_SPECS - 1);
        assert_eq!(
            cfg.sort.as_ref().map(|s| s.column_name.as_str()),
            Some("col_1")
        );

        // Clearing via `set_sorts(vec![])` clears both `sorts` and `sort`, and omits `sorts` in JSON.
        cfg.set_sorts(Vec::new());
        assert!(cfg.sorts.is_empty());
        assert!(cfg.sort.is_none());
        let empty_json = serde_json::to_value(&cfg).expect("to_value");
        assert!(empty_json.get("sorts").is_none());
        assert!(empty_json.get("sort").is_none());
    }

    #[test]
    fn view_config_locked_backward_compat_roundtrip_and_prune() {
        // Legacy JSON without `locked` defaults to `false` and preserves `extra`.
        let legacy: ViewConfig = serde_json::from_str(
            r#"{
                "filter_query": "urgent",
                "hidden_columns": ["notes"],
                "future_ns": { "flag": 1 }
            }"#,
        )
        .expect("parse legacy view config");
        assert!(!legacy.locked);
        assert_eq!(legacy.filter_query, "urgent");
        assert!(legacy.extra.contains_key("future_ns"));

        // Round-trip with `locked: true` preserves `locked` and `extra`.
        let mut locked_cfg = legacy;
        locked_cfg.locked = true;
        locked_cfg.set_sorts(vec![SortSpec {
            column_name: "notes".into(),
            direction: SortDirection::Ascending,
        }]);
        let serialized = serde_json::to_value(&locked_cfg).expect("serialize");
        assert_eq!(serialized.get("locked"), Some(&serde_json::Value::Bool(true)));
        let restored: ViewConfig = serde_json::from_value(serialized).expect("deserialize");
        assert!(restored.locked);
        assert!(restored.extra.contains_key("future_ns"));

        // `prune_dropped_column` still cleans dropped column references on locked views
        // and preserves `locked == true`.
        let mut pruned = restored;
        assert!(pruned.prune_dropped_column("notes"));
        assert!(pruned.locked);
        assert!(pruned.hidden_columns.is_empty());
        assert!(pruned.sorts.is_empty());
    }

    #[test]
    fn view_config_cloned_for_duplicate_preserves_all_fields_and_resets_locked() {
        let mut column_widths = BTreeMap::new();
        column_widths.insert("title".to_string(), 240.0);
        column_widths.insert("status".to_string(), 140.0);

        let mut aggregations = BTreeMap::new();
        aggregations.insert("hours".to_string(), GroupAggOp::Sum);

        let mut extra = BTreeMap::new();
        extra.insert(
            "future_plugin".to_string(),
            serde_json::json!({ "enabled": true, "density": "compact" }),
        );

        let mut source = ViewConfig {
            filter_query: "sprint".into(),
            sort: None,
            sorts: Vec::new(),
            hidden_columns: vec!["notes".into(), "secret".into()],
            column_order: vec!["title".into(), "status".into(), "hours".into()],
            show_row_numbers: false,
            freeze_first_column: false,
            column_widths,
            kanban: Some(KanbanViewConfig {
                group_by_column: "status".into(),
                card_columns: vec!["hours".into()],
                hide_empty_lanes: true,
            }),
            gantt: Some(GanttViewConfig {
                start_date_col: "start_date".into(),
                end_date_col: Some("due_date".into()),
                color_by_column: Some("status".into()),
                scale: GanttScale::Month,
            }),
            filters: Some(FilterGroup {
                combinator: FilterCombinator::Or,
                rules: vec![FilterRule {
                    column: "status".into(),
                    op: FilterOp::Eq,
                    value: Some(serde_json::json!("In Progress")),
                    value_end: None,
                }],
            }),
            filter_formula: Some("isSame(row.start_date, today(), 'month')".into()),
            group_by: Some(GroupByConfig {
                column: "status".into(),
                aggregations,
            }),
            locked: true,
            extra,
        };
        source.set_sorts(vec![
            SortSpec {
                column_name: "status".into(),
                direction: SortDirection::Ascending,
            },
            SortSpec {
                column_name: "hours".into(),
                direction: SortDirection::Descending,
            },
        ]);

        let copy = source.cloned_for_duplicate();

        // Source remains locked and untouched.
        assert!(source.locked);
        // Copy is unlocked by default, while every other field is identical.
        assert!(!copy.locked);
        assert_eq!(copy.filter_query, source.filter_query);
        assert_eq!(copy.sort, source.sort);
        assert_eq!(copy.sorts, source.sorts);
        assert_eq!(copy.hidden_columns, source.hidden_columns);
        assert_eq!(copy.column_order, source.column_order);
        assert_eq!(copy.show_row_numbers, source.show_row_numbers);
        assert_eq!(copy.freeze_first_column, source.freeze_first_column);
        assert_eq!(copy.column_widths, source.column_widths);
        assert_eq!(copy.kanban, source.kanban);
        assert_eq!(copy.gantt, source.gantt);
        assert_eq!(copy.filters, source.filters);
        assert_eq!(copy.filter_formula, source.filter_formula);
        assert_eq!(copy.group_by, source.group_by);
        assert_eq!(copy.extra, source.extra);
    }

    #[test]
    fn view_config_filter_formula_serde_backward_compatible() {
        // Legacy JSON without `filter_formula` deserializes cleanly to `None`.
        let legacy_json = r#"{"filter_query":"abc","hidden_columns":["notes"]}"#;
        let parsed: ViewConfig = serde_json::from_str(legacy_json).expect("legacy ViewConfig");
        assert_eq!(parsed.filter_query, "abc");
        assert_eq!(parsed.filter_formula, None);

        // Serializing `filter_formula: None` omits the field completely.
        let serialized_none = serde_json::to_value(&parsed).unwrap();
        assert!(serialized_none.get("filter_formula").is_none());

        // Round-tripping `Some(expr)` preserves exact value.
        let mut with_formula = parsed;
        with_formula.filter_formula = Some("isSame(row.start_date, today(), 'month')".into());
        let json_str = serde_json::to_string(&with_formula).unwrap();
        let roundtrip: ViewConfig = serde_json::from_str(&json_str).unwrap();
        assert_eq!(
            roundtrip.filter_formula.as_deref(),
            Some("isSame(row.start_date, today(), 'month')")
        );
    }

    #[test]
    fn duplicate_view_name_deduplicates_in_en_and_zh_case_insensitively() {
        let existing_en = vec!["Sprint".to_string(), "Kanban".to_string()];
        assert_eq!(
            duplicate_view_name("Sprint", "Copy", &existing_en),
            "Sprint Copy"
        );

        let existing_en_dup = vec![
            "Sprint".to_string(),
            "sprint copy".to_string(),
            "Sprint Copy 2".to_string(),
        ];
        assert_eq!(
            duplicate_view_name("  Sprint  ", "Copy", &existing_en_dup),
            "Sprint Copy 3"
        );

        let existing_zh = vec!["默认视图".to_string()];
        assert_eq!(
            duplicate_view_name("默认视图", "副本", &existing_zh),
            "默认视图 副本"
        );

        let existing_zh_dup = vec!["默认视图".to_string(), "默认视图 副本".to_string()];
        assert_eq!(
            duplicate_view_name("默认视图", "副本", &existing_zh_dup),
            "默认视图 副本 2"
        );

        assert_eq!(duplicate_view_name("   ", "Copy", &[]), "Copy");
        assert_eq!(
            duplicate_view_name("", "副本", &["副本".to_string()]),
            "副本 2"
        );
    }
}
