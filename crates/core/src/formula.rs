use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
#[cfg(feature = "native")]
use std::sync::Arc;
#[cfg(feature = "native")]
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
#[cfg(feature = "native")]
use std::sync::mpsc::{self, SyncSender};
#[cfg(feature = "native")]
use std::thread;
#[cfg(feature = "native")]
use std::time::{Duration, Instant};

use chrono::NaiveDate;
#[cfg(feature = "native")]
use rquickjs::{CatchResultExt, CaughtError, Context as JsContext, Ctx, Function, Object, Runtime, Value as JsValue};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
#[cfg(feature = "native")]
use crate::model::{FormulaError, RowData, validate_and_normalize_url};
use crate::model::{
    CellValue, ColId, ColType, ColumnOptions, ColumnSchema, MAX_DEFAULT_FORMULA_LEN,
    MAX_TRIGGER_FORMULA_LEN, RowId, TableSchema, supports_default_formula,
    supports_trigger_formula,
};
use crate::tree::TableSnapshot;

pub const DEFAULT_CELL_TIMEOUT_MS: u64 = 50;
pub const DEFAULT_BATCH_TIMEOUT_MS: u64 = 2_000;
pub const QUICKJS_STACK_LIMIT_BYTES: usize = 256 * 1024;
pub const QUICKJS_MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_DESCENDANT_DEPTH: usize = 64;
pub const MAX_DESCENDANTS_PER_ROW: usize = 10_000;
pub const MAX_TRIGGER_EVALS_PER_WRITE: usize = 32;
pub const MAX_FILTER_FORMULA_LEN: usize = 4096;

fn is_false_flag(b: &bool) -> bool {
    !*b
}

/// First runtime error sample captured while evaluating a view/table `filter_formula`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterFormulaErrorSample {
    pub row_id: RowId,
    pub message: String,
}

/// Authoritative evaluation result of a view/table `filter_formula` across all rows.
///
/// User formula errors (syntax errors or all-row runtime errors) are reported via structured
/// fields (`syntax_error`, `all_rows_errored`, `error_count`, `first_error`) rather than
/// failing the RPC / HTTP transport so clients never misdiagnose a bad formula as a server
/// outage and never blank the table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvaluateFilterFormulaResult {
    /// Row IDs whose filter formula evaluated to JS truthy.
    /// Empty when `is_formula_error()` is true (callers MUST NOT clear the table).
    pub matched_row_ids: Vec<RowId>,
    /// Total number of rows in the table at evaluation time.
    pub total_rows: usize,
    /// Non-empty when QuickJS failed to compile the formula (syntax error or invalid length).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syntax_error: Option<String>,
    /// True when `total_rows > 0 && error_count == total_rows` (e.g. misspelled column name or
    /// universal runtime failure). Treated as a formula error: callers MUST NOT blank the table.
    #[serde(default, skip_serializing_if = "is_false_flag")]
    pub all_rows_errored: bool,
    /// Number of rows where formula execution threw a runtime exception or timed out.
    #[serde(default)]
    pub error_count: usize,
    /// First runtime error sample (`row_id` + message) when `error_count > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_error: Option<FilterFormulaErrorSample>,
}

impl EvaluateFilterFormulaResult {
    /// True when the formula itself failed (syntax error or every row errored).
    pub fn is_formula_error(&self) -> bool {
        self.syntax_error.is_some() || self.all_rows_errored
    }

    /// Primary human-readable error message when `is_formula_error()` is true.
    pub fn error_message(&self) -> Option<String> {
        if let Some(ref err) = self.syntax_error {
            return Some(err.clone());
        }
        if self.all_rows_errored {
            if let Some(ref sample) = self.first_error {
                return Some(sample.message.clone());
            }
            return Some("Filter formula failed on all rows".to_string());
        }
        None
    }

    /// Convert matched row IDs into a `HashSet<RowId>` ready for
    /// [`TableSnapshot::set_formula_matched_row_ids`], or `None` if `is_formula_error()` is true.
    pub fn matched_set(&self) -> Option<HashSet<RowId>> {
        if self.is_formula_error() {
            None
        } else {
            Some(self.matched_row_ids.iter().copied().collect())
        }
    }
}

/// Category of a non-fatal trigger formula degradation warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerWarningKind {
    PlanBuildFailed,
    EvalFailed,
    EvalLimitExceeded,
}

/// Structured warning emitted when trigger formula execution degrades safely instead of failing
/// the user's primary write. Returned in REST/MCP write responses and persisted to the row audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerWarning {
    pub kind: TriggerWarningKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub row_id: Option<RowId>,
    pub message: String,
}

/// Unknown `row.<col>` or `old.<col>` reference found in a `trigger_formula`, with an optional
/// case- or separator-insensitive suggestion against the table's physical column name set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerColumnRefIssue {
    /// Identifier root: `"row"` or `"old"`.
    pub root: String,
    /// Property name written in the formula (e.g. `"Status"` or `"finishDate"`).
    pub referenced: String,
    /// Closest matching physical column name on the table, if found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

/// Category for built-in QuickJS formula helper cheat-sheet entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormulaHelperCategory {
    Date,
    Text,
    Math,
}

/// Single entry in the canonical QuickJS trigger/default formula helper catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormulaHelperSpec {
    pub category: FormulaHelperCategory,
    pub signature: &'static str,
    pub snippet: &'static str,
    pub desc_en: &'static str,
    pub desc_zh: &'static str,
}

/// Canonical QuickJS helper catalog available inside `trigger_formula` (in sync with `HELPER_PRELUDE`).
pub const TRIGGER_FORMULA_HELPERS: &[FormulaHelperSpec] = &[
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "today()",
        snippet: "today()",
        desc_en: "Local date YYYY-MM-DD",
        desc_zh: "本地日期 YYYY-MM-DD",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "now()",
        snippet: "now()",
        desc_en: "Local timestamp (RFC3339)",
        desc_zh: "本地时间戳",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "addDays(d, n)",
        snippet: "addDays(today(), 7)",
        desc_en: "Offset date by n days",
        desc_zh: "日期加减 n 天",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "dateAdd(d, n, u)",
        snippet: "dateAdd(today(), 1, 'month')",
        desc_en: "Add day/week/month/year",
        desc_zh: "按日/周/月/年增减",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "daysBetween(a, b)",
        snippet: "daysBetween(row.start, row.end)",
        desc_en: "Days from a to b",
        desc_zh: "两日期间隔天数",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "formatDate(d, fmt)",
        snippet: "formatDate(today(), 'YYYY-MM-DD')",
        desc_en: "Format date string",
        desc_zh: "格式化日期",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "startOfMonth(d)",
        snippet: "startOfMonth()",
        desc_en: "First day of month",
        desc_zh: "当月第一天",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "endOfMonth(d)",
        snippet: "endOfMonth()",
        desc_en: "Last day of month",
        desc_zh: "当月最后一天",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "startOfWeek(d)",
        snippet: "startOfWeek()",
        desc_en: "Monday of week",
        desc_zh: "本周周一",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "weekday(d)",
        snippet: "weekday()",
        desc_en: "ISO weekday 1..7",
        desc_zh: "星期几 (1-7)",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Date,
        signature: "isSame(a, b, unit)",
        snippet: "isSame(row.start_date, today(), 'month')",
        desc_en: "Same day/week/month/year",
        desc_zh: "判断是否同日/周/月/年",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Text,
        signature: "concat(a, b, ...)",
        snippet: "concat('', '')",
        desc_en: "Join values as text",
        desc_zh: "拼接文本",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Text,
        signature: "trim(s)",
        snippet: "trim()",
        desc_en: "Strip leading/trailing spaces",
        desc_zh: "去除首尾空格",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Text,
        signature: "upper(s)",
        snippet: "upper()",
        desc_en: "Convert to UPPERCASE",
        desc_zh: "转大写",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Text,
        signature: "lower(s)",
        snippet: "lower()",
        desc_en: "Convert to lowercase",
        desc_zh: "转小写",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Math,
        signature: "round(n, d)",
        snippet: "round(0, 2)",
        desc_en: "Round to d decimals",
        desc_zh: "四舍五入",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Math,
        signature: "floor(n) / ceil(n)",
        snippet: "floor(0)",
        desc_en: "Floor / ceiling integer",
        desc_zh: "向下 / 向上取整",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Math,
        signature: "abs(n)",
        snippet: "abs(0)",
        desc_en: "Absolute value",
        desc_zh: "绝对值",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Math,
        signature: "clamp(v, lo, hi)",
        snippet: "clamp(0, 0, 100)",
        desc_en: "Clamp number to [lo, hi]",
        desc_zh: "限制在 [lo, hi]",
    },
    FormulaHelperSpec {
        category: FormulaHelperCategory::Math,
        signature: "min(a, b) / max(a, b)",
        snippet: "max(0, 0)",
        desc_en: "Min / max of values",
        desc_zh: "最小值 / 最大值",
    },
];

/// Return the ordered list of physical (non-virtual) column names on `schema` that are
/// addressable via `row.<name>` and `old.<name>` inside a `trigger_formula`.
pub fn trigger_addressable_column_names(schema: &TableSchema) -> Vec<String> {
    schema
        .columns
        .iter()
        .filter(|c| !c.is_virtual())
        .map(|c| c.name.clone())
        .collect()
}

fn normalize_col_key(raw: &str) -> String {
    raw.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// Inspect `expr` for `row.<prop>` and `old.<prop>` accesses that do not match any physical
/// column in `known_physical_columns`, suggesting case-insensitive (and separator-insensitive)
/// corrections such as `row.Status` -> `row.status` or `row.finishDate` -> `row.finish_date`.
pub fn diagnose_trigger_column_refs(
    expr: &str,
    known_physical_columns: &[String],
) -> Vec<TriggerColumnRefIssue> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let known_exact: HashSet<&str> = known_physical_columns.iter().map(String::as_str).collect();
    let tokens = tokenize_js(trimmed);
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut issues = Vec::new();

    for (i, tok) in tokens.iter().enumerate() {
        let JsToken::Ident(root) = tok else {
            continue;
        };
        if root != "row" && root != "old" {
            continue;
        }
        // Ignore chained property accesses like `foo.row.bar`
        if i > 0 && tokens[i - 1] == JsToken::Dot {
            continue;
        }
        let Some(prop) = extract_member_after(&tokens, i) else {
            continue;
        };
        if known_exact.contains(prop.as_str()) {
            continue;
        }
        if !seen.insert((root.clone(), prop.clone())) {
            continue;
        }
        // 1. Exact case-insensitive match (e.g. `Status` -> `status`)
        let mut suggestion = known_physical_columns
            .iter()
            .find(|c| c.eq_ignore_ascii_case(&prop))
            .cloned();
        // 2. Separator-insensitive fallback (e.g. `finishDate` -> `finish_date`)
        if suggestion.is_none() {
            let prop_norm = normalize_col_key(&prop);
            if !prop_norm.is_empty() {
                suggestion = known_physical_columns
                    .iter()
                    .find(|c| normalize_col_key(c) == prop_norm)
                    .cloned();
            }
        }
        issues.push(TriggerColumnRefIssue {
            root: root.clone(),
            referenced: prop,
            suggestion,
        });
    }

    issues
}

/// Convenience wrapper running [`diagnose_trigger_column_refs`] against `schema`'s physical columns
/// exposed by [`trigger_addressable_column_names`].
pub fn diagnose_trigger_column_refs_for_schema(
    expr: &str,
    schema: &TableSchema,
) -> Vec<TriggerColumnRefIssue> {
    let cols = trigger_addressable_column_names(schema);
    diagnose_trigger_column_refs(expr, &cols)
}

/// Outcome of evaluating a single column `trigger_formula`.
///
/// - [`TriggerEvalOutcome::Keep`]: JavaScript returned `undefined` (including statement-form
///   formulas that fall through without returning). The column preserves its existing value.
/// - [`TriggerEvalOutcome::Set`]: JavaScript returned `null` (`CellValue::Null`, clearing the
///   column) or a coerced value to write.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum TriggerEvalOutcome {
    Keep,
    Set(CellValue),
}

/// Explicit per-evaluation clock injected into QuickJS formula jobs so `today()` and `now()`
/// never read ambient `new Date()` or leak global state across jobs on the shared worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormulaClock {
    /// Local calendar date returned by `today()` as `"YYYY-MM-DD"`.
    pub local_date: NaiveDate,
    /// RFC 3339 timestamp string returned by `now()`.
    pub local_datetime: String,
}

impl FormulaClock {
    /// Capture current local calendar date & RFC 3339 timestamp (`chrono::Local::now()` on native,
    /// `js_sys::Date` local components on `wasm32`).
    pub fn now() -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            let local = chrono::Local::now();
            Self {
                local_date: local.date_naive(),
                local_datetime: local.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let d = js_sys::Date::new_0();
            let year = d.get_full_year() as i32;
            let month = d.get_month() + 1;
            let day = d.get_date();
            let date = NaiveDate::from_ymd_opt(year, month, day)
                .unwrap_or_else(|| NaiveDate::from_ymd_opt(1970, 1, 1).expect("unix epoch"));
            let iso = d.to_iso_string().as_string().unwrap_or_else(|| {
                format!("{}T00:00:00Z", date.format("%Y-%m-%d"))
            });
            Self {
                local_date: date,
                local_datetime: iso,
            }
        }
    }

    /// Construct a deterministic clock anchored to a specific local calendar date.
    pub fn from_local_date(local_date: NaiveDate) -> Self {
        Self {
            local_date,
            local_datetime: format!("{}T00:00:00Z", local_date.format("%Y-%m-%d")),
        }
    }

    /// Construct a deterministic clock with both explicit local date and RFC 3339 timestamp.
    pub fn from_parts(local_date: NaiveDate, local_datetime: impl Into<String>) -> Self {
        Self {
            local_date,
            local_datetime: local_datetime.into(),
        }
    }

    pub fn today(&self) -> NaiveDate {
        self.local_date
    }

    pub fn local_date_string(&self) -> String {
        self.local_date.format("%Y-%m-%d").to_string()
    }

    /// Strictly parse a client-supplied `"YYYY-MM-DD"` local date string.
    pub fn parse_local_date(raw: &str) -> Result<NaiveDate> {
        let trimmed = raw.trim();
        if trimmed.len() != 10 {
            return Err(CoreError::InvalidValue {
                column: "local_date".to_string(),
                expected: "YYYY-MM-DD".to_string(),
                detail: format!("invalid local_date `{raw}`, expected strict YYYY-MM-DD"),
            });
        }
        NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").map_err(|_| CoreError::InvalidValue {
            column: "local_date".to_string(),
            expected: "YYYY-MM-DD".to_string(),
            detail: format!("invalid local_date `{raw}`, expected valid calendar date YYYY-MM-DD"),
        })
    }

    /// Build a clock from an optional client-supplied `"YYYY-MM-DD"` local date string, falling
    /// back to the server/host local clock when `None`.
    pub fn from_optional_local_date(local_date: Option<&str>) -> Result<Self> {
        match local_date.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let date = Self::parse_local_date(raw)?;
                let mut clock = Self::now();
                clock.local_date = date;
                Ok(clock)
            }
            None => Ok(Self::now()),
        }
    }
}

/// Pure synchronous structural validation for `ColumnOptions.default_formula` (no QuickJS runtime).
///
/// Checks supported `ColType`, non-empty expression, max byte length, and rejects row-context
/// identifiers (`row`, `children`, `parent`, `descendants`, `ref`) that do not exist at row
/// creation time.
pub fn validate_default_formula_static(
    column_name: &str,
    col_type: ColType,
    expr: &str,
) -> Result<()> {
    if !supports_default_formula(col_type) {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "column type supporting default_formula".to_string(),
            detail: format!(
                "`default_formula` is not supported on `{}` column `{column_name}`",
                col_type.as_str()
            ),
        });
    }
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "non-empty default formula".to_string(),
            detail: "default formula cannot be empty".to_string(),
        });
    }
    if trimmed.len() > MAX_DEFAULT_FORMULA_LEN {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: format!("formula length <= {MAX_DEFAULT_FORMULA_LEN} bytes"),
            detail: format!("default formula is too long ({} bytes)", trimmed.len()),
        });
    }
    let tokens = tokenize_js(trimmed);
    for (idx, tok) in tokens.iter().enumerate() {
        if let JsToken::Ident(ident) = tok
            && matches!(
                ident.as_str(),
                "row" | "children" | "parent" | "descendants" | "ref"
            )
        {
            let preceded_by_dot = idx > 0 && tokens[idx - 1] == JsToken::Dot;
            if !preceded_by_dot {
                return Err(CoreError::InvalidValue {
                    column: column_name.to_string(),
                    expected: "row-context-free default formula".to_string(),
                    detail: format!(
                        "`default_formula` cannot reference `{ident}` (no row context at row creation)"
                    ),
                });
            }
        }
    }
    Ok(())
}

/// Pure synchronous structural validation for `ColumnOptions.trigger_formula` (no QuickJS runtime).
///
/// Checks supported editable physical `ColType`, non-empty expression, max byte length,
/// rejects watching self in `trigger_watch_columns`, and rejects tree/ref helpers
/// (`children`, `parent`, `descendants`, `ref`) that do not exist in trigger context.
pub fn validate_trigger_formula_static(
    column_name: &str,
    col_type: ColType,
    expr: &str,
    watch_columns: &[String],
) -> Result<()> {
    if !supports_trigger_formula(col_type) {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "editable physical column type supporting trigger_formula".to_string(),
            detail: format!(
                "`trigger_formula` is not supported on `{}` column `{column_name}`",
                col_type.as_str()
            ),
        });
    }
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "non-empty trigger formula".to_string(),
            detail: "trigger formula cannot be empty".to_string(),
        });
    }
    if trimmed.len() > MAX_TRIGGER_FORMULA_LEN {
        return Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: format!("formula length <= {MAX_TRIGGER_FORMULA_LEN} bytes"),
            detail: format!("trigger formula is too long ({} bytes)", trimmed.len()),
        });
    }
    for watched in watch_columns {
        if watched == column_name {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "trigger_watch_columns without self-reference".to_string(),
                detail: format!(
                    "column `{column_name}` cannot watch itself in `trigger_watch_columns`"
                ),
            });
        }
    }
    let tokens = tokenize_js(trimmed);
    for (idx, tok) in tokens.iter().enumerate() {
        if let JsToken::Ident(ident) = tok
            && matches!(
                ident.as_str(),
                "children" | "parent" | "descendants" | "ref"
            )
        {
            let preceded_by_dot = idx > 0 && tokens[idx - 1] == JsToken::Dot;
            if !preceded_by_dot {
                return Err(CoreError::InvalidValue {
                    column: column_name.to_string(),
                    expected: "single-row physical trigger formula".to_string(),
                    detail: format!(
                        "`trigger_formula` cannot reference `{ident}` (only `row`, `old`, `value` and date/math helpers are available)"
                    ),
                });
            }
        }
    }
    Ok(())
}

#[cfg(feature = "native")]
const HELPER_PRELUDE: &str = r#"
function sum(arr) {
    if (!Array.isArray(arr)) return 0;
    let total = 0;
    for (let i = 0; i < arr.length; i++) {
        const v = arr[i];
        if (typeof v === "number" && Number.isFinite(v)) total += v;
    }
    return total;
}

function count(arr) {
    if (!Array.isArray(arr)) return 0;
    let n = 0;
    for (let i = 0; i < arr.length; i++) {
        if (arr[i] !== null && arr[i] !== undefined) n++;
    }
    return n;
}

function avg(arr) {
    if (!Array.isArray(arr)) return 0;
    let total = 0;
    let n = 0;
    for (let i = 0; i < arr.length; i++) {
        const v = arr[i];
        if (typeof v === "number" && Number.isFinite(v)) {
            total += v;
            n++;
        }
    }
    return n === 0 ? 0 : total / n;
}

function min(arr) {
    const items = arguments.length === 1 && Array.isArray(arr) ? arr : arguments;
    let m = null;
    for (let i = 0; i < items.length; i++) {
        const v = items[i];
        if (typeof v === "number" && Number.isFinite(v)) {
            if (m === null || v < m) m = v;
        }
    }
    return m;
}

function max(arr) {
    const items = arguments.length === 1 && Array.isArray(arr) ? arr : arguments;
    let m = null;
    for (let i = 0; i < items.length; i++) {
        const v = items[i];
        if (typeof v === "number" && Number.isFinite(v)) {
            if (m === null || v > m) m = v;
        }
    }
    return m;
}

function round(n, digits) {
    if (typeof n !== "number" || !Number.isFinite(n)) return null;
    const d = typeof digits === "number" ? Math.max(0, Math.min(10, Math.trunc(digits))) : 0;
    const factor = Math.pow(10, d);
    return Math.round(n * factor) / factor;
}

function floor(n) {
    if (typeof n !== "number" || !Number.isFinite(n)) return null;
    return Math.floor(n);
}

function ceil(n) {
    if (typeof n !== "number" || !Number.isFinite(n)) return null;
    return Math.ceil(n);
}

function abs(n) {
    if (typeof n !== "number" || !Number.isFinite(n)) return null;
    return Math.abs(n);
}

function clamp(v, lo, hi) {
    if (
        typeof v !== "number" || !Number.isFinite(v) ||
        typeof lo !== "number" || !Number.isFinite(lo) ||
        typeof hi !== "number" || !Number.isFinite(hi)
    ) {
        return null;
    }
    if (lo > hi) {
        throw new Error("clamp: min must be <= max");
    }
    return Math.min(hi, Math.max(lo, v));
}

function concat() {
    let out = "";
    for (let i = 0; i < arguments.length; i++) {
        const v = arguments[i];
        if (v !== null && v !== undefined) out += String(v);
    }
    return out;
}

function upper(s) {
    if (s === null || s === undefined) return "";
    return String(s).toUpperCase();
}

function lower(s) {
    if (s === null || s === undefined) return "";
    return String(s).toLowerCase();
}

function trim(s) {
    if (s === null || s === undefined) return "";
    return String(s).trim();
}

function __tb_pad2(n) {
    return String(n).padStart(2, "0");
}

function __tb_pad4(y) {
    if (y < 0) return "-" + String(-y).padStart(4, "0");
    return String(y).padStart(4, "0");
}

function __tb_days_in_month(y, m) {
    return new Date(Date.UTC(y, m, 0)).getUTCDate();
}

function __tb_fmt_ymd(y, m, d) {
    return __tb_pad4(y) + "-" + __tb_pad2(m) + "-" + __tb_pad2(d);
}

function __tb_parse_ymd(input) {
    if (input === null || input === undefined) return null;
    const s = String(input).trim();
    if (!s) return null;
    const m = /^(\d{4})-(\d{2})-(\d{2})(?:$|[T\s])/.exec(s);
    if (!m) return null;
    const y = Number(m[1]);
    const mo = Number(m[2]);
    const d = Number(m[3]);
    if (mo < 1 || mo > 12 || d < 1 || d > 31) return null;
    const dt = new Date(Date.UTC(y, mo - 1, d));
    if (dt.getUTCFullYear() !== y || dt.getUTCMonth() !== mo - 1 || dt.getUTCDate() !== d) {
        return null;
    }
    return { y: y, m: mo, d: d, dt: dt };
}

function __tb_require_ymd(input, fnName) {
    const p = __tb_parse_ymd(input);
    if (!p) {
        throw new Error(fnName + ": invalid date '" + String(input) + "' (expected YYYY-MM-DD)");
    }
    return p;
}

function __tb_resolve_date(input, fnName) {
    if (input === undefined || input === null) {
        return __tb_require_ymd(today(), fnName);
    }
    return __tb_require_ymd(input, fnName);
}

function today() {
    const clk = globalThis.__teabloom_clock;
    if (!clk || typeof clk.localDate !== "string") {
        throw new Error("today(): evaluation clock is not initialized");
    }
    return clk.localDate;
}

function now() {
    const clk = globalThis.__teabloom_clock;
    if (!clk || typeof clk.localDateTime !== "string") {
        throw new Error("now(): evaluation clock is not initialized");
    }
    return clk.localDateTime;
}

function addDays(date, days) {
    if (date === null || date === undefined) return null;
    const p = __tb_require_ymd(date, "addDays");
    if (typeof days !== "number" || !Number.isFinite(days)) {
        throw new Error("addDays: days must be a finite number");
    }
    const delta = Math.trunc(days);
    if (Math.abs(delta) > 3650000) {
        throw new Error("addDays: day offset out of range");
    }
    const ms = Date.UTC(p.y, p.m - 1, p.d + delta);
    if (!Number.isFinite(ms)) {
        throw new Error("addDays: resulting date out of range");
    }
    const dt = new Date(ms);
    const y = dt.getUTCFullYear();
    if (y < 1 || y > 9999) {
        throw new Error("addDays: resulting year out of range");
    }
    return __tb_fmt_ymd(y, dt.getUTCMonth() + 1, dt.getUTCDate());
}

function dateAdd(date, amount, unit) {
    if (date === null || date === undefined) return null;
    const p = __tb_require_ymd(date, "dateAdd");
    if (typeof amount !== "number" || !Number.isFinite(amount)) {
        throw new Error("dateAdd: amount must be a finite number");
    }
    const n = Math.trunc(amount);
    const u = String(unit || "").trim().toLowerCase();
    if (u === "day" || u === "days" || u === "d") {
        return addDays(date, n);
    }
    if (u === "week" || u === "weeks" || u === "w") {
        return addDays(date, n * 7);
    }
    if (u === "month" || u === "months" || u === "m") {
        if (Math.abs(n) > 120000) {
            throw new Error("dateAdd: month offset out of range");
        }
        const totalMonths = p.y * 12 + (p.m - 1) + n;
        const newY = Math.floor(totalMonths / 12);
        const newM = totalMonths - newY * 12 + 1;
        if (newY < 1 || newY > 9999) {
            throw new Error("dateAdd: resulting year out of range");
        }
        const newD = Math.min(p.d, __tb_days_in_month(newY, newM));
        return __tb_fmt_ymd(newY, newM, newD);
    }
    if (u === "year" || u === "years" || u === "y") {
        if (Math.abs(n) > 10000) {
            throw new Error("dateAdd: year offset out of range");
        }
        const newY = p.y + n;
        if (newY < 1 || newY > 9999) {
            throw new Error("dateAdd: resulting year out of range");
        }
        const newD = Math.min(p.d, __tb_days_in_month(newY, p.m));
        return __tb_fmt_ymd(newY, p.m, newD);
    }
    throw new Error("dateAdd: unsupported unit '" + String(unit) + "' (expected 'day', 'week', 'month', or 'year')");
}

function startOfWeek(date) {
    const p = __tb_resolve_date(date, "startOfWeek");
    const dow = p.dt.getUTCDay();
    const mondayOffset = (dow + 6) % 7;
    return addDays(__tb_fmt_ymd(p.y, p.m, p.d), -mondayOffset);
}

function endOfWeek(date) {
    return addDays(startOfWeek(date), 6);
}

function startOfMonth(date) {
    const p = __tb_resolve_date(date, "startOfMonth");
    return __tb_fmt_ymd(p.y, p.m, 1);
}

function endOfMonth(date) {
    const p = __tb_resolve_date(date, "endOfMonth");
    return __tb_fmt_ymd(p.y, p.m, __tb_days_in_month(p.y, p.m));
}

function startOfYear(date) {
    const p = __tb_resolve_date(date, "startOfYear");
    return __tb_fmt_ymd(p.y, 1, 1);
}

function endOfYear(date) {
    const p = __tb_resolve_date(date, "endOfYear");
    return __tb_fmt_ymd(p.y, 12, 31);
}

function year(date) {
    return __tb_resolve_date(date, "year").y;
}

function month(date) {
    return __tb_resolve_date(date, "month").m;
}

function day(date) {
    return __tb_resolve_date(date, "day").d;
}

function weekday(date) {
    const p = __tb_resolve_date(date, "weekday");
    const dow = p.dt.getUTCDay();
    return dow === 0 ? 7 : dow;
}

function daysBetween(a, b) {
    if (!a || !b) return null;
    const pa = __tb_parse_ymd(a);
    const pb = __tb_parse_ymd(b);
    if (pa && pb) {
        return Math.round((pb.dt.getTime() - pa.dt.getTime()) / 86400000);
    }
    const ta = Date.parse(String(a));
    const tb = Date.parse(String(b));
    if (!Number.isFinite(ta) || !Number.isFinite(tb)) return null;
    return Math.round((tb - ta) / 86400000);
}

function formatDate(d, fmt) {
    if (!d) return "";
    const s = String(d).trim();
    const p = __tb_parse_ymd(s);
    let yStr, mStr, dStr, hStr = "00", minStr = "00";
    if (p) {
        yStr = __tb_pad4(p.y);
        mStr = __tb_pad2(p.m);
        dStr = __tb_pad2(p.d);
        const tm = /[T\s](\d{2}):(\d{2})/.exec(s);
        if (tm) {
            hStr = tm[1];
            minStr = tm[2];
        }
    } else {
        const dt = new Date(s);
        if (Number.isNaN(dt.getTime())) return String(d);
        yStr = __tb_pad4(dt.getUTCFullYear());
        mStr = __tb_pad2(dt.getUTCMonth() + 1);
        dStr = __tb_pad2(dt.getUTCDate());
        hStr = __tb_pad2(dt.getUTCHours());
        minStr = __tb_pad2(dt.getUTCMinutes());
    }
    if (fmt === undefined || fmt === null || fmt === "") {
        return yStr + "-" + mStr + "-" + dStr;
    }
    return String(fmt)
        .replace(/YYYY/g, yStr)
        .replace(/MM/g, mStr)
        .replace(/DD/g, dStr)
        .replace(/HH/g, hStr)
        .replace(/mm/g, minStr);
}

function isSame(a, b, unit) {
    if (a === null || a === undefined || b === null || b === undefined) return false;
    if (typeof unit !== "string") return false;
    const pa = __tb_parse_ymd(a);
    const pb = __tb_parse_ymd(b);
    if (!pa || !pb) return false;
    const u = unit.trim().toLowerCase();
    if (u === "day") {
        return pa.y === pb.y && pa.m === pb.m && pa.d === pb.d;
    }
    if (u === "week") {
        try {
            return startOfWeek(a) === startOfWeek(b);
        } catch (_) {
            return false;
        }
    }
    if (u === "month") {
        return pa.y === pb.y && pa.m === pb.m;
    }
    if (u === "year") {
        return pa.y === pb.y;
    }
    return false;
}

// Lightweight compatibility aliases for persisted snake_case configs.
var add_days = addDays;
var date_add = dateAdd;
var start_of_week = startOfWeek;
var end_of_week = endOfWeek;
var start_of_month = startOfMonth;
var end_of_month = endOfMonth;
var start_of_year = startOfYear;
var end_of_year = endOfYear;
var days_between = daysBetween;
var format_date = formatDate;
var is_same = isSame;

var __teabloom_empty_arr = Object.freeze([]);

function __teabloom_compile(expr) {
    try {
        return new Function("row", "children", "parent", "ref", "descendants", "return (\n" + expr + "\n);");
    } catch (e1) {
        return new Function("row", "children", "parent", "ref", "descendants", expr);
    }
}

function __teabloom_compile_default(expr) {
    try {
        return new Function("return (\n" + expr + "\n);");
    } catch (e1) {
        return new Function(expr);
    }
}

function __teabloom_compile_trigger(expr) {
    try {
        return new Function("row", "old", "value", "return (\n" + expr + "\n);");
    } catch (e1) {
        return new Function("row", "old", "value", expr);
    }
}

function __teabloom_compile_filter(expr) {
    let fn;
    try {
        fn = new Function("row", "return (\n" + expr + "\n);");
    } catch (e1) {
        fn = new Function("row", expr);
    }
    return function(row) {
        return Boolean(fn(row));
    };
}

function __teabloom_set_clock(localDate, localDateTime) {
    globalThis.__teabloom_clock = Object.freeze({
        localDate: localDate,
        localDateTime: localDateTime
    });
}

function __teabloom_clear_clock() {
    globalThis.__teabloom_clock = undefined;
}

function __teabloom_make_ref(refMap) {
    return function(colName) {
        if (!refMap || typeof colName !== "string") return null;
        return Object.prototype.hasOwnProperty.call(refMap, colName) ? refMap[colName] : null;
    };
}

function __teabloom_freeze(obj) {
    return Object.freeze(obj);
}

function __teabloom_wrap_descendant(base, depth, isLeaf) {
    const view = Object.create(base);
    view._depth = depth;
    view._is_leaf = isLeaf;
    return Object.freeze(view);
}
"#;

#[derive(Debug, Clone, Default)]
pub struct FormulaDeps {
    pub row_cols: HashSet<String>,
    pub child_cols: HashSet<String>,
    pub parent_cols: HashSet<String>,
    pub ref_cols: HashSet<String>,
    pub uses_children: bool,
    pub uses_descendants: bool,
    pub uses_parent: bool,
    pub uses_ref: bool,
}

#[derive(Debug, Clone)]
pub struct FormulaColPlan {
    pub col_id: ColId,
    pub name: String,
    pub expr: String,
    pub deps: FormulaDeps,
}

#[derive(Debug, Clone)]
pub struct FormulaPlan {
    /// Formula columns ordered topologically (upstream before downstream).
    pub ordered: Vec<FormulaColPlan>,
    /// Formula columns that reference `children` or `descendants` (cannot be exposed via `parent`).
    pub tree_aggregating: HashSet<String>,
}

impl FormulaPlan {
    pub fn build(schema: &TableSchema) -> Result<Self> {
        let formula_cols: Vec<&ColumnSchema> =
            schema.columns.iter().filter(|c| c.is_formula).collect();
        if formula_cols.is_empty() {
            return Ok(Self {
                ordered: Vec::new(),
                tree_aggregating: HashSet::new(),
            });
        }

        let formula_names: HashSet<&str> = formula_cols.iter().map(|c| c.name.as_str()).collect();
        let all_col_names: HashSet<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();

        let mut deps_by_col: HashMap<String, FormulaDeps> = HashMap::new();
        let mut tree_aggregating: HashSet<String> = HashSet::new();

        for col in &formula_cols {
            let expr = col.formula_expr.as_deref().unwrap_or("");
            let deps = analyze_formula_deps(expr, &all_col_names);
            if deps.uses_children || deps.uses_descendants {
                tree_aggregating.insert(col.name.clone());
            }
            deps_by_col.insert(col.name.clone(), deps);
        }

        // Build column dependency DAG (u -> v means u must be evaluated before v).
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        let mut indegree: HashMap<String, usize> = HashMap::new();
        for col in &formula_cols {
            edges.entry(col.name.clone()).or_default();
            indegree.insert(col.name.clone(), 0);
        }

        for col in &formula_cols {
            let deps = &deps_by_col[&col.name];

            // Same-row self-reference is always a cycle.
            if deps.row_cols.contains(&col.name) {
                return Err(CoreError::FormulaCycle(vec![
                    col.name.clone(),
                    col.name.clone(),
                ]));
            }

            // Parent reading a tree-aggregating column would create an up/down cycle.
            for pdep in &deps.parent_cols {
                if tree_aggregating.contains(pdep) {
                    return Err(CoreError::FormulaCycle(vec![
                        col.name.clone(),
                        format!("parent.{pdep}"),
                        col.name.clone(),
                    ]));
                }
            }

            let mut upstream: HashSet<String> = HashSet::new();
            for rdep in &deps.row_cols {
                if formula_names.contains(rdep.as_str()) {
                    upstream.insert(rdep.clone());
                }
            }
            for cdep in &deps.child_cols {
                // Accessing own column on children (`children.map(c => c.progress)`) is valid
                // bottom-up tree recursion, not a column-level cycle.
                if cdep != &col.name && formula_names.contains(cdep.as_str()) {
                    upstream.insert(cdep.clone());
                }
            }
            for pdep in &deps.parent_cols {
                if pdep == &col.name {
                    return Err(CoreError::FormulaCycle(vec![
                        col.name.clone(),
                        format!("parent.{}", col.name),
                    ]));
                }
                if formula_names.contains(pdep.as_str()) {
                    upstream.insert(pdep.clone());
                }
            }

            for u in upstream {
                edges.entry(u).or_default().push(col.name.clone());
                *indegree.entry(col.name.clone()).or_insert(0) += 1;
            }
        }

        // Deterministic Kahn's topological sort
        let mut queue: VecDeque<String> = formula_cols
            .iter()
            .filter(|c| indegree.get(&c.name).copied().unwrap_or(0) == 0)
            .map(|c| c.name.clone())
            .collect();

        let mut sorted_names = Vec::with_capacity(formula_cols.len());
        while let Some(name) = queue.pop_front() {
            sorted_names.push(name.clone());
            if let Some(nexts) = edges.get(&name) {
                for nxt in nexts {
                    if let Some(deg) = indegree.get_mut(nxt) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            queue.push_back(nxt.clone());
                        }
                    }
                }
            }
        }

        if sorted_names.len() < formula_cols.len() {
            let cycle = find_cycle_path(&edges, &indegree);
            return Err(CoreError::FormulaCycle(cycle));
        }

        let ordered = sorted_names
            .into_iter()
            .filter_map(|name| {
                let col = schema.column_by_name(&name)?;
                let deps = deps_by_col.remove(&name).unwrap_or_default();
                Some(FormulaColPlan {
                    col_id: col.id,
                    name: col.name.clone(),
                    expr: col.formula_expr.clone().unwrap_or_default(),
                    deps,
                })
            })
            .collect();

        Ok(Self {
            ordered,
            tree_aggregating,
        })
    }
}

#[derive(Debug, Clone)]
pub struct TriggerColPlan {
    pub col_id: ColId,
    pub name: String,
    pub col_type: ColType,
    pub options: ColumnOptions,
    pub expr: String,
    pub watch_columns: Vec<String>,
    pub trigger_on_create: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TriggerPlan {
    /// Physical columns with `trigger_formula` ordered topologically (upstream before downstream).
    pub ordered: Vec<TriggerColPlan>,
}

impl TriggerPlan {
    /// Validate all trigger formulas in `schema` (watch-column existence, no self-watch, no
    /// virtual/formula column references in `row.*` / `old.*`, and static DAG acyclicity) and
    /// return the topological execution order.
    pub fn build(schema: &TableSchema) -> Result<Self> {
        let mut trigger_cols: Vec<&ColumnSchema> = Vec::new();
        for col in &schema.columns {
            if col.options.has_trigger_formula() {
                if col.is_virtual() || !supports_trigger_formula(col.col_type) {
                    return Err(CoreError::InvalidValue {
                        column: col.name.clone(),
                        expected: "editable physical column type supporting trigger_formula"
                            .to_string(),
                        detail: format!(
                            "`trigger_formula` is not supported on `{}` column `{}`",
                            col.col_type.as_str(),
                            col.name
                        ),
                    });
                }
                trigger_cols.push(col);
            }
        }
        if trigger_cols.is_empty() {
            return Ok(Self {
                ordered: Vec::new(),
            });
        }

        let all_col_names: HashSet<&str> = schema.columns.iter().map(|c| c.name.as_str()).collect();
        let virtual_col_names: HashSet<&str> = schema
            .columns
            .iter()
            .filter(|c| c.is_virtual())
            .map(|c| c.name.as_str())
            .collect();
        let trigger_names: HashSet<&str> = trigger_cols.iter().map(|c| c.name.as_str()).collect();

        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        let mut indegree: HashMap<String, usize> = HashMap::new();
        for col in &trigger_cols {
            edges.entry(col.name.clone()).or_default();
            indegree.insert(col.name.clone(), 0);
        }

        for col in &trigger_cols {
            let expr = col.options.trigger_formula.as_deref().unwrap_or("").trim();
            validate_trigger_formula_static(
                &col.name,
                col.col_type,
                expr,
                &col.options.trigger_watch_columns,
            )?;

            let mut upstream: HashSet<String> = HashSet::new();

            for watched in &col.options.trigger_watch_columns {
                let Some(watched_col) = schema.column_by_name(watched) else {
                    return Err(CoreError::UnknownColumn {
                        table: schema.name.clone(),
                        column: watched.clone(),
                    });
                };
                if watched_col.is_virtual() {
                    return Err(CoreError::InvalidValue {
                        column: col.name.clone(),
                        expected: "writable physical column in trigger_watch_columns".to_string(),
                        detail: format!(
                            "trigger on `{}` cannot watch virtual/read-only column `{watched}`",
                            col.name
                        ),
                    });
                }
                if trigger_names.contains(watched.as_str()) && watched != &col.name {
                    upstream.insert(watched.clone());
                }
            }

            let deps = analyze_formula_deps(expr, &all_col_names);
            for rdep in &deps.row_cols {
                if virtual_col_names.contains(rdep.as_str()) {
                    return Err(CoreError::InvalidValue {
                        column: col.name.clone(),
                        expected: "physical column reference in trigger_formula".to_string(),
                        detail: format!(
                            "trigger on `{}` cannot reference virtual column `row.{rdep}`",
                            col.name
                        ),
                    });
                }
                if rdep != &col.name && trigger_names.contains(rdep.as_str()) {
                    upstream.insert(rdep.clone());
                }
            }

            for odep in extract_old_member_cols(expr) {
                if virtual_col_names.contains(odep.as_str()) {
                    return Err(CoreError::InvalidValue {
                        column: col.name.clone(),
                        expected: "physical column reference in trigger_formula".to_string(),
                        detail: format!(
                            "trigger on `{}` cannot reference virtual column `old.{odep}`",
                            col.name
                        ),
                    });
                }
            }

            for u in upstream {
                edges.entry(u).or_default().push(col.name.clone());
                *indegree.entry(col.name.clone()).or_insert(0) += 1;
            }
        }

        // Deterministic Kahn's topological sort
        let mut queue: VecDeque<String> = trigger_cols
            .iter()
            .filter(|c| indegree.get(&c.name).copied().unwrap_or(0) == 0)
            .map(|c| c.name.clone())
            .collect();

        let mut sorted_names = Vec::with_capacity(trigger_cols.len());
        while let Some(name) = queue.pop_front() {
            sorted_names.push(name.clone());
            if let Some(nexts) = edges.get(&name) {
                for nxt in nexts {
                    if let Some(deg) = indegree.get_mut(nxt) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            queue.push_back(nxt.clone());
                        }
                    }
                }
            }
        }

        if sorted_names.len() < trigger_cols.len() {
            let cycle = find_cycle_path(&edges, &indegree);
            return Err(CoreError::FormulaCycle(cycle));
        }

        let ordered = sorted_names
            .into_iter()
            .filter_map(|name| {
                let col = schema.column_by_name(&name)?;
                let expr = col.options.trigger_formula.as_deref()?.trim().to_string();
                let mut watch_columns: Vec<String> = Vec::new();
                for w in &col.options.trigger_watch_columns {
                    if !watch_columns.contains(w) {
                        watch_columns.push(w.clone());
                    }
                }
                Some(TriggerColPlan {
                    col_id: col.id,
                    name: col.name.clone(),
                    col_type: col.col_type,
                    options: col.options.clone(),
                    expr,
                    watch_columns,
                    trigger_on_create: col.options.trigger_on_create,
                })
            })
            .collect();

        Ok(Self { ordered })
    }
}

fn extract_old_member_cols(expr: &str) -> HashSet<String> {
    let tokens = tokenize_js(expr);
    let mut cols = HashSet::new();
    for (i, tok) in tokens.iter().enumerate() {
        if let JsToken::Ident(ident) = tok
            && ident == "old"
            && let Some(prop) = extract_member_after(&tokens, i)
        {
            cols.insert(prop);
        }
    }
    cols
}

fn find_cycle_path(
    edges: &HashMap<String, Vec<String>>,
    indegree: &HashMap<String, usize>,
) -> Vec<String> {
    let remaining: HashSet<&str> = indegree
        .iter()
        .filter(|(_, d)| **d > 0)
        .map(|(k, _)| k.as_str())
        .collect();

    let mut visited = HashSet::new();
    let mut stack = Vec::new();
    let mut in_stack = HashSet::new();

    fn dfs<'a>(
        node: &'a str,
        edges: &'a HashMap<String, Vec<String>>,
        remaining: &HashSet<&str>,
        visited: &mut HashSet<&'a str>,
        in_stack: &mut HashSet<&'a str>,
        stack: &mut Vec<&'a str>,
    ) -> Option<Vec<String>> {
        visited.insert(node);
        in_stack.insert(node);
        stack.push(node);

        if let Some(nexts) = edges.get(node) {
            for nxt in nexts {
                if !remaining.contains(nxt.as_str()) {
                    continue;
                }
                if in_stack.contains(nxt.as_str()) {
                    let start = stack.iter().position(|n| *n == nxt.as_str()).unwrap_or(0);
                    let mut path: Vec<String> =
                        stack[start..].iter().map(|s| (*s).to_string()).collect();
                    path.push(nxt.clone());
                    return Some(path);
                }
                if !visited.contains(nxt.as_str())
                    && let Some(found) =
                        dfs(nxt.as_str(), edges, remaining, visited, in_stack, stack)
                {
                    return Some(found);
                }
            }
        }

        stack.pop();
        in_stack.remove(node);
        None
    }

    for &node in &remaining {
        if !visited.contains(node)
            && let Some(path) = dfs(node, edges, &remaining, &mut visited, &mut in_stack, &mut stack)
        {
            return path;
        }
    }

    remaining.into_iter().map(ToString::to_string).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsToken {
    Ident(String),
    StringLit(String),
    Number,
    EqOp,
    Dot,
    LBracket,
    RBracket,
    LParen,
    RParen,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SpannedJsToken {
    kind: JsToken,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsTailState {
    Code,
    LineComment,
    BlockComment,
    StringLiteral {
        quote: u8,
        content_start: usize,
        content: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct JsScanResult {
    tokens: Vec<SpannedJsToken>,
    tail_state: JsTailState,
}

fn scan_js_tokens(src: &str) -> JsScanResult {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut tokens = Vec::new();
    let mut tail_state = JsTailState::Code;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Single-line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            let mut closed = false;
            while i < len {
                if bytes[i] == b'\n' {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                tail_state = JsTailState::LineComment;
                break;
            }
            continue;
        }
        // Block comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < len {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                tail_state = JsTailState::BlockComment;
                break;
            }
            continue;
        }
        // String literal ('...' or "..." or `...`)
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            let quote_start = i;
            i += 1;
            let content_start = i;
            let mut s = String::new();
            let mut closed = false;
            while i < len {
                let c = bytes[i];
                if c == b'\\' && i + 1 < len {
                    let escaped = src[i + 1..].chars().next().unwrap();
                    s.push(escaped);
                    i += 1 + escaped.len_utf8();
                    continue;
                }
                if c == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                // Handle UTF-8 char cleanly
                let ch = src[i..].chars().next().unwrap();
                s.push(ch);
                i += ch.len_utf8();
            }
            if closed {
                tokens.push(SpannedJsToken {
                    kind: JsToken::StringLit(s),
                    start: quote_start,
                    end: i,
                });
            } else {
                tail_state = JsTailState::StringLiteral {
                    quote,
                    content_start,
                    content: s,
                };
                break;
            }
            continue;
        }
        // Identifier
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            tokens.push(SpannedJsToken {
                kind: JsToken::Ident(src[start..i].to_string()),
                start,
                end: i,
            });
            continue;
        }
        // Number literal
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            tokens.push(SpannedJsToken {
                kind: JsToken::Number,
                start,
                end: i,
            });
            continue;
        }
        // Equality / inequality operators (`===`, `!==`, `==`, `!=`)
        if (b == b'=' || b == b'!') && i + 1 < len && bytes[i + 1] == b'=' {
            let start = i;
            i += if i + 2 < len && bytes[i + 2] == b'=' {
                3
            } else {
                2
            };
            tokens.push(SpannedJsToken {
                kind: JsToken::EqOp,
                start,
                end: i,
            });
            continue;
        }
        // Optional chaining `?.` treated as Dot for member access scanning
        if b == b'?' && i + 1 < len && bytes[i + 1] == b'.' {
            let start = i;
            i += 2;
            tokens.push(SpannedJsToken {
                kind: JsToken::Dot,
                start,
                end: i,
            });
            continue;
        }
        let start = i;
        let kind = match b {
            b'.' => {
                i += 1;
                JsToken::Dot
            }
            b'[' => {
                i += 1;
                JsToken::LBracket
            }
            b']' => {
                i += 1;
                JsToken::RBracket
            }
            b'(' => {
                i += 1;
                JsToken::LParen
            }
            b')' => {
                i += 1;
                JsToken::RParen
            }
            _ => {
                let ch = src[i..].chars().next().unwrap();
                i += ch.len_utf8();
                JsToken::Other
            }
        };
        tokens.push(SpannedJsToken {
            kind,
            start,
            end: i,
        });
    }

    JsScanResult { tokens, tail_state }
}

fn tokenize_js(src: &str) -> Vec<JsToken> {
    let scan = scan_js_tokens(src);
    let mut tokens: Vec<JsToken> = scan.tokens.into_iter().map(|t| t.kind).collect();
    if let JsTailState::StringLiteral { content, .. } = scan.tail_state {
        tokens.push(JsToken::StringLit(content));
    }
    tokens
}

// ---------------------------------------------------------------------------
// Context-aware formula autocomplete (reuses `scan_js_tokens`, no extra parser)
// ---------------------------------------------------------------------------

/// Formula editing context used to isolate top-level variables, addressable columns,
/// and QuickJS sandbox helper functions during autocomplete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormulaAutocompleteContext {
    /// Column `trigger_formula`: exposes `row`, `old`, `value` (physical columns only) + helpers.
    Trigger,
    /// Column `default_formula`: row-context-free; exposes QuickJS helpers only.
    Default,
    /// Virtual formula column (`ColType::Formula`): exposes `row`, `children`, `parent`,
    /// `descendants`, `ref` (all columns) + all QuickJS helpers including `sum`/`count`/`avg`.
    Formula,
    /// Single-row / unit formula context: exposes `row` (all columns) + standard helpers
    /// (no `old`, `value`, or tree variables).
    Unit,
    /// Summary / formula studio panel (`SummaryBarPanel`): edits formula-column expressions
    /// (`row`, `children`, `parent`, `descendants`, `ref` + all QuickJS helpers).
    Summary,
}

impl FormulaAutocompleteContext {
    fn allows_root(self, root: &str) -> bool {
        match self {
            Self::Trigger => matches!(root, "row" | "old"),
            Self::Default => false,
            Self::Formula | Self::Summary => matches!(root, "row" | "parent"),
            Self::Unit => root == "row",
        }
    }

    fn allows_virtual_columns(self) -> bool {
        !matches!(self, Self::Trigger)
    }

    fn allows_aggregate_helpers(self) -> bool {
        matches!(self, Self::Formula | Self::Summary)
    }
}

/// Category of an autocomplete candidate returned by [`formula_autocomplete_candidates`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormulaCompletionKind {
    /// Column reference under `row.` / `old.` / `parent.` (or bracket notation for non-JS identifiers).
    Column,
    /// Context top-level variable (`row`, `old`, `value`, `children`, `parent`, `descendants`).
    Variable,
    /// QuickJS sandbox helper function (`today()`, `addDays(...)`, `sum(...)`, `ref(...)`, etc.).
    Function,
    /// Option value for a `single_select` / `multi_select` column inside comparison quotes.
    SelectOption,
}

/// Single autocomplete candidate produced by the core formula engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormulaCompletionItem {
    /// Candidate kind.
    pub kind: FormulaCompletionKind,
    /// Display label (e.g. `"状态 (status)"`, `"today()"`, `"row"`, `"Done"`).
    pub label: String,
    /// Exact text to insert into the editor, replacing `replace_start..before_cursor.len()`.
    ///
    /// - For valid JS column names: `"row.status"` / `"old.status"` (preserving `?.` if typed).
    /// - For non-JS-identifier column names (spaces, hyphens, leading digits, etc.):
    ///   `"row[\"col name\"]"` / `"old[\"col name\"]"`.
    /// - For select options inside quotes: escaped option value without opening or closing quotes
    ///   so single/double quotes are both respected without duplicating closing quotes.
    pub insert_text: String,
    /// UTF-8 byte offset in `before_cursor` where replacement begins.
    pub replace_start: usize,
    /// Optional function signature or column type metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Concise English description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc_en: Option<String>,
    /// Concise Simplified Chinese description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc_zh: Option<String>,
}

/// Returns `true` iff `name` is a valid ASCII JavaScript identifier (`^[a-zA-Z_$][a-zA-Z0-9_$]*$`)
/// safe for dot notation (`row.<name>`) and static scanner recognition.
pub fn is_valid_js_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_' || first == b'$') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
}

fn escape_js_string_inner(raw: &str, quote: char) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// Format a member access expression on `root` (`"row"`, `"old"`, `"parent"`) for physical column
/// `col_name`. Uses dot notation when [`is_valid_js_identifier`] holds, otherwise bracket notation
/// `root["col_name"]` (or `root?.["col_name"]` when `optional_chain` is `true`).
pub fn format_formula_member_access(root: &str, col_name: &str, optional_chain: bool) -> String {
    if is_valid_js_identifier(col_name) {
        if optional_chain {
            format!("{root}?.{col_name}")
        } else {
            format!("{root}.{col_name}")
        }
    } else {
        let escaped = escape_js_string_inner(col_name, '"');
        if optional_chain {
            format!("{root}?.[\"{escaped}\"]")
        } else {
            format!("{root}[\"{escaped}\"]")
        }
    }
}

struct AutocompleteVarSpec {
    name: &'static str,
    detail: &'static str,
    desc_en: &'static str,
    desc_zh: &'static str,
}

struct AutocompleteFnSpec {
    name: &'static str,
    signature: &'static str,
    insert_text: &'static str,
    desc_en: &'static str,
    desc_zh: &'static str,
    aggregate_only: bool,
}

const AUTOCOMPLETE_VAR_ROW: AutocompleteVarSpec = AutocompleteVarSpec {
    name: "row",
    detail: "object",
    desc_en: "Current row values",
    desc_zh: "当前行各列值",
};

const AUTOCOMPLETE_VAR_OLD: AutocompleteVarSpec = AutocompleteVarSpec {
    name: "old",
    detail: "object | null",
    desc_en: "Previous row values before edit (null on create)",
    desc_zh: "编辑前旧行值（新建时为 null）",
};

const AUTOCOMPLETE_VAR_VALUE: AutocompleteVarSpec = AutocompleteVarSpec {
    name: "value",
    detail: "any",
    desc_en: "Current column's existing value before trigger",
    desc_zh: "当前列触发前的既有值",
};

const AUTOCOMPLETE_VAR_CHILDREN: AutocompleteVarSpec = AutocompleteVarSpec {
    name: "children",
    detail: "Array<object>",
    desc_en: "Direct child rows in tree",
    desc_zh: "直接子行数组",
};

const AUTOCOMPLETE_VAR_PARENT: AutocompleteVarSpec = AutocompleteVarSpec {
    name: "parent",
    detail: "object | null",
    desc_en: "Direct parent row (null at root)",
    desc_zh: "直接父行（顶层为 null）",
};

const AUTOCOMPLETE_VAR_DESCENDANTS: AutocompleteVarSpec = AutocompleteVarSpec {
    name: "descendants",
    detail: "Array<object>",
    desc_en: "All descendant rows (_depth, _is_leaf)",
    desc_zh: "全部后代行数组（含 _depth、_is_leaf）",
};

const AUTOCOMPLETE_FN_REF: AutocompleteFnSpec = AutocompleteFnSpec {
    name: "ref",
    signature: "ref(colName)",
    insert_text: "ref(",
    desc_en: "Read linked row from a Reference column",
    desc_zh: "读取关联列指向的目标行",
    aggregate_only: false,
};

/// Canonical QuickJS sandbox helper catalog for autocomplete (in sync with `HELPER_PRELUDE`).
const AUTOCOMPLETE_SANDBOX_FUNCTIONS: &[AutocompleteFnSpec] = &[
    // Date helpers
    AutocompleteFnSpec {
        name: "today",
        signature: "today()",
        insert_text: "today()",
        desc_en: "Local date YYYY-MM-DD",
        desc_zh: "本地日期 YYYY-MM-DD",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "now",
        signature: "now()",
        insert_text: "now()",
        desc_en: "Local timestamp (RFC3339)",
        desc_zh: "本地时间戳 (RFC3339)",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "addDays",
        signature: "addDays(date, days)",
        insert_text: "addDays(",
        desc_en: "Offset date by n days",
        desc_zh: "日期加减 n 天",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "dateAdd",
        signature: "dateAdd(date, amount, unit)",
        insert_text: "dateAdd(",
        desc_en: "Add day/week/month/year to date",
        desc_zh: "按日/周/月/年增减日期",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "daysBetween",
        signature: "daysBetween(a, b)",
        insert_text: "daysBetween(",
        desc_en: "Days from date a to date b",
        desc_zh: "两日期间隔天数",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "formatDate",
        signature: "formatDate(date, fmt?)",
        insert_text: "formatDate(",
        desc_en: "Format date string (YYYY-MM-DD HH:mm)",
        desc_zh: "格式化日期字符串",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "startOfWeek",
        signature: "startOfWeek(date?)",
        insert_text: "startOfWeek(",
        desc_en: "Monday of week",
        desc_zh: "本周周一",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "endOfWeek",
        signature: "endOfWeek(date?)",
        insert_text: "endOfWeek(",
        desc_en: "Sunday of week",
        desc_zh: "本周周日",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "startOfMonth",
        signature: "startOfMonth(date?)",
        insert_text: "startOfMonth(",
        desc_en: "First day of month",
        desc_zh: "当月第一天",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "endOfMonth",
        signature: "endOfMonth(date?)",
        insert_text: "endOfMonth(",
        desc_en: "Last day of month",
        desc_zh: "当月最后一天",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "startOfYear",
        signature: "startOfYear(date?)",
        insert_text: "startOfYear(",
        desc_en: "First day of year",
        desc_zh: "当年第一天",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "endOfYear",
        signature: "endOfYear(date?)",
        insert_text: "endOfYear(",
        desc_en: "Last day of year",
        desc_zh: "当年最后一天",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "year",
        signature: "year(date?)",
        insert_text: "year(",
        desc_en: "Calendar year",
        desc_zh: "提取年份",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "month",
        signature: "month(date?)",
        insert_text: "month(",
        desc_en: "Calendar month (1..12)",
        desc_zh: "提取月份 (1-12)",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "day",
        signature: "day(date?)",
        insert_text: "day(",
        desc_en: "Day of month (1..31)",
        desc_zh: "提取日 (1-31)",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "weekday",
        signature: "weekday(date?)",
        insert_text: "weekday(",
        desc_en: "ISO weekday (1=Mon..7=Sun)",
        desc_zh: "星期几 (1-7)",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "isSame",
        signature: "isSame(a, b, unit)",
        insert_text: "isSame(",
        desc_en: "Check if two dates share the same day/week/month/year",
        desc_zh: "判断两个日期是否同日/周/月/年",
        aggregate_only: false,
    },
    // Text helpers
    AutocompleteFnSpec {
        name: "concat",
        signature: "concat(a, b, ...)",
        insert_text: "concat(",
        desc_en: "Join values as text",
        desc_zh: "拼接文本",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "trim",
        signature: "trim(s)",
        insert_text: "trim(",
        desc_en: "Strip leading/trailing spaces",
        desc_zh: "去除首尾空格",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "upper",
        signature: "upper(s)",
        insert_text: "upper(",
        desc_en: "Convert to UPPERCASE",
        desc_zh: "转大写",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "lower",
        signature: "lower(s)",
        insert_text: "lower(",
        desc_en: "Convert to lowercase",
        desc_zh: "转小写",
        aggregate_only: false,
    },
    // Math helpers
    AutocompleteFnSpec {
        name: "round",
        signature: "round(n, digits?)",
        insert_text: "round(",
        desc_en: "Round to d decimals",
        desc_zh: "四舍五入",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "floor",
        signature: "floor(n)",
        insert_text: "floor(",
        desc_en: "Floor integer",
        desc_zh: "向下取整",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "ceil",
        signature: "ceil(n)",
        insert_text: "ceil(",
        desc_en: "Ceiling integer",
        desc_zh: "向上取整",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "abs",
        signature: "abs(n)",
        insert_text: "abs(",
        desc_en: "Absolute value",
        desc_zh: "绝对值",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "clamp",
        signature: "clamp(v, lo, hi)",
        insert_text: "clamp(",
        desc_en: "Clamp number to [lo, hi]",
        desc_zh: "限制在 [lo, hi]",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "min",
        signature: "min(a, b, ...)",
        insert_text: "min(",
        desc_en: "Minimum of numbers or array",
        desc_zh: "最小值",
        aggregate_only: false,
    },
    AutocompleteFnSpec {
        name: "max",
        signature: "max(a, b, ...)",
        insert_text: "max(",
        desc_en: "Maximum of numbers or array",
        desc_zh: "最大值",
        aggregate_only: false,
    },
    // Array / tree aggregation helpers
    AutocompleteFnSpec {
        name: "sum",
        signature: "sum(arr)",
        insert_text: "sum(",
        desc_en: "Sum numeric values in array",
        desc_zh: "数组数值求和",
        aggregate_only: true,
    },
    AutocompleteFnSpec {
        name: "count",
        signature: "count(arr)",
        insert_text: "count(",
        desc_en: "Count non-null items in array",
        desc_zh: "统计数组非空项数量",
        aggregate_only: true,
    },
    AutocompleteFnSpec {
        name: "avg",
        signature: "avg(arr)",
        insert_text: "avg(",
        desc_en: "Average of numeric values in array",
        desc_zh: "数组数值平均值",
        aggregate_only: true,
    },
];

/// Unicode/CJK-safe fuzzy match returning a higher score for stronger matches.
/// Empty query always matches with score `0`.
fn fuzzy_match_score(query: &str, candidate: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let q_lower: Vec<char> = query.to_lowercase().chars().collect();
    let c_orig: Vec<char> = candidate.chars().collect();
    let c_lower: Vec<char> = candidate.to_lowercase().chars().collect();

    if c_lower == q_lower {
        return Some(1000);
    }
    if c_lower.starts_with(&q_lower) {
        let penalty = (c_lower.len().saturating_sub(q_lower.len())).min(200) as i32;
        return Some(850 - penalty);
    }
    if q_lower.len() <= c_lower.len() {
        for start in 0..=(c_lower.len() - q_lower.len()) {
            if c_lower[start..start + q_lower.len()] == q_lower[..] {
                let at_boundary = start == 0
                    || matches!(c_orig.get(start - 1), Some('_' | '-' | ' '))
                    || (c_orig[start].is_uppercase()
                        && c_orig
                            .get(start - 1)
                            .is_some_and(|prev| prev.is_lowercase()));
                let base = if at_boundary { 700 } else { 600 };
                let penalty = (start.min(100) + c_lower.len().saturating_sub(q_lower.len()).min(100))
                    as i32;
                return Some(base - penalty);
            }
        }
    }

    // Ordered subsequence fuzzy match
    let mut qi = 0usize;
    let mut score = 300i32;
    let mut prev_match: Option<usize> = None;
    for (ci, &ch) in c_lower.iter().enumerate() {
        if ch == q_lower[qi] {
            if let Some(prev) = prev_match {
                if ci == prev + 1 {
                    score += 20;
                } else {
                    score -= ((ci - prev).min(15)) as i32;
                }
            } else {
                score -= (ci.min(30)) as i32;
            }
            let at_boundary = ci == 0
                || matches!(c_orig.get(ci - 1), Some('_' | '-' | ' '))
                || (c_orig[ci].is_uppercase()
                    && c_orig.get(ci - 1).is_some_and(|p| p.is_lowercase()));
            if at_boundary {
                score += 15;
            }
            prev_match = Some(ci);
            qi += 1;
            if qi == q_lower.len() {
                return Some(score.max(1));
            }
        }
    }

    None
}

fn format_column_completion_label(col: &ColumnSchema) -> String {
    let disp = col.display_name.trim();
    if !disp.is_empty() && disp != col.name {
        format!("{disp} ({})", col.name)
    } else {
        col.name.clone()
    }
}

fn is_root_not_chained(tokens: &[SpannedJsToken], root_idx: usize) -> bool {
    root_idx == 0 || tokens[root_idx - 1].kind != JsToken::Dot
}

/// Kind of quote-enclosed option completion context discovered immediately before an
/// unclosed `'...'` or `"..."` string literal.
enum SelectQuoteMatch {
    /// `row.col == "..."`, `row["col"] !== '...'`, `old?.col === "..."`, etc.
    /// Applies to both `SingleSelect` and `MultiSelect` columns.
    Comparison(String),
    /// `row.tags.includes("...")`, `row.tags?.includes('...')`, `(row.tags ?? []).includes("...")`, etc.
    /// Applies to `MultiSelect` columns.
    MultiSelectIncludes(String),
}

/// Extract the column name if `tokens[..expr_end]` ends with a valid `<root>.<col>`,
/// `<root>["<col>"]`, or `<root>?.["<col>"]` member access for `ctx`.
fn extract_column_access_ending_at(
    tokens: &[SpannedJsToken],
    expr_end: usize,
    ctx: FormulaAutocompleteContext,
) -> Option<String> {
    // Pattern 1: `<root> . <ident>` (3 tokens)
    if expr_end >= 3
        && let JsToken::Ident(root) = &tokens[expr_end - 3].kind
        && tokens[expr_end - 2].kind == JsToken::Dot
        && let JsToken::Ident(col_name) = &tokens[expr_end - 1].kind
        && ctx.allows_root(root)
        && is_root_not_chained(tokens, expr_end - 3)
    {
        return Some(col_name.clone());
    }

    // Pattern 2: `<root> [ "col" ]` (4 tokens)
    if expr_end >= 4
        && let JsToken::Ident(root) = &tokens[expr_end - 4].kind
        && tokens[expr_end - 3].kind == JsToken::LBracket
        && let JsToken::StringLit(col_name) = &tokens[expr_end - 2].kind
        && tokens[expr_end - 1].kind == JsToken::RBracket
        && ctx.allows_root(root)
        && is_root_not_chained(tokens, expr_end - 4)
    {
        return Some(col_name.clone());
    }

    // Pattern 3: `<root> ?. [ "col" ]` (5 tokens)
    if expr_end >= 5
        && let JsToken::Ident(root) = &tokens[expr_end - 5].kind
        && tokens[expr_end - 4].kind == JsToken::Dot
        && tokens[expr_end - 3].kind == JsToken::LBracket
        && let JsToken::StringLit(col_name) = &tokens[expr_end - 2].kind
        && tokens[expr_end - 1].kind == JsToken::RBracket
        && ctx.allows_root(root)
        && is_root_not_chained(tokens, expr_end - 5)
    {
        return Some(col_name.clone());
    }

    None
}

/// Extract column context if `tokens` ends with:
/// - a column access followed by `==`/`===`/`!=`/`!==` (e.g. `row.col ==`, `row?.col ===`,
///   `row["col"] !=`, `old?.['col'] !==`), OR
/// - a MultiSelect `.includes(` / `?.includes(` call (e.g. `row.tags.includes(`,
///   `row.tags?.includes(`, `row["my-tags"].includes(`, `(row.tags ?? []).includes(`).
fn extract_comparison_column_before_quote(
    tokens: &[SpannedJsToken],
    ctx: FormulaAutocompleteContext,
) -> Option<SelectQuoteMatch> {
    let len = tokens.len();

    // Case 1: `<col_access> ==/===/!=/!==`
    if len >= 4 && tokens[len - 1].kind == JsToken::EqOp {
        return extract_column_access_ending_at(tokens, len - 1, ctx)
            .map(SelectQuoteMatch::Comparison);
    }

    // Case 2: `<col_access>.includes(` or `<col_access>?.includes(` or `(<col_access> ?? []).includes(`
    if len >= 6
        && tokens[len - 1].kind == JsToken::LParen
        && matches!(&tokens[len - 2].kind, JsToken::Ident(m) if m == "includes")
        && tokens[len - 3].kind == JsToken::Dot
    {
        let receiver_end = len - 3;
        if let Some(col_name) = extract_column_access_ending_at(tokens, receiver_end, ctx) {
            return Some(SelectQuoteMatch::MultiSelectIncludes(col_name));
        }

        // Pattern: `(<col_access> ?? []).includes(` or `(<col_access> || []).includes(`
        // Token tail before `.includes(`: `Other`, `Other`, `LBracket`, `RBracket`, `RParen` (5 tokens)
        if receiver_end >= 9
            && tokens[receiver_end - 1].kind == JsToken::RParen
            && tokens[receiver_end - 2].kind == JsToken::RBracket
            && tokens[receiver_end - 3].kind == JsToken::LBracket
            && tokens[receiver_end - 4].kind == JsToken::Other
            && tokens[receiver_end - 5].kind == JsToken::Other
        {
            let col_end = receiver_end - 5;
            if let Some(col_name) = extract_column_access_ending_at(tokens, col_end, ctx) {
                return Some(SelectQuoteMatch::MultiSelectIncludes(col_name));
            }
        }
    }

    None
}

fn is_member_query_char(ch: char) -> bool {
    if ch.is_ascii() {
        ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$' | '-')
    } else {
        !ch.is_whitespace()
    }
}

fn is_expr_prefix_operator_byte(b: u8) -> bool {
    matches!(
        b,
        b'+' | b'-'
            | b'*'
            | b'/'
            | b'%'
            | b'='
            | b'!'
            | b'<'
            | b'>'
            | b'&'
            | b'|'
            | b'^'
            | b'~'
            | b'?'
            | b':'
            | b','
            | b';'
            | b'{'
            | b'('
            | b'['
    )
}

fn is_js_prefix_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "return"
            | "else"
            | "case"
            | "throw"
            | "typeof"
            | "void"
            | "new"
            | "in"
            | "of"
            | "await"
            | "yield"
            | "delete"
    )
}

fn build_column_candidates(
    columns: &[ColumnSchema],
    ctx: FormulaAutocompleteContext,
    root: &str,
    replace_start: usize,
    optional_chain: bool,
    query: &str,
) -> Vec<FormulaCompletionItem> {
    let mut scored: Vec<(i32, usize, FormulaCompletionItem)> = Vec::new();
    for (idx, col) in columns.iter().enumerate() {
        if !ctx.allows_virtual_columns() && col.is_virtual() {
            continue;
        }
        let name_score = fuzzy_match_score(query, &col.name);
        let disp_score = if col.display_name.trim().is_empty() {
            None
        } else {
            fuzzy_match_score(query, &col.display_name)
        };
        let best = match (name_score, disp_score) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let Some(score) = best else {
            continue;
        };
        let label = format_column_completion_label(col);
        let insert_text = format_formula_member_access(root, &col.name, optional_chain);
        scored.push((
            score,
            idx,
            FormulaCompletionItem {
                kind: FormulaCompletionKind::Column,
                label,
                insert_text,
                replace_start,
                detail: Some(col.col_type.as_str().to_string()),
                desc_en: Some(format!("Column `{}` ({})", col.name, col.col_type.as_str())),
                desc_zh: Some(format!("列 `{}`（{}）", col.name, col.col_type.as_str())),
            },
        ));
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, item)| item).collect()
}

fn build_top_level_candidates(
    ctx: FormulaAutocompleteContext,
    query: &str,
    replace_start: usize,
) -> Vec<FormulaCompletionItem> {
    let vars: &[&AutocompleteVarSpec] = match ctx {
        FormulaAutocompleteContext::Trigger => &[
            &AUTOCOMPLETE_VAR_ROW,
            &AUTOCOMPLETE_VAR_OLD,
            &AUTOCOMPLETE_VAR_VALUE,
        ],
        FormulaAutocompleteContext::Default => &[],
        FormulaAutocompleteContext::Formula | FormulaAutocompleteContext::Summary => &[
            &AUTOCOMPLETE_VAR_ROW,
            &AUTOCOMPLETE_VAR_CHILDREN,
            &AUTOCOMPLETE_VAR_PARENT,
            &AUTOCOMPLETE_VAR_DESCENDANTS,
        ],
        FormulaAutocompleteContext::Unit => &[&AUTOCOMPLETE_VAR_ROW],
    };

    // (score, kind_priority: 0=var / 1=fn, catalog_index, item)
    let mut scored: Vec<(i32, u8, usize, FormulaCompletionItem)> = Vec::new();
    for (idx, var) in vars.iter().enumerate() {
        let Some(score) = fuzzy_match_score(query, var.name) else {
            continue;
        };
        scored.push((
            score,
            0,
            idx,
            FormulaCompletionItem {
                kind: FormulaCompletionKind::Variable,
                label: var.name.to_string(),
                insert_text: var.name.to_string(),
                replace_start,
                detail: Some(var.detail.to_string()),
                desc_en: Some(var.desc_en.to_string()),
                desc_zh: Some(var.desc_zh.to_string()),
            },
        ));
    }

    let mut fn_order = 0usize;
    if matches!(
        ctx,
        FormulaAutocompleteContext::Formula | FormulaAutocompleteContext::Summary
    ) {
        if let Some(score) = fuzzy_match_score(query, AUTOCOMPLETE_FN_REF.name) {
            scored.push((
                score,
                0,
                vars.len(),
                FormulaCompletionItem {
                    kind: FormulaCompletionKind::Function,
                    label: AUTOCOMPLETE_FN_REF.signature.to_string(),
                    insert_text: AUTOCOMPLETE_FN_REF.insert_text.to_string(),
                    replace_start,
                    detail: Some(AUTOCOMPLETE_FN_REF.signature.to_string()),
                    desc_en: Some(AUTOCOMPLETE_FN_REF.desc_en.to_string()),
                    desc_zh: Some(AUTOCOMPLETE_FN_REF.desc_zh.to_string()),
                },
            ));
        }
        fn_order += 1;
    }

    for spec in AUTOCOMPLETE_SANDBOX_FUNCTIONS {
        if spec.aggregate_only && !ctx.allows_aggregate_helpers() {
            continue;
        }
        let idx = fn_order;
        fn_order += 1;
        let Some(score) = fuzzy_match_score(query, spec.name) else {
            continue;
        };
        scored.push((
            score,
            1,
            idx,
            FormulaCompletionItem {
                kind: FormulaCompletionKind::Function,
                label: spec.signature.to_string(),
                insert_text: spec.insert_text.to_string(),
                replace_start,
                detail: Some(spec.signature.to_string()),
                desc_en: Some(spec.desc_en.to_string()),
                desc_zh: Some(spec.desc_zh.to_string()),
            },
        ));
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored.into_iter().map(|(_, _, _, item)| item).collect()
}

/// Compute context-isolated formula autocomplete candidates given `columns`, `ctx`, and the
/// editor text immediately preceding the cursor (`before_cursor`).
///
/// Reuses the same lexical scanner (`scan_js_tokens`) that backs static formula validation and
/// dependency analysis — no secondary JS parser is constructed.
///
/// Behavior summary:
/// - **Comments (`//...`, `/*...*/`) & arbitrary strings (`'...'`, `"..."`, `` `...` ``)**:
///   returns an empty list.
/// - **Select option completion**: inside single or double quotes directly following
///   `row.<col>` / `old.<col>` / `row["<col>"]` + `==` / `===` / `!=` / `!==` on a
///   `single_select` or `multi_select` column, returns fuzzy-filtered option values with
///   `insert_text` containing the quote-escaped value without opening or closing quotes
///   (preventing duplicate closing quotes).
/// - **Member column completion**: after `row.` / `old.` / `parent.` (respecting context
///   isolation and optional chaining `?.`), returns columns labeled `display_name (physical_name)`
///   with fuzzy matching against both display and physical names. Non-JS-identifier physical
///   names (spaces, hyphens, leading digits, etc.) return `row["<name>"]` / `old["<name>"]`.
/// - **Top-level variables & QuickJS sandbox helpers**: filtered by identifier prefix and
///   isolated by `ctx` (`old` and `value` are exposed in `Trigger` only; `Default` exposes
///   helpers only without row/tree variables).
pub fn formula_autocomplete_for_columns(
    columns: &[ColumnSchema],
    ctx: FormulaAutocompleteContext,
    before_cursor: &str,
) -> Vec<FormulaCompletionItem> {
    let scan = scan_js_tokens(before_cursor);

    match scan.tail_state {
        JsTailState::LineComment | JsTailState::BlockComment => return Vec::new(),
        JsTailState::StringLiteral {
            quote,
            content_start,
            content,
        } => {
            // Only single/double quotes immediately after `row.<col> ==/===/!=/!==`
            // or MultiSelect `row.<col>.includes(` complete select options.
            if quote != b'\'' && quote != b'"' {
                return Vec::new();
            }
            let Some(quote_match) = extract_comparison_column_before_quote(&scan.tokens, ctx)
            else {
                return Vec::new();
            };
            let (col_name, multiselect_only) = match quote_match {
                SelectQuoteMatch::Comparison(name) => (name, false),
                SelectQuoteMatch::MultiSelectIncludes(name) => (name, true),
            };
            let Some(col) = columns.iter().find(|c| {
                c.name == col_name && (ctx.allows_virtual_columns() || !c.is_virtual())
            }) else {
                return Vec::new();
            };
            let type_ok = if multiselect_only {
                col.col_type == ColType::MultiSelect
            } else {
                matches!(col.col_type, ColType::SingleSelect | ColType::MultiSelect)
            };
            if !type_ok || col.options.choices.is_empty() {
                return Vec::new();
            }
            let quote_char = quote as char;
            let mut scored: Vec<(i32, usize, FormulaCompletionItem)> = Vec::new();
            for (idx, choice) in col.options.choices.iter().enumerate() {
                let Some(score) = fuzzy_match_score(&content, &choice.value) else {
                    continue;
                };
                scored.push((
                    score,
                    idx,
                    FormulaCompletionItem {
                        kind: FormulaCompletionKind::SelectOption,
                        label: choice.value.clone(),
                        insert_text: escape_js_string_inner(&choice.value, quote_char),
                        replace_start: content_start,
                        detail: Some(col.name.clone()),
                        desc_en: Some(format!("Option for {}", col.display_name)),
                        desc_zh: Some(format!("{} 的选项值", col.display_name)),
                    },
                ));
            }
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            return scored.into_iter().map(|(_, _, item)| item).collect();
        }
        JsTailState::Code => {}
    }

    let tokens = &scan.tokens;

    // 1. Check member access (`row.`, `row.st`, `row.状态`, `row.1st`, `row.due-`, `old?.st`, etc.)
    if let Some(dot_idx) = tokens.iter().rposition(|t| t.kind == JsToken::Dot) {
        let dot_tok = &tokens[dot_idx];
        let tail = &before_cursor[dot_tok.end..];
        if tail.chars().all(is_member_query_char) {
            let has_hyphen = tail.contains('-');
            let is_allowed_root = dot_idx >= 1
                && is_root_not_chained(tokens, dot_idx - 1)
                && matches!(
                    &tokens[dot_idx - 1].kind,
                    JsToken::Ident(root) if ctx.allows_root(root)
                );
            if is_allowed_root {
                let root_tok = &tokens[dot_idx - 1];
                let JsToken::Ident(root) = &root_tok.kind else {
                    unreachable!();
                };
                let optional_chain = &before_cursor[dot_tok.start..dot_tok.end] == "?.";
                let candidates = build_column_candidates(
                    columns,
                    ctx,
                    root,
                    root_tok.start,
                    optional_chain,
                    tail,
                );
                // If the tail contains `-` (e.g. `row.qty-to`), only claim it as a hyphenated
                // column query when at least one column actually matches; otherwise fall through
                // so subtraction like `row.qty-tod` still completes `today()`.
                if !has_hyphen || !candidates.is_empty() {
                    return candidates;
                }
            } else if !has_hyphen {
                // Member access on a disallowed root (e.g. `old.` in Formula, `row.` in Default)
                // or on an arbitrary object (`foo.`, `row.status.to`) must not suggest top-level items.
                return Vec::new();
            }
        }
    }

    // 2. Top-level identifier prefix completion (e.g. `ro`, `tod`, `if (ol`)
    if let Some(last) = tokens.last()
        && last.end == before_cursor.len()
        && let JsToken::Ident(prefix) = &last.kind
    {
        if tokens.len() >= 2 && tokens[tokens.len() - 2].kind == JsToken::Dot {
            return Vec::new();
        }
        return build_top_level_candidates(ctx, prefix, last.start);
    }

    // 3. Empty-prefix top-level completion at expression-start positions (e.g. `""`, `"if ("`, `"row.a + "`)
    let Some(last) = tokens.last() else {
        return build_top_level_candidates(ctx, "", before_cursor.len());
    };

    let has_trailing_ws = last.end < before_cursor.len();
    let can_start_expr = match &last.kind {
        JsToken::LParen | JsToken::LBracket | JsToken::EqOp => true,
        JsToken::Other => {
            let raw = &before_cursor[last.start..last.end];
            raw.len() == 1 && is_expr_prefix_operator_byte(raw.as_bytes()[0])
        }
        JsToken::Ident(ident) => has_trailing_ws && is_js_prefix_keyword(ident),
        JsToken::Dot | JsToken::RParen | JsToken::RBracket | JsToken::StringLit(_) | JsToken::Number => {
            false
        }
    };

    if can_start_expr {
        build_top_level_candidates(ctx, "", before_cursor.len())
    } else {
        Vec::new()
    }
}

/// Convenience wrapper over [`formula_autocomplete_for_columns`] accepting a [`TableSchema`].
pub fn formula_autocomplete_candidates(
    schema: &TableSchema,
    ctx: FormulaAutocompleteContext,
    before_cursor: &str,
) -> Vec<FormulaCompletionItem> {
    formula_autocomplete_for_columns(&schema.columns, ctx, before_cursor)
}

pub fn analyze_formula_deps(expr: &str, known_columns: &HashSet<&str>) -> FormulaDeps {
    let tokens = tokenize_js(expr);
    let mut deps = FormulaDeps::default();

    for i in 0..tokens.len() {
        match &tokens[i] {
            JsToken::Ident(ident) if ident == "children" => {
                deps.uses_children = true;
            }
            JsToken::Ident(ident) if ident == "descendants" => {
                deps.uses_descendants = true;
            }
            JsToken::Ident(ident) if ident == "parent" => {
                deps.uses_parent = true;
                if let Some(prop) = extract_member_after(&tokens, i) {
                    deps.parent_cols.insert(prop);
                }
            }
            JsToken::Ident(ident) if ident == "row" => {
                if let Some(prop) = extract_member_after(&tokens, i) {
                    deps.row_cols.insert(prop);
                }
            }
            JsToken::Ident(ident) if ident == "ref" => {
                if i + 3 < tokens.len()
                    && tokens[i + 1] == JsToken::LParen
                    && let JsToken::StringLit(ref_col) = &tokens[i + 2]
                {
                    deps.uses_ref = true;
                    deps.ref_cols.insert(ref_col.clone());
                    deps.row_cols.insert(ref_col.clone());
                } else if i + 1 < tokens.len() && tokens[i + 1] == JsToken::LParen {
                    deps.uses_ref = true;
                }
            }
            JsToken::Dot => {
                if let Some(JsToken::Ident(prop)) = tokens.get(i + 1) {
                    let prev_is_row_or_parent = matches!(
                        tokens.get(i.saturating_sub(1)),
                        Some(JsToken::Ident(p)) if p == "row" || p == "parent"
                    );
                    if !prev_is_row_or_parent && known_columns.contains(prop.as_str()) {
                        deps.child_cols.insert(prop.clone());
                    }
                }
            }
            JsToken::LBracket => {
                if let Some(JsToken::StringLit(prop)) = tokens.get(i + 1)
                    && known_columns.contains(prop.as_str())
                {
                    let prev = i.checked_sub(1).and_then(|idx| tokens.get(idx));
                    let is_member_access = match prev {
                        Some(JsToken::Ident(p)) => p != "row" && p != "parent",
                        Some(JsToken::RParen | JsToken::RBracket) => true,
                        // Optional chaining bracket access: `d?.["col"]`
                        Some(JsToken::Dot) => !matches!(
                            i.checked_sub(2).and_then(|idx| tokens.get(idx)),
                            Some(JsToken::Ident(p)) if p == "row" || p == "parent"
                        ),
                        _ => false,
                    };
                    if is_member_access {
                        deps.child_cols.insert(prop.clone());
                    }
                }
            }
            _ => {}
        }
    }

    deps
}

fn extract_member_after(tokens: &[JsToken], idx: usize) -> Option<String> {
    match (tokens.get(idx + 1), tokens.get(idx + 2), tokens.get(idx + 3)) {
        (Some(JsToken::Dot), Some(JsToken::Ident(prop)), _) => Some(prop.clone()),
        (Some(JsToken::LBracket), Some(JsToken::StringLit(prop)), _) => Some(prop.clone()),
        (Some(JsToken::Dot), Some(JsToken::LBracket), Some(JsToken::StringLit(prop))) => {
            Some(prop.clone())
        }
        _ => None,
    }
}

/// Lightweight read-only view of referenced tables passed into QuickJS evaluation.
#[derive(Debug, Clone, Default)]
pub struct RefTableIndex {
    /// table_name -> (row_id -> plain column map including raw & computed values)
    pub tables: HashMap<String, HashMap<RowId, HashMap<String, CellValue>>>,
}

impl RefTableIndex {
    pub fn from_snapshots(snapshots: &HashMap<String, TableSnapshot>) -> Self {
        let mut tables = HashMap::with_capacity(snapshots.len());
        for (name, snap) in snapshots {
            tables.insert(name.clone(), Self::index_snapshot(snap));
        }
        Self { tables }
    }

    pub fn index_snapshot(snap: &TableSnapshot) -> HashMap<RowId, HashMap<String, CellValue>> {
        let mut by_id = HashMap::with_capacity(snap.rows.len());
        for (&row_id, row) in &snap.rows {
            let mut map = HashMap::with_capacity(snap.schema.columns.len() + 1);
            map.insert("id".to_string(), CellValue::Integer(row_id));
            for col in &snap.schema.columns {
                let val = if col.is_formula {
                    snap.computed
                        .get(&(row_id, col.id))
                        .cloned()
                        .unwrap_or(CellValue::Null)
                } else {
                    row.get(&col.name).clone()
                };
                map.insert(col.name.clone(), val);
            }
            by_id.insert(row_id, map);
        }
        by_id
    }

    pub fn display_label_for(
        &self,
        col: &ColumnSchema,
        target_row_id: RowId,
        target_schemas: Option<&HashMap<String, TableSchema>>,
    ) -> Option<String> {
        let ref_table = col.options.ref_table.as_deref()?;
        let row_map = self.tables.get(ref_table)?.get(&target_row_id)?;
        if let Some(display_col) = col.options.ref_display_col.as_deref()
            && let Some(val) = row_map.get(display_col)
        {
            let text = val.display_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
        if let Some(schemas) = target_schemas
            && let Some(schema) = schemas.get(ref_table)
            && let Some(primary) = schema.primary_column()
            && let Some(val) = row_map.get(&primary.name)
        {
            let text = val.display_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
        for key in ["name", "title", "label", "sku"] {
            if let Some(val) = row_map.get(key) {
                let text = val.display_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
        Some(format!("#{target_row_id}"))
    }
}

/// View-independent canonical logical tree topology built directly from `snapshot.rows`.
/// Ignores UI state (`flat_mode`, collapsed nodes, temporary column sort, text/FK filters)
/// so desktop TreeGrid, Flat Grid, and MCP `get_tree` / `query_rows` produce identical results.
#[cfg(feature = "native")]
mod native_runtime {
    use super::*;

struct LogicalTree {
    parents: HashMap<RowId, Option<RowId>>,
    children_by_parent: HashMap<RowId, Vec<RowId>>,
    roots: Vec<RowId>,
}

impl LogicalTree {
    fn from_snapshot(snapshot: &TableSnapshot) -> Self {
        let tree_enabled = snapshot.schema.tree_enabled;
        let mut parents = HashMap::with_capacity(snapshot.rows.len());
        let mut children_by_parent: HashMap<RowId, Vec<RowId>> = HashMap::new();
        let mut roots = Vec::new();

        for (&id, row) in &snapshot.rows {
            let pid = if tree_enabled {
                row.parent_id
                    .filter(|pid| *pid != id && snapshot.rows.contains_key(pid))
            } else {
                None
            };
            parents.insert(id, pid);
            match pid {
                Some(parent_id) => children_by_parent.entry(parent_id).or_default().push(id),
                None => roots.push(id),
            }
        }

        let cmp_rows = |a_id: &RowId, b_id: &RowId| {
            let a = &snapshot.rows[a_id];
            let b = &snapshot.rows[b_id];
            a.sort_order
                .total_cmp(&b.sort_order)
                .then_with(|| a.id.cmp(&b.id))
        };
        roots.sort_by(cmp_rows);
        for kids in children_by_parent.values_mut() {
            kids.sort_by(cmp_rows);
        }

        Self {
            parents,
            children_by_parent,
            roots,
        }
    }

    fn ancestor_chain(&self, row_id: RowId) -> Vec<RowId> {
        let mut chain = Vec::new();
        let mut visited = HashSet::new();
        visited.insert(row_id);
        let mut curr = self.parents.get(&row_id).copied().flatten();
        while let Some(pid) = curr {
            if !visited.insert(pid) {
                break;
            }
            chain.push(pid);
            curr = self.parents.get(&pid).copied().flatten();
        }
        chain
    }

    /// Iterative, cycle-safe post-order DFS (all descendants before ancestors).
    fn post_order_row_ids(&self, rows: &HashMap<RowId, RowData>) -> Vec<RowId> {
        let mut out = Vec::with_capacity(rows.len());
        let mut visited = HashSet::with_capacity(rows.len());
        let mut stack: Vec<(RowId, bool)> = Vec::new();

        let traverse = |start_id: RowId,
                        children_by_parent: &HashMap<RowId, Vec<RowId>>,
                        visited: &mut HashSet<RowId>,
                        stack: &mut Vec<(RowId, bool)>,
                        out: &mut Vec<RowId>| {
            if !visited.insert(start_id) {
                return;
            }
            stack.push((start_id, false));
            while let Some((curr_id, expanded)) = stack.pop() {
                if expanded {
                    out.push(curr_id);
                    continue;
                }
                stack.push((curr_id, true));
                if let Some(kids) = children_by_parent.get(&curr_id) {
                    for &cid in kids.iter().rev() {
                        if visited.insert(cid) {
                            stack.push((cid, false));
                        }
                    }
                }
            }
        };

        for &rid in &self.roots {
            traverse(rid, &self.children_by_parent, &mut visited, &mut stack, &mut out);
        }
        if visited.len() < rows.len() {
            let mut remaining: Vec<RowId> = rows
                .keys()
                .copied()
                .filter(|id| !visited.contains(id))
                .collect();
            remaining.sort_unstable();
            for rid in remaining {
                traverse(rid, &self.children_by_parent, &mut visited, &mut stack, &mut out);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DescendantEntry {
    row_id: RowId,
    depth: usize,
    is_leaf: bool,
}

/// Collect all descendants of `root_id` in deterministic preorder DFS using an explicit stack.
/// Guards against dirty DB cycles and enforces `MAX_DESCENDANT_DEPTH` and `MAX_DESCENDANTS_PER_ROW`.
fn collect_descendants(
    root_id: RowId,
    children_by_parent: &HashMap<RowId, Vec<RowId>>,
) -> std::result::Result<Vec<DescendantEntry>, FormulaError> {
    let Some(direct_children) = children_by_parent.get(&root_id) else {
        return Ok(Vec::new());
    };
    if direct_children.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    let mut visited = HashSet::new();
    visited.insert(root_id);
    let mut stack: Vec<(RowId, usize)> = Vec::with_capacity(direct_children.len());
    for &cid in direct_children.iter().rev() {
        if !visited.contains(&cid) {
            stack.push((cid, 1));
        }
    }

    while let Some((curr_id, depth)) = stack.pop() {
        if !visited.insert(curr_id) {
            continue;
        }
        if depth > MAX_DESCENDANT_DEPTH {
            return Err(FormulaError::Runtime(format!(
                "descendants limit exceeded: depth > {MAX_DESCENDANT_DEPTH} for row {root_id}; use `children` for bottom-up level-by-level rollup instead"
            )));
        }
        if out.len() >= MAX_DESCENDANTS_PER_ROW {
            return Err(FormulaError::Runtime(format!(
                "descendants limit exceeded: count > {MAX_DESCENDANTS_PER_ROW} for row {root_id}; use `children` for bottom-up level-by-level rollup instead"
            )));
        }
        let kids = children_by_parent.get(&curr_id);
        let is_leaf = kids.is_none_or(|c| c.is_empty());
        out.push(DescendantEntry {
            row_id: curr_id,
            depth,
            is_leaf,
        });
        if let Some(kids) = kids {
            for &kid in kids.iter().rev() {
                if !visited.contains(&kid) {
                    stack.push((kid, depth + 1));
                }
            }
        }
    }

    Ok(out)
}

struct EvalBatchRequest {
    schema: TableSchema,
    plan: FormulaPlan,
    /// Raw rows indexed by RowId
    rows: HashMap<RowId, HashMap<String, CellValue>>,
    /// Existing computed values (used for incremental recalcs)
    existing_computed: HashMap<(RowId, ColId), CellValue>,
    /// Parent pointer for each row
    parents: HashMap<RowId, Option<RowId>>,
    /// Direct children for each row
    children_by_parent: HashMap<RowId, Vec<RowId>>,
    /// Rows to evaluate in bottom-up (post-order) sequence
    eval_row_order: Vec<RowId>,
    refs: Arc<RefTableIndex>,
    clock: FormulaClock,
    cell_timeout_ms: u64,
    batch_timeout_ms: u64,
    reply: mpsc::Sender<Result<HashMap<(RowId, ColId), CellValue>>>,
}

struct EvalDefaultFormulaRequest {
    column_name: String,
    col_type: ColType,
    options: ColumnOptions,
    expr: String,
    clock: FormulaClock,
    cell_timeout_ms: u64,
    reply: mpsc::Sender<Result<CellValue>>,
}

struct EvalTriggerFormulaRequest {
    column_name: String,
    col_type: ColType,
    options: ColumnOptions,
    expr: String,
    row: BTreeMap<String, CellValue>,
    old: Option<BTreeMap<String, CellValue>>,
    value: CellValue,
    clock: FormulaClock,
    cell_timeout_ms: u64,
    reply: mpsc::Sender<Result<TriggerEvalOutcome>>,
}

struct EvalFilterFormulaRequest {
    schema: TableSchema,
    rows: HashMap<RowId, HashMap<String, CellValue>>,
    computed: HashMap<(RowId, ColId), CellValue>,
    row_order: Vec<RowId>,
    expr: String,
    clock: FormulaClock,
    cell_timeout_ms: u64,
    batch_timeout_ms: u64,
    reply: mpsc::Sender<Result<EvaluateFilterFormulaResult>>,
}

struct SyntaxCheckRequest {
    expr: String,
    reply: mpsc::Sender<std::result::Result<(), String>>,
}

type ComputedMap = HashMap<(RowId, ColId), CellValue>;
type EvalBatchReply = mpsc::Sender<Result<ComputedMap>>;

enum WorkerJob {
    EvalBatch(Box<EvalBatchRequest>),
    EvalDefaultFormula(Box<EvalDefaultFormulaRequest>),
    EvalTriggerFormula(Box<EvalTriggerFormulaRequest>),
    EvalFilterFormula(Box<EvalFilterFormulaRequest>),
    CheckSyntax(SyntaxCheckRequest),
}

/// Dedicated single-thread QuickJS worker wrapped behind a cheap-to-clone handle.
#[derive(Clone)]
pub struct FormulaEngine {
    tx: SyncSender<WorkerJob>,
    cell_timeout_ms: u64,
    batch_timeout_ms: u64,
}

impl Default for FormulaEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FormulaEngine {
    pub fn new() -> Self {
        Self::with_timeouts(DEFAULT_CELL_TIMEOUT_MS, DEFAULT_BATCH_TIMEOUT_MS)
    }

    pub fn with_timeouts(cell_timeout_ms: u64, batch_timeout_ms: u64) -> Self {
        let (tx, rx) = mpsc::sync_channel::<WorkerJob>(64);
        thread::Builder::new()
            .name("teabloom-quickjs".to_string())
            .spawn(move || run_quickjs_worker(rx))
            .expect("failed to spawn QuickJS formula worker thread");
        Self {
            tx,
            cell_timeout_ms,
            batch_timeout_ms,
        }
    }

    /// Check JS syntax of a formula expression without running it.
    pub fn check_syntax(&self, expr: &str) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerJob::CheckSyntax(SyntaxCheckRequest {
                expr: expr.to_string(),
                reply: reply_tx,
            }))
            .map_err(|_| CoreError::FormulaError {
                column: "<syntax>".to_string(),
                detail: "QuickJS worker thread terminated".to_string(),
            })?;
        match reply_rx.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(CoreError::FormulaError {
                column: "<syntax>".to_string(),
                detail: msg,
            }),
            Err(_) => Err(CoreError::FormulaError {
                column: "<syntax>".to_string(),
                detail: "QuickJS worker failed to respond".to_string(),
            }),
        }
    }

    /// Evaluate all formula columns across the entire snapshot using the current local clock.
    /// Zero-cost short-circuit when the table has no formula columns.
    pub fn evaluate_snapshot(
        &self,
        snapshot: &mut TableSnapshot,
        refs: &RefTableIndex,
    ) -> Result<()> {
        self.evaluate_snapshot_with_clock(snapshot, refs, &FormulaClock::now())
    }

    /// Evaluate all formula columns across the entire snapshot using an explicit [`FormulaClock`].
    pub fn evaluate_snapshot_with_clock(
        &self,
        snapshot: &mut TableSnapshot,
        refs: &RefTableIndex,
        clock: &FormulaClock,
    ) -> Result<()> {
        if !snapshot.schema.has_formula_columns() {
            snapshot.computed.clear();
            return Ok(());
        }
        let plan = FormulaPlan::build(&snapshot.schema)?;
        if plan.ordered.is_empty() {
            snapshot.computed.clear();
            return Ok(());
        }

        let logical_tree = LogicalTree::from_snapshot(snapshot);
        let eval_order = logical_tree.post_order_row_ids(&snapshot.rows);
        let computed = self.run_eval_job(
            snapshot,
            plan,
            logical_tree,
            eval_order,
            HashMap::new(),
            refs,
            clock.clone(),
        )?;
        snapshot.computed = computed;
        // Re-apply sort/filter if sorting or filtering touches formula values.
        if snapshot.sorts.iter().any(|s| {
            s.direction != crate::model::SortDirection::None
                && snapshot
                    .schema
                    .column_by_name(&s.column_name)
                    .is_some_and(|c| c.is_formula)
        }) || !snapshot.filter_query.trim().is_empty()
        {
            snapshot.rebuild_index();
        }
        Ok(())
    }

    /// Incrementally recompute formula values for `changed_row_ids` and their ancestor chains
    /// (`O(depth)` for tree-aggregating formulas).
    pub fn recompute_incremental(
        &self,
        snapshot: &mut TableSnapshot,
        changed_row_ids: &[RowId],
        refs: &RefTableIndex,
    ) -> Result<()> {
        self.recompute_incremental_with_clock(snapshot, changed_row_ids, refs, &FormulaClock::now())
    }

    /// Incrementally recompute formula values with an explicit [`FormulaClock`].
    pub fn recompute_incremental_with_clock(
        &self,
        snapshot: &mut TableSnapshot,
        changed_row_ids: &[RowId],
        refs: &RefTableIndex,
        clock: &FormulaClock,
    ) -> Result<()> {
        if !snapshot.schema.has_formula_columns() || changed_row_ids.is_empty() {
            return Ok(());
        }
        let plan = FormulaPlan::build(&snapshot.schema)?;
        if plan.ordered.is_empty() {
            return Ok(());
        }

        let logical_tree = LogicalTree::from_snapshot(snapshot);

        // Collect target rows + all ancestors so bottom-up tree rollups stay consistent.
        let mut dirty_set: HashSet<RowId> = HashSet::new();
        for &rid in changed_row_ids {
            if snapshot.rows.contains_key(&rid) {
                dirty_set.insert(rid);
                for anc in logical_tree.ancestor_chain(rid) {
                    dirty_set.insert(anc);
                }
            }
        }
        if dirty_set.is_empty() {
            return Ok(());
        }

        // Filter post-order sequence to only dirty rows (guarantees children before ancestors).
        let eval_order: Vec<RowId> = logical_tree
            .post_order_row_ids(&snapshot.rows)
            .into_iter()
            .filter(|id| dirty_set.contains(id))
            .collect();

        let patch = self.run_eval_job(
            snapshot,
            plan,
            logical_tree,
            eval_order,
            snapshot.computed.clone(),
            refs,
            clock.clone(),
        )?;
        for (k, v) in patch {
            snapshot.computed.insert(k, v);
        }

        if snapshot.sorts.iter().any(|s| {
            s.direction != crate::model::SortDirection::None
                && snapshot
                    .schema
                    .column_by_name(&s.column_name)
                    .is_some_and(|c| c.is_formula)
        }) || !snapshot.filter_query.trim().is_empty()
        {
            snapshot.rebuild_index();
        }
        Ok(())
    }

    /// Validate and evaluate a column `default_formula` expression via QuickJS using an explicit
    /// [`FormulaClock`], coercing and validating the result against `col_type` and `options`.
    pub fn evaluate_default_formula(
        &self,
        column_name: &str,
        col_type: ColType,
        options: &ColumnOptions,
        expr: &str,
        clock: &FormulaClock,
    ) -> Result<CellValue> {
        validate_default_formula_static(column_name, col_type, expr)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerJob::EvalDefaultFormula(Box::new(
                EvalDefaultFormulaRequest {
                    column_name: column_name.to_string(),
                    col_type,
                    options: options.clone(),
                    expr: expr.trim().to_string(),
                    clock: clock.clone(),
                    cell_timeout_ms: self.cell_timeout_ms,
                    reply: reply_tx,
                },
            )))
            .map_err(|_| CoreError::FormulaError {
                column: column_name.to_string(),
                detail: "QuickJS worker thread terminated".to_string(),
            })?;
        reply_rx.recv().map_err(|_| CoreError::FormulaError {
            column: column_name.to_string(),
            detail: "QuickJS worker failed to respond".to_string(),
        })?
    }

    /// Validate a column `default_formula` expression against `col_type` and `options` using the
    /// current local clock (or explicit `clock`), returning the preview [`CellValue`].
    pub fn validate_default_formula(
        &self,
        column_name: &str,
        col_type: ColType,
        options: &ColumnOptions,
        expr: &str,
    ) -> Result<CellValue> {
        self.evaluate_default_formula(column_name, col_type, options, expr, &FormulaClock::now())
    }

    /// Evaluate a single column's configured default (`default_formula` or static `default_value`)
    /// using an explicit [`FormulaClock`]. Runtime formula errors are logged and safely degraded
    /// to `None` (or legacy static `default_value` if present) so row creation is never blocked.
    pub fn evaluate_configured_column_default(
        &self,
        col: &ColumnSchema,
        clock: &FormulaClock,
    ) -> Option<CellValue> {
        if col.is_virtual() {
            return None;
        }
        if let Some(expr) = col
            .options
            .default_formula
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match self.evaluate_default_formula(
                &col.name,
                col.col_type,
                &col.options,
                expr,
                clock,
            ) {
                Ok(val) if !val.is_null() => return Some(val),
                Ok(_) => return None,
                Err(err) => {
                    tracing::warn!(
                        column = %col.name,
                        formula = %expr,
                        error = %err,
                        "default_formula evaluation failed at row creation; degrading safely"
                    );
                    if let Some(dv) = &col.options.default_value
                        && !dv.is_null()
                    {
                        return Some(dv.clone());
                    }
                    return None;
                }
            }
        }
        if let Some(dv) = &col.options.default_value
            && !dv.is_null()
        {
            return Some(dv.clone());
        }
        None
    }

    /// Populate omitted physical column keys in `values` with each column's configured default
    /// (`default_formula` via QuickJS or static `default_value`).
    ///
    /// Keys already present in `values` — including explicit [`CellValue::Null`] — are strictly
    /// preserved and never overwritten.
    pub fn apply_configured_column_defaults(
        &self,
        schema: &TableSchema,
        values: &mut BTreeMap<String, CellValue>,
        clock: &FormulaClock,
    ) {
        for col in &schema.columns {
            if col.is_virtual() || values.contains_key(&col.name) {
                continue;
            }
            if let Some(val) = self.evaluate_configured_column_default(col, clock) {
                values.insert(col.name.clone(), val);
            }
        }
    }

    /// Evaluate a single column `trigger_formula` via QuickJS using read-only `row`, `old`
    /// (`None` -> JS `null` on create), `value` (target column's previous value), and `clock`.
    ///
    /// Returns [`TriggerEvalOutcome::Keep`] when the formula evaluates to JavaScript `undefined`,
    /// or [`TriggerEvalOutcome::Set`] when it evaluates to `null` (clear) or a concrete value.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_trigger_formula(
        &self,
        column_name: &str,
        col_type: ColType,
        options: &ColumnOptions,
        expr: &str,
        row: &BTreeMap<String, CellValue>,
        old: Option<&BTreeMap<String, CellValue>>,
        value: &CellValue,
        clock: &FormulaClock,
    ) -> Result<TriggerEvalOutcome> {
        validate_trigger_formula_static(
            column_name,
            col_type,
            expr,
            &options.trigger_watch_columns,
        )?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerJob::EvalTriggerFormula(Box::new(
                EvalTriggerFormulaRequest {
                    column_name: column_name.to_string(),
                    col_type,
                    options: options.clone(),
                    expr: expr.trim().to_string(),
                    row: row.clone(),
                    old: old.cloned(),
                    value: value.clone(),
                    clock: clock.clone(),
                    cell_timeout_ms: self.cell_timeout_ms,
                    reply: reply_tx,
                },
            )))
            .map_err(|_| CoreError::FormulaError {
                column: column_name.to_string(),
                detail: "QuickJS worker thread terminated".to_string(),
            })?;
        reply_rx.recv().map_err(|_| CoreError::FormulaError {
            column: column_name.to_string(),
            detail: "QuickJS worker failed to respond".to_string(),
        })?
    }

    /// Evaluate a view/table `filter_formula` against every row in `snapshot` (whose formula
    /// columns must already be populated in `snapshot.computed`), returning matched row IDs and
    /// structured syntax/runtime diagnostics.
    pub fn evaluate_filter_formula(
        &self,
        snapshot: &TableSnapshot,
        expr: &str,
        clock: &FormulaClock,
    ) -> Result<EvaluateFilterFormulaResult> {
        let mut row_order: Vec<RowId> = snapshot.rows.keys().copied().collect();
        row_order.sort_unstable();
        let total_rows = row_order.len();
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return Ok(EvaluateFilterFormulaResult {
                matched_row_ids: row_order,
                total_rows,
                syntax_error: None,
                all_rows_errored: false,
                error_count: 0,
                first_error: None,
            });
        }
        if trimmed.len() > MAX_FILTER_FORMULA_LEN {
            return Ok(EvaluateFilterFormulaResult {
                matched_row_ids: Vec::new(),
                total_rows,
                syntax_error: Some(format!(
                    "Filter formula is too long ({} bytes, max {MAX_FILTER_FORMULA_LEN})",
                    trimmed.len()
                )),
                all_rows_errored: false,
                error_count: 0,
                first_error: None,
            });
        }

        let rows: HashMap<RowId, HashMap<String, CellValue>> = snapshot
            .rows
            .iter()
            .map(|(&id, row)| {
                let vals: HashMap<String, CellValue> = row
                    .values
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                (id, vals)
            })
            .collect();

        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerJob::EvalFilterFormula(Box::new(
                EvalFilterFormulaRequest {
                    schema: snapshot.schema.clone(),
                    rows,
                    computed: snapshot.computed.clone(),
                    row_order,
                    expr: trimmed.to_string(),
                    clock: clock.clone(),
                    cell_timeout_ms: self.cell_timeout_ms,
                    batch_timeout_ms: self.batch_timeout_ms,
                    reply: reply_tx,
                },
            )))
            .map_err(|_| CoreError::FormulaError {
                column: "<filter>".to_string(),
                detail: "QuickJS worker thread terminated".to_string(),
            })?;
        reply_rx.recv().map_err(|_| CoreError::FormulaError {
            column: "<filter>".to_string(),
            detail: "QuickJS worker failed to respond".to_string(),
        })?
    }

    /// Run one topological pass of `trigger_on_create` formulas on a newly created row (after
    /// `apply_configured_column_defaults`). Explicitly supplied keys in `explicit_keys` always win
    /// and are never overwritten.
    ///
    /// - Single-column runtime errors/timeouts degrade safely and return [`TriggerWarningKind::EvalFailed`].
    /// - `TriggerPlan::build` failure returns [`TriggerWarningKind::PlanBuildFailed`] without mutating `values`.
    /// - Exceeding [`MAX_TRIGGER_EVALS_PER_WRITE`] discards the **entire** batch of trigger results
    ///   for this row (no partial writes) and returns [`TriggerWarningKind::EvalLimitExceeded`].
    pub fn apply_trigger_formulas_for_create(
        &self,
        schema: &TableSchema,
        values: &mut BTreeMap<String, CellValue>,
        explicit_keys: &HashSet<String>,
        clock: &FormulaClock,
    ) -> Vec<TriggerWarning> {
        let mut warnings = Vec::new();
        let plan = match TriggerPlan::build(schema) {
            Ok(p) => p,
            Err(err) => {
                let msg = format!(
                    "failed to build TriggerPlan on table `{}` during create: {err}",
                    schema.name
                );
                tracing::warn!(
                    table = %schema.name,
                    error = %err,
                    "failed to build TriggerPlan during row create; skipping triggers"
                );
                warnings.push(TriggerWarning {
                    kind: TriggerWarningKind::PlanBuildFailed,
                    column: None,
                    row_id: None,
                    message: msg,
                });
                return warnings;
            }
        };
        if plan.ordered.is_empty() {
            return warnings;
        }

        let mut current_row = BTreeMap::new();
        for col in &schema.columns {
            if col.is_virtual() {
                continue;
            }
            let val = values.get(&col.name).cloned().unwrap_or(CellValue::Null);
            current_row.insert(col.name.clone(), val);
        }

        let mut staged_writes: BTreeMap<String, CellValue> = BTreeMap::new();
        let mut eval_count = 0usize;
        for col_plan in &plan.ordered {
            if !col_plan.trigger_on_create || explicit_keys.contains(&col_plan.name) {
                continue;
            }
            if eval_count >= MAX_TRIGGER_EVALS_PER_WRITE {
                let msg = format!(
                    "trigger evaluation limit ({MAX_TRIGGER_EVALS_PER_WRITE}) exceeded on table `{}` during create; discarded all {} staged trigger write(s)",
                    schema.name,
                    staged_writes.len()
                );
                tracing::warn!(
                    table = %schema.name,
                    limit = MAX_TRIGGER_EVALS_PER_WRITE,
                    discarded_columns = staged_writes.len(),
                    "trigger eval limit exceeded during create; aborting trigger batch"
                );
                warnings.push(TriggerWarning {
                    kind: TriggerWarningKind::EvalLimitExceeded,
                    column: Some(col_plan.name.clone()),
                    row_id: None,
                    message: msg,
                });
                return warnings;
            }
            let cur_val = current_row
                .get(&col_plan.name)
                .cloned()
                .unwrap_or(CellValue::Null);
            eval_count += 1;
            match self.evaluate_trigger_formula(
                &col_plan.name,
                col_plan.col_type,
                &col_plan.options,
                &col_plan.expr,
                &current_row,
                None,
                &cur_val,
                clock,
            ) {
                Ok(TriggerEvalOutcome::Keep) => {}
                Ok(TriggerEvalOutcome::Set(new_val)) => {
                    if new_val != cur_val {
                        current_row.insert(col_plan.name.clone(), new_val.clone());
                        staged_writes.insert(col_plan.name.clone(), new_val);
                    }
                }
                Err(err) => {
                    let msg = format!(
                        "trigger_formula on column `{}` failed during create: {err}",
                        col_plan.name
                    );
                    tracing::warn!(
                        table = %schema.name,
                        column = %col_plan.name,
                        formula = %col_plan.expr,
                        error = %err,
                        "trigger_formula evaluation failed during row create; degrading safely"
                    );
                    warnings.push(TriggerWarning {
                        kind: TriggerWarningKind::EvalFailed,
                        column: Some(col_plan.name.clone()),
                        row_id: None,
                        message: msg,
                    });
                }
            }
        }

        for (col_name, new_val) in staged_writes {
            values.insert(col_name, new_val);
        }
        warnings
    }

    /// Run one topological pass of `trigger_formula` evaluations on an updated row.
    ///
    /// - `old_row` holds the pre-update physical column values.
    /// - `effective_patch` starts with the explicit user patch and receives any triggered writes.
    /// - Keys in `explicit_keys` always win and are never overwritten by triggers.
    /// - Single-column runtime errors/timeouts degrade safely and return [`TriggerWarningKind::EvalFailed`].
    /// - `TriggerPlan::build` failure returns [`TriggerWarningKind::PlanBuildFailed`] without mutating `effective_patch`.
    /// - Exceeding [`MAX_TRIGGER_EVALS_PER_WRITE`] discards the **entire** batch of trigger results
    ///   for this row (no partial writes) and returns [`TriggerWarningKind::EvalLimitExceeded`].
    pub fn apply_trigger_formulas_for_update(
        &self,
        schema: &TableSchema,
        old_row: &BTreeMap<String, CellValue>,
        effective_patch: &mut BTreeMap<String, CellValue>,
        explicit_keys: &HashSet<String>,
        clock: &FormulaClock,
    ) -> Vec<TriggerWarning> {
        let mut warnings = Vec::new();
        let plan = match TriggerPlan::build(schema) {
            Ok(p) => p,
            Err(err) => {
                let msg = format!(
                    "failed to build TriggerPlan on table `{}` during update: {err}",
                    schema.name
                );
                tracing::warn!(
                    table = %schema.name,
                    error = %err,
                    "failed to build TriggerPlan during row update; skipping triggers"
                );
                warnings.push(TriggerWarning {
                    kind: TriggerWarningKind::PlanBuildFailed,
                    column: None,
                    row_id: None,
                    message: msg,
                });
                return warnings;
            }
        };
        if plan.ordered.is_empty() {
            return warnings;
        }

        let mut old_physical = BTreeMap::new();
        for col in &schema.columns {
            if col.is_virtual() {
                continue;
            }
            let val = old_row.get(&col.name).cloned().unwrap_or(CellValue::Null);
            old_physical.insert(col.name.clone(), val);
        }

        let mut current_row = old_physical.clone();
        let mut changed_cols: HashSet<String> = HashSet::new();
        for (col_name, new_val) in effective_patch.iter() {
            if let Some(old_val) = old_physical.get(col_name) {
                current_row.insert(col_name.clone(), new_val.clone());
                if new_val != old_val {
                    changed_cols.insert(col_name.clone());
                }
            }
        }
        if changed_cols.is_empty() {
            return warnings;
        }

        let mut staged_writes: BTreeMap<String, CellValue> = BTreeMap::new();
        let mut eval_count = 0usize;
        for col_plan in &plan.ordered {
            if explicit_keys.contains(&col_plan.name) {
                continue;
            }
            if !col_plan
                .watch_columns
                .iter()
                .any(|w| changed_cols.contains(w))
            {
                continue;
            }
            if eval_count >= MAX_TRIGGER_EVALS_PER_WRITE {
                let msg = format!(
                    "trigger evaluation limit ({MAX_TRIGGER_EVALS_PER_WRITE}) exceeded on table `{}` during update; discarded all {} staged trigger write(s)",
                    schema.name,
                    staged_writes.len()
                );
                tracing::warn!(
                    table = %schema.name,
                    limit = MAX_TRIGGER_EVALS_PER_WRITE,
                    discarded_columns = staged_writes.len(),
                    "trigger eval limit exceeded during update; aborting trigger batch"
                );
                warnings.push(TriggerWarning {
                    kind: TriggerWarningKind::EvalLimitExceeded,
                    column: Some(col_plan.name.clone()),
                    row_id: None,
                    message: msg,
                });
                return warnings;
            }
            let old_val = old_physical
                .get(&col_plan.name)
                .cloned()
                .unwrap_or(CellValue::Null);
            eval_count += 1;
            match self.evaluate_trigger_formula(
                &col_plan.name,
                col_plan.col_type,
                &col_plan.options,
                &col_plan.expr,
                &current_row,
                Some(&old_physical),
                &old_val,
                clock,
            ) {
                Ok(TriggerEvalOutcome::Keep) => {}
                Ok(TriggerEvalOutcome::Set(new_val)) => {
                    if new_val != old_val {
                        current_row.insert(col_plan.name.clone(), new_val.clone());
                        staged_writes.insert(col_plan.name.clone(), new_val);
                        changed_cols.insert(col_plan.name.clone());
                    }
                }
                Err(err) => {
                    let msg = format!(
                        "trigger_formula on column `{}` failed during update: {err}",
                        col_plan.name
                    );
                    tracing::warn!(
                        table = %schema.name,
                        column = %col_plan.name,
                        formula = %col_plan.expr,
                        error = %err,
                        "trigger_formula evaluation failed during row update; degrading safely"
                    );
                    warnings.push(TriggerWarning {
                        kind: TriggerWarningKind::EvalFailed,
                        column: Some(col_plan.name.clone()),
                        row_id: None,
                        message: msg,
                    });
                }
            }
        }

        for (col_name, new_val) in staged_writes {
            effective_patch.insert(col_name, new_val);
        }
        warnings
    }

    /// Validate syntax, check DAG acyclicity, and dry-run a candidate formula column on sample rows.
    pub fn validate_and_dry_run(
        &self,
        schema: &TableSchema,
        candidate: &ColumnSchema,
        snapshot: &TableSnapshot,
        refs: &RefTableIndex,
        sample_limit: usize,
    ) -> Result<Vec<(RowId, CellValue)>> {
        let expr = candidate
            .formula_expr
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string();
        if expr.is_empty() {
            return Err(CoreError::FormulaError {
                column: candidate.name.clone(),
                detail: "formula_expr cannot be empty".to_string(),
            });
        }

        self.check_syntax(&expr)?;

        let mut test_schema = schema.clone();
        if let Some(existing) = test_schema
            .columns
            .iter_mut()
            .find(|c| c.name == candidate.name)
        {
            *existing = candidate.clone();
        } else {
            test_schema.columns.push(candidate.clone());
        }

        // Verify DAG has no cycles.
        let _plan = FormulaPlan::build(&test_schema)?;

        // Dry-run on a copy of the snapshot (or subset if huge).
        let mut dry_snap = snapshot.clone();
        dry_snap.schema = test_schema;
        self.evaluate_snapshot(&mut dry_snap, refs)?;

        let mut samples = Vec::new();
        for vr in dry_snap.tree.visible_rows.iter().take(sample_limit) {
            let val = dry_snap
                .computed
                .get(&(vr.row_id, candidate.id))
                .cloned()
                .unwrap_or(CellValue::Null);
            samples.push((vr.row_id, val));
        }
        Ok(samples)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_eval_job(
        &self,
        snapshot: &TableSnapshot,
        plan: FormulaPlan,
        logical_tree: LogicalTree,
        eval_row_order: Vec<RowId>,
        existing_computed: HashMap<(RowId, ColId), CellValue>,
        refs: &RefTableIndex,
        clock: FormulaClock,
    ) -> Result<HashMap<(RowId, ColId), CellValue>> {
        let mut rows = HashMap::with_capacity(snapshot.rows.len());
        for (&id, row) in &snapshot.rows {
            let mut vals = HashMap::with_capacity(row.values.len() + 1);
            vals.insert("id".to_string(), CellValue::Integer(id));
            for (k, v) in &row.values {
                vals.insert(k.clone(), v.clone());
            }
            rows.insert(id, vals);
        }

        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerJob::EvalBatch(Box::new(EvalBatchRequest {
                schema: snapshot.schema.clone(),
                plan,
                rows,
                existing_computed,
                parents: logical_tree.parents,
                children_by_parent: logical_tree.children_by_parent,
                eval_row_order,
                refs: Arc::new(refs.clone()),
                clock,
                cell_timeout_ms: self.cell_timeout_ms,
                batch_timeout_ms: self.batch_timeout_ms,
                reply: reply_tx,
            })))
            .map_err(|_| CoreError::FormulaError {
                column: "<worker>".to_string(),
                detail: "QuickJS worker thread terminated".to_string(),
            })?;

        reply_rx.recv().map_err(|_| CoreError::FormulaError {
            column: "<worker>".to_string(),
            detail: "QuickJS worker failed to return evaluation results".to_string(),
        })?
    }
}

struct WorkerState {
    epoch: Instant,
    deadline_ms: Arc<AtomicU64>,
    runtime: Runtime,
    context: JsContext,
}

impl WorkerState {
    fn new(epoch: Instant, deadline_ms: Arc<AtomicU64>) -> Self {
        let runtime = Runtime::new().expect("failed to initialize QuickJS Runtime");
        runtime.set_max_stack_size(QUICKJS_STACK_LIMIT_BYTES);
        runtime.set_memory_limit(QUICKJS_MEMORY_LIMIT_BYTES);

        let dl = deadline_ms.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            let limit = dl.load(AtomicOrdering::Relaxed);
            if limit == 0 {
                return false;
            }
            let now = epoch.elapsed().as_millis() as u64;
            now >= limit
        })));

        let context = JsContext::full(&runtime).expect("failed to initialize QuickJS Context");
        context.with(|ctx| {
            ctx.eval::<(), _>(HELPER_PRELUDE)
                .expect("failed to install Teabloom QuickJS helper prelude");
        });

        Self {
            epoch,
            deadline_ms,
            runtime,
            context,
        }
    }

    fn reset(&mut self) {
        self.deadline_ms.store(0, AtomicOrdering::Relaxed);
        *self = Self::new(self.epoch, self.deadline_ms.clone());
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }
    fn set_clock(&mut self, clock: &FormulaClock) -> std::result::Result<(), String> {
        self.deadline_ms.store(0, AtomicOrdering::Relaxed);
        let date_str = clock.local_date_string();
        let dt_str = clock.local_datetime.as_str();
        self.context.with(|ctx| {
            let set_fn: Function = ctx
                .globals()
                .get("__teabloom_set_clock")
                .map_err(|e| e.to_string())?;
            set_fn
                .call::<_, ()>((date_str.as_str(), dt_str))
                .catch(&ctx)
                .map_err(|e| format_caught_error(&e))
        })
    }

    fn clear_clock(&mut self) {
        self.deadline_ms.store(0, AtomicOrdering::Relaxed);
        self.context.with(|ctx| {
            if let Ok(clear_fn) = ctx.globals().get::<_, Function>("__teabloom_clear_clock") {
                let _ = clear_fn.call::<_, ()>(());
            }
        });
    }
}

fn run_quickjs_worker(rx: mpsc::Receiver<WorkerJob>) {
    let epoch = Instant::now();
    let deadline_ms = Arc::new(AtomicU64::new(0));
    let mut state = WorkerState::new(epoch, deadline_ms);

    while let Ok(job) = rx.recv() {
        match job {
            WorkerJob::CheckSyntax(req) => {
                let res = check_syntax_in_worker(&mut state, &req.expr);
                let _ = req.reply.send(res);
            }
            WorkerJob::EvalBatch(req) => {
                let res = eval_batch_in_worker(&mut state, *req);
                let _ = res.1.send(res.0);
            }
            WorkerJob::EvalDefaultFormula(req) => {
                let res = eval_default_formula_in_worker(&mut state, *req);
                let _ = res.1.send(res.0);
            }
            WorkerJob::EvalTriggerFormula(req) => {
                let res = eval_trigger_formula_in_worker(&mut state, *req);
                let _ = res.1.send(res.0);
            }
            WorkerJob::EvalFilterFormula(req) => {
                let res = eval_filter_formula_in_worker(&mut state, *req);
                let _ = res.1.send(res.0);
            }
        }
    }
}

fn eval_filter_formula_in_worker(
    state: &mut WorkerState,
    req: EvalFilterFormulaRequest,
) -> (
    Result<EvaluateFilterFormulaResult>,
    mpsc::Sender<Result<EvaluateFilterFormulaResult>>,
) {
    let EvalFilterFormulaRequest {
        schema,
        rows,
        computed,
        row_order,
        expr,
        clock,
        cell_timeout_ms,
        batch_timeout_ms,
        reply,
    } = req;

    let total_rows = row_order.len();
    if let Err(msg) = state.set_clock(&clock) {
        return (
            Err(CoreError::FormulaError {
                column: "<filter>".to_string(),
                detail: msg,
            }),
            reply,
        );
    }

    // Compile once before iterating rows so syntax errors report immediately (even on 0-row tables).
    let compile_res: std::result::Result<(), String> = state.context.with(|ctx| {
        state.deadline_ms.store(0, AtomicOrdering::Relaxed);
        let compile_fn: Function = ctx
            .globals()
            .get("__teabloom_compile_filter")
            .map_err(|e| e.to_string())?;
        let compiled = compile_fn
            .call::<_, Function>((expr.as_str(),))
            .catch(&ctx)
            .map_err(|e| format_caught_error(&e))?;
        ctx.globals()
            .set("__teabloom_curr_filter_fn", compiled)
            .map_err(|e| e.to_string())?;
        Ok(())
    });

    if let Err(syntax_err) = compile_res {
        state.clear_clock();
        return (
            Ok(EvaluateFilterFormulaResult {
                matched_row_ids: Vec::new(),
                total_rows,
                syntax_error: Some(syntax_err),
                all_rows_errored: false,
                error_count: 0,
                first_error: None,
            }),
            reply,
        );
    }

    let mut matched_row_ids: Vec<RowId> = Vec::new();
    let mut error_count: usize = 0;
    let mut first_error: Option<FilterFormulaErrorSample> = None;
    let mut needs_runtime_reset = false;
    let batch_start = Instant::now();

    for &row_id in &row_order {
        if batch_start.elapsed() > Duration::from_millis(batch_timeout_ms) {
            error_count += 1;
            if first_error.is_none() {
                first_error = Some(FilterFormulaErrorSample {
                    row_id,
                    message: "Filter formula batch execution timed out".to_string(),
                });
            }
            continue;
        }

        if needs_runtime_reset {
            state.reset();
            let _ = state.set_clock(&clock);
            needs_runtime_reset = false;
            let recompile = state.context.with(|ctx| {
                let compile_fn: Function = ctx.globals().get("__teabloom_compile_filter").ok()?;
                let compiled = compile_fn.call::<_, Function>((expr.as_str(),)).ok()?;
                ctx.globals()
                    .set("__teabloom_curr_filter_fn", compiled)
                    .ok()?;
                Some(())
            });
            if recompile.is_none() {
                error_count += 1;
                if first_error.is_none() {
                    first_error = Some(FilterFormulaErrorSample {
                        row_id,
                        message: "Out of memory while resetting QuickJS runtime".to_string(),
                    });
                }
                continue;
            }
        }

        let eval_res: std::result::Result<bool, (String, bool)> = state.context.with(|ctx| {
            state.deadline_ms.store(0, AtomicOrdering::Relaxed);
            let js_row = build_row_js_object(&ctx, row_id, &rows, &computed, &schema, None)
                .map_err(|e| (e, false))?;
            let freeze_fn: Function = ctx
                .globals()
                .get("__teabloom_freeze")
                .map_err(|e| (e.to_string(), false))?;
            let frozen_row: JsValue = freeze_fn
                .call((js_row,))
                .map_err(|e| (e.to_string(), false))?;
            let func: Function = ctx
                .globals()
                .get("__teabloom_curr_filter_fn")
                .map_err(|e| (e.to_string(), false))?;

            let deadline = state.now_ms().saturating_add(cell_timeout_ms).max(1);
            state.deadline_ms.store(deadline, AtomicOrdering::Relaxed);
            let call_result = func.call::<_, bool>((frozen_row,)).catch(&ctx);
            let timed_out = state.now_ms() >= deadline;
            state.deadline_ms.store(0, AtomicOrdering::Relaxed);

            match call_result {
                Ok(matched) => Ok(matched),
                Err(caught) => {
                    let msg = format_caught_error(&caught);
                    let lower = msg.to_lowercase();
                    if timed_out || lower.contains("interrupted") {
                        Err(("Filter formula execution timed out".to_string(), false))
                    } else if lower.contains("out of memory") {
                        Err(("Filter formula exceeded memory limit".to_string(), true))
                    } else {
                        Err((msg, false))
                    }
                }
            }
        });

        match eval_res {
            Ok(true) => matched_row_ids.push(row_id),
            Ok(false) => {}
            Err((msg, reset_needed)) => {
                if reset_needed {
                    needs_runtime_reset = true;
                }
                error_count += 1;
                if first_error.is_none() {
                    first_error = Some(FilterFormulaErrorSample {
                        row_id,
                        message: msg,
                    });
                }
            }
        }
    }

    state.deadline_ms.store(0, AtomicOrdering::Relaxed);
    if !needs_runtime_reset {
        let _ = state.context.with(|ctx| {
            ctx.eval::<(), _>("globalThis.__teabloom_curr_filter_fn = null;")
        });
    } else {
        state.reset();
    }
    state.runtime.run_gc();
    state.clear_clock();

    let all_rows_errored = total_rows > 0 && error_count == total_rows;
    if all_rows_errored {
        matched_row_ids.clear();
    }

    (
        Ok(EvaluateFilterFormulaResult {
            matched_row_ids,
            total_rows,
            syntax_error: None,
            all_rows_errored,
            error_count,
            first_error,
        }),
        reply,
    )
}

#[derive(Debug)]
enum DefaultJsValue {
    Undefined,
    Null,
    Bool(bool),
    Integer(i64),
    Number(f64),
    String(String),
    Array(Vec<DefaultJsValue>),
    Object,
    InvalidNumber,
}

fn extract_default_js_value(val: JsValue<'_>) -> std::result::Result<DefaultJsValue, String> {
    if val.is_undefined() {
        return Ok(DefaultJsValue::Undefined);
    }
    if val.is_null() {
        return Ok(DefaultJsValue::Null);
    }
    if let Some(b) = val.as_bool() {
        return Ok(DefaultJsValue::Bool(b));
    }
    if let Some(i) = val.as_int() {
        return Ok(DefaultJsValue::Integer(i as i64));
    }
    if let Some(f) = val.as_float() {
        if !f.is_finite() {
            return Ok(DefaultJsValue::InvalidNumber);
        }
        if f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 {
            return Ok(DefaultJsValue::Integer(f as i64));
        }
        return Ok(DefaultJsValue::Number(f));
    }
    if let Some(s) = val.as_string() {
        return s
            .to_string()
            .map(DefaultJsValue::String)
            .map_err(|e| e.to_string());
    }
    if let Some(arr) = val.as_array() {
        let mut items = Vec::with_capacity(arr.len());
        for idx in 0..arr.len() {
            let elem: JsValue = arr.get(idx).map_err(|e| e.to_string())?;
            items.push(extract_default_js_value(elem)?);
        }
        return Ok(DefaultJsValue::Array(items));
    }
    if val.is_object() {
        return Ok(DefaultJsValue::Object);
    }
    Ok(DefaultJsValue::Null)
}

fn parse_strict_date_or_rfc3339(raw: &str) -> Option<NaiveDate> {
    let trimmed = raw.trim();
    if trimmed.len() == 10 {
        return NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").ok();
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.date_naive())
}

fn coerce_default_js_value(
    column_name: &str,
    col_type: ColType,
    options: &ColumnOptions,
    val: DefaultJsValue,
) -> Result<CellValue> {
    match val {
        DefaultJsValue::Undefined | DefaultJsValue::Null => return Ok(CellValue::Null),
        DefaultJsValue::InvalidNumber => {
            return Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: col_type.as_str().to_string(),
                detail: "formula evaluated to NaN or Infinity".to_string(),
            });
        }
        _ => {}
    }

    match col_type {
        ColType::Date => match val {
            DefaultJsValue::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    Ok(CellValue::Null)
                } else if let Some(d) = parse_strict_date_or_rfc3339(trimmed) {
                    Ok(CellValue::Date(d))
                } else {
                    Err(CoreError::InvalidValue {
                        column: column_name.to_string(),
                        expected: "YYYY-MM-DD".to_string(),
                        detail: format!(
                            "formula evaluated to `{s}`, which is not a valid YYYY-MM-DD date"
                        ),
                    })
                }
            }
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "date (YYYY-MM-DD)".to_string(),
                detail: format!(
                    "formula evaluated to incompatible value `{other:?}` for date column"
                ),
            }),
        },
        ColType::Integer => match val {
            DefaultJsValue::Integer(i) => Ok(CellValue::Integer(i)),
            DefaultJsValue::Number(n)
                if n.is_finite()
                    && n.fract() == 0.0
                    && n >= i64::MIN as f64
                    && n < (i64::MAX as f64) =>
            {
                Ok(CellValue::Integer(n as i64))
            }
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "integer".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected integer"),
            }),
        },
        ColType::Number => match val {
            DefaultJsValue::Integer(i) => Ok(CellValue::Number(i as f64)),
            DefaultJsValue::Number(n) if n.is_finite() => Ok(CellValue::Number(n)),
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "finite number".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected finite number"),
            }),
        },
        ColType::Boolean => match val {
            DefaultJsValue::Bool(b) => Ok(CellValue::Boolean(b)),
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "boolean".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected boolean"),
            }),
        },
        ColType::Url => match val {
            DefaultJsValue::String(s) => Ok(validate_and_normalize_url(column_name, &s)?
                .map(CellValue::Text)
                .unwrap_or(CellValue::Null)),
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "URL string".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected URL string"),
            }),
        },
        ColType::Text => match val {
            DefaultJsValue::String(s) => {
                if s.is_empty() {
                    Ok(CellValue::Null)
                } else {
                    Ok(CellValue::Text(s))
                }
            }
            DefaultJsValue::Integer(i) => Ok(CellValue::Text(i.to_string())),
            DefaultJsValue::Number(n) => Ok(CellValue::Text(CellValue::Number(n).display_string())),
            DefaultJsValue::Bool(b) => Ok(CellValue::Text(b.to_string())),
            DefaultJsValue::Array(_) | DefaultJsValue::Object => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "text".to_string(),
                detail: format!("formula evaluated to `{val:?}`, expected text"),
            }),
            DefaultJsValue::Undefined | DefaultJsValue::Null | DefaultJsValue::InvalidNumber => {
                unreachable!()
            }
        },
        ColType::SingleSelect => match val {
            DefaultJsValue::String(s) => {
                CellValue::parse_from_input(column_name, ColType::SingleSelect, &s, options)
            }
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "single_select choice string".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected string choice"),
            }),
        },
        ColType::MultiSelect => match val {
            DefaultJsValue::Array(items) => {
                let mut selected = Vec::new();
                for item in items {
                    let s = match item {
                        DefaultJsValue::String(s) => s.trim().to_string(),
                        other => {
                            return Err(CoreError::InvalidValue {
                                column: column_name.to_string(),
                                expected: "array of choice strings".to_string(),
                                detail: format!(
                                    "multi_select formula array element must be string, got `{other:?}`"
                                ),
                            });
                        }
                    };
                    if s.is_empty() {
                        continue;
                    }
                    if !options.choices.is_empty()
                        && !options.choices.iter().any(|c| c.value == s)
                    {
                        let valid = options
                            .choices
                            .iter()
                            .map(|c| c.value.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(CoreError::InvalidValue {
                            column: column_name.to_string(),
                            expected: format!("choices from [{valid}]"),
                            detail: format!("`{s}` is not a configured choice"),
                        });
                    }
                    if !selected.contains(&s) {
                        selected.push(s);
                    }
                }
                if selected.is_empty() {
                    Ok(CellValue::Null)
                } else {
                    Ok(CellValue::MultiSelect(selected))
                }
            }
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "array of choice strings".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected string array"),
            }),
        },
        ColType::Reference => match val {
            DefaultJsValue::Integer(i) => Ok(CellValue::Integer(i)),
            DefaultJsValue::Number(n)
                if n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 =>
            {
                Ok(CellValue::Integer(n as i64))
            }
            other => Err(CoreError::InvalidValue {
                column: column_name.to_string(),
                expected: "reference row ID integer or null".to_string(),
                detail: format!("formula evaluated to `{other:?}`, expected integer row ID"),
            }),
        },
        _ => Err(CoreError::InvalidValue {
            column: column_name.to_string(),
            expected: "column type supporting formula".to_string(),
            detail: format!(
                "formula is not supported on `{}` column `{column_name}`",
                col_type.as_str()
            ),
        }),
    }
}

fn eval_trigger_formula_in_worker(
    state: &mut WorkerState,
    req: EvalTriggerFormulaRequest,
) -> (
    Result<TriggerEvalOutcome>,
    mpsc::Sender<Result<TriggerEvalOutcome>>,
) {
    let EvalTriggerFormulaRequest {
        column_name,
        col_type,
        options,
        expr,
        row,
        old,
        value,
        clock,
        cell_timeout_ms,
        reply,
    } = req;

    if let Err(msg) = state.set_clock(&clock) {
        return (
            Err(CoreError::FormulaError {
                column: column_name,
                detail: msg,
            }),
            reply,
        );
    }

    let eval_res: std::result::Result<DefaultJsValue, (CoreError, bool)> = state.context.with(|ctx| {
        state.deadline_ms.store(0, AtomicOrdering::Relaxed);
        let compile_fn: Function = ctx
            .globals()
            .get("__teabloom_compile_trigger")
            .map_err(|e| {
                (
                    CoreError::FormulaError {
                        column: column_name.clone(),
                        detail: e.to_string(),
                    },
                    false,
                )
            })?;
        let compiled = compile_fn
            .call::<_, Function>((expr.as_str(),))
            .catch(&ctx)
            .map_err(|e| {
                (
                    CoreError::InvalidValue {
                        column: column_name.clone(),
                        expected: "valid JS trigger formula".to_string(),
                        detail: format_caught_error(&e),
                    },
                    false,
                )
            })?;

        let freeze_fn: Function = ctx.globals().get("__teabloom_freeze").map_err(|e| {
            (
                CoreError::FormulaError {
                    column: column_name.clone(),
                    detail: e.to_string(),
                },
                false,
            )
        })?;

        let build_frozen_map = |map: &BTreeMap<String, CellValue>| -> std::result::Result<JsValue<'_>, (CoreError, bool)> {
            let obj = Object::new(ctx.clone()).map_err(|e| {
                (
                    CoreError::FormulaError {
                        column: column_name.clone(),
                        detail: e.to_string(),
                    },
                    false,
                )
            })?;
            for (k, v) in map {
                let js_v = cell_to_js_value(&ctx, v).map_err(|e| {
                    (
                        CoreError::FormulaError {
                            column: column_name.clone(),
                            detail: e,
                        },
                        false,
                    )
                })?;
                obj.set(k.as_str(), js_v).map_err(|e| {
                    (
                        CoreError::FormulaError {
                            column: column_name.clone(),
                            detail: e.to_string(),
                        },
                        false,
                    )
                })?;
            }
            freeze_fn.call::<_, JsValue>((obj,)).map_err(|e| {
                (
                    CoreError::FormulaError {
                        column: column_name.clone(),
                        detail: e.to_string(),
                    },
                    false,
                )
            })
        };

        let js_row = build_frozen_map(&row)?;
        let js_old = match &old {
            Some(old_map) => build_frozen_map(old_map)?,
            None => JsValue::new_null(ctx.clone()),
        };
        let js_value = cell_to_js_value(&ctx, &value).map_err(|e| {
            (
                CoreError::FormulaError {
                    column: column_name.clone(),
                    detail: e,
                },
                false,
            )
        })?;

        let deadline = state.now_ms().saturating_add(cell_timeout_ms).max(1);
        state.deadline_ms.store(deadline, AtomicOrdering::Relaxed);
        let call_result = compiled
            .call::<_, JsValue>((js_row, js_old, js_value))
            .catch(&ctx);
        let timed_out = state.now_ms() >= deadline;
        state.deadline_ms.store(0, AtomicOrdering::Relaxed);

        match call_result {
            Ok(val) => extract_default_js_value(val).map_err(|e| {
                (
                    CoreError::InvalidValue {
                        column: column_name.clone(),
                        expected: col_type.as_str().to_string(),
                        detail: e,
                    },
                    false,
                )
            }),
            Err(caught) => {
                let msg = format_caught_error(&caught);
                let lower = msg.to_lowercase();
                if timed_out || lower.contains("interrupted") {
                    Err((
                        CoreError::FormulaError {
                            column: column_name.clone(),
                            detail: format!("trigger formula timed out (> {cell_timeout_ms}ms)"),
                        },
                        false,
                    ))
                } else if lower.contains("out of memory") {
                    Err((
                        CoreError::FormulaError {
                            column: column_name.clone(),
                            detail: "trigger formula exceeded memory limit".to_string(),
                        },
                        true,
                    ))
                } else {
                    Err((
                        CoreError::InvalidValue {
                            column: column_name.clone(),
                            expected: "valid JS trigger formula".to_string(),
                            detail: msg,
                        },
                        false,
                    ))
                }
            }
        }
    });

    match eval_res {
        Ok(DefaultJsValue::Undefined) => {
            state.clear_clock();
            state.runtime.run_gc();
            (Ok(TriggerEvalOutcome::Keep), reply)
        }
        Ok(js_val) => {
            state.clear_clock();
            state.runtime.run_gc();
            let coerced = coerce_default_js_value(&column_name, col_type, &options, js_val)
                .map(TriggerEvalOutcome::Set);
            (coerced, reply)
        }
        Err((err, reset_needed)) => {
            if reset_needed {
                state.reset();
            } else {
                state.clear_clock();
                state.runtime.run_gc();
            }
            (Err(err), reply)
        }
    }
}

fn eval_default_formula_in_worker(
    state: &mut WorkerState,
    req: EvalDefaultFormulaRequest,
) -> (Result<CellValue>, mpsc::Sender<Result<CellValue>>) {
    let EvalDefaultFormulaRequest {
        column_name,
        col_type,
        options,
        expr,
        clock,
        cell_timeout_ms,
        reply,
    } = req;

    if let Err(msg) = state.set_clock(&clock) {
        return (
            Err(CoreError::FormulaError {
                column: column_name,
                detail: msg,
            }),
            reply,
        );
    }

    let eval_res: std::result::Result<DefaultJsValue, (CoreError, bool)> = state.context.with(|ctx| {
        state.deadline_ms.store(0, AtomicOrdering::Relaxed);
        let compile_fn: Function = ctx.globals().get("__teabloom_compile_default").map_err(|e| {
            (
                CoreError::FormulaError {
                    column: column_name.clone(),
                    detail: e.to_string(),
                },
                false,
            )
        })?;
        let compiled = compile_fn
            .call::<_, Function>((expr.as_str(),))
            .catch(&ctx)
            .map_err(|e| {
                (
                    CoreError::InvalidValue {
                        column: column_name.clone(),
                        expected: "valid JS default formula".to_string(),
                        detail: format_caught_error(&e),
                    },
                    false,
                )
            })?;

        let deadline = state.now_ms().saturating_add(cell_timeout_ms).max(1);
        state.deadline_ms.store(deadline, AtomicOrdering::Relaxed);
        let call_result = compiled.call::<_, JsValue>(()).catch(&ctx);
        let timed_out = state.now_ms() >= deadline;
        state.deadline_ms.store(0, AtomicOrdering::Relaxed);

        match call_result {
            Ok(val) => extract_default_js_value(val).map_err(|e| {
                (
                    CoreError::InvalidValue {
                        column: column_name.clone(),
                        expected: col_type.as_str().to_string(),
                        detail: e,
                    },
                    false,
                )
            }),
            Err(caught) => {
                let msg = format_caught_error(&caught);
                let lower = msg.to_lowercase();
                if timed_out || lower.contains("interrupted") {
                    Err((
                        CoreError::FormulaError {
                            column: column_name.clone(),
                            detail: format!("default formula timed out (> {cell_timeout_ms}ms)"),
                        },
                        false,
                    ))
                } else if lower.contains("out of memory") {
                    Err((
                        CoreError::FormulaError {
                            column: column_name.clone(),
                            detail: "default formula exceeded memory limit".to_string(),
                        },
                        true,
                    ))
                } else {
                    Err((
                        CoreError::InvalidValue {
                            column: column_name.clone(),
                            expected: "valid JS default formula".to_string(),
                            detail: msg,
                        },
                        false,
                    ))
                }
            }
        }
    });

    match eval_res {
        Ok(js_val) => {
            state.clear_clock();
            state.runtime.run_gc();
            let coerced = coerce_default_js_value(&column_name, col_type, &options, js_val);
            (coerced, reply)
        }
        Err((err, reset_needed)) => {
            if reset_needed {
                state.reset();
            } else {
                state.clear_clock();
                state.runtime.run_gc();
            }
            (Err(err), reply)
        }
    }
}

fn check_syntax_in_worker(state: &mut WorkerState, expr: &str) -> std::result::Result<(), String> {
    state.deadline_ms.store(0, AtomicOrdering::Relaxed);
    let result = state.context.with(|ctx| {
        let compile_fn: Function = ctx
            .globals()
            .get("__teabloom_compile")
            .map_err(|e| e.to_string())?;
        compile_fn
            .call::<_, JsValue>((expr,))
            .catch(&ctx)
            .map(|_| ())
            .map_err(|e| format_caught_error(&e))
    });
    if result.is_err() {
        state.runtime.run_gc();
    }
    result
}

fn eval_batch_in_worker(
    state: &mut WorkerState,
    req: EvalBatchRequest,
) -> (Result<ComputedMap>, EvalBatchReply) {
    let EvalBatchRequest {
        schema,
        plan,
        rows,
        existing_computed,
        parents,
        children_by_parent,
        eval_row_order,
        refs,
        clock,
        cell_timeout_ms,
        batch_timeout_ms,
        reply,
    } = req;

    if let Err(msg) = state.set_clock(&clock) {
        return (
            Err(CoreError::FormulaError {
                column: "<clock>".to_string(),
                detail: msg,
            }),
            reply,
        );
    }

    let mut computed = existing_computed;
    let mut updated_entries: HashMap<(RowId, ColId), CellValue> =
        HashMap::with_capacity(eval_row_order.len() * plan.ordered.len());
    let batch_start = Instant::now();
    let mut needs_runtime_reset = false;

    let col_id_by_name: HashMap<&str, ColId> = schema
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c.id))
        .collect();
    let ref_columns: Vec<&ColumnSchema> = schema
        .columns
        .iter()
        .filter(|c| c.col_type == ColType::Reference)
        .collect();

    for col_plan in &plan.ordered {
        if needs_runtime_reset {
            state.reset();
            let _ = state.set_clock(&clock);
            needs_runtime_reset = false;
        }

        // Compile this formula column once for the whole batch.
        let compile_res: std::result::Result<(), FormulaError> = state.context.with(|ctx| {
            state.deadline_ms.store(0, AtomicOrdering::Relaxed);
            let compile_fn: Function = ctx
                .globals()
                .get("__teabloom_compile")
                .map_err(|e| FormulaError::Runtime(e.to_string()))?;
            let compiled = compile_fn
                .call::<_, Function>((col_plan.expr.as_str(),))
                .catch(&ctx)
                .map_err(|e| FormulaError::Syntax(format_caught_error(&e)))?;
            ctx.globals()
                .set("__teabloom_curr_fn", compiled)
                .map_err(|e| FormulaError::Runtime(e.to_string()))?;
            Ok(())
        });

        if let Err(err) = compile_res {
            for &rid in &eval_row_order {
                let val = CellValue::Error(err.clone());
                computed.insert((rid, col_plan.col_id), val.clone());
                updated_entries.insert((rid, col_plan.col_id), val);
            }
            continue;
        }

        let mut cached_descendant_rows: HashSet<RowId> = HashSet::new();
        let mut descendant_views_since_gc: usize = 0;
        if col_plan.deps.uses_descendants {
            state.deadline_ms.store(0, AtomicOrdering::Relaxed);
            let _ = state.context.with(|ctx| {
                ctx.eval::<(), _>("globalThis.__teabloom_row_cache = Object.create(null);")
            });
        }

        for &row_id in &eval_row_order {
            if batch_start.elapsed() > Duration::from_millis(batch_timeout_ms) {
                let val = CellValue::Error(FormulaError::Timeout);
                computed.insert((row_id, col_plan.col_id), val.clone());
                updated_entries.insert((row_id, col_plan.col_id), val);
                continue;
            }

            let descendant_entries: Vec<DescendantEntry> = if col_plan.deps.uses_descendants {
                match collect_descendants(row_id, &children_by_parent) {
                    Ok(entries) => entries,
                    Err(err) => {
                        let val = CellValue::Error(err);
                        computed.insert((row_id, col_plan.col_id), val.clone());
                        updated_entries.insert((row_id, col_plan.col_id), val);
                        continue;
                    }
                }
            } else {
                Vec::new()
            };

            if needs_runtime_reset {
                state.reset();
                let _ = state.set_clock(&clock);
                needs_runtime_reset = false;
                cached_descendant_rows.clear();
                descendant_views_since_gc = 0;
                let recompile = state.context.with(|ctx| {
                    let compile_fn: Function = ctx.globals().get("__teabloom_compile").ok()?;
                    let compiled = compile_fn
                        .call::<_, Function>((col_plan.expr.as_str(),))
                        .ok()?;
                    ctx.globals().set("__teabloom_curr_fn", compiled).ok()?;
                    if col_plan.deps.uses_descendants {
                        ctx.eval::<(), _>("globalThis.__teabloom_row_cache = Object.create(null);")
                            .ok()?;
                    }
                    Some(())
                });
                if recompile.is_none() {
                    let val = CellValue::Error(FormulaError::MemoryLimit);
                    computed.insert((row_id, col_plan.col_id), val.clone());
                    updated_entries.insert((row_id, col_plan.col_id), val);
                    continue;
                }
            }

            let mut newly_cached: Vec<RowId> = Vec::new();
            let eval_res = state.context.with(|ctx| -> std::result::Result<CellValue, (FormulaError, bool)> {
                state.deadline_ms.store(0, AtomicOrdering::Relaxed);

                let js_row = build_row_js_object(
                    &ctx,
                    row_id,
                    &rows,
                    &computed,
                    &schema,
                    None,
                )
                .map_err(|e| (FormulaError::Runtime(e), false))?;

                let js_children: JsValue = if col_plan.deps.uses_children {
                    let arr = rquickjs::Array::new(ctx.clone())
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    if let Some(kids) = children_by_parent.get(&row_id) {
                        for (idx, &cid) in kids.iter().enumerate() {
                            let child_obj = build_row_js_object(
                                &ctx,
                                cid,
                                &rows,
                                &computed,
                                &schema,
                                None,
                            )
                            .map_err(|e| (FormulaError::Runtime(e), false))?;
                            arr.set(idx, child_obj)
                                .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                        }
                    }
                    arr.into_value()
                } else {
                    rquickjs::Array::new(ctx.clone())
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?
                        .into_value()
                };

                let js_parent: JsValue = if col_plan.deps.uses_parent {
                    if let Some(Some(pid)) = parents.get(&row_id) {
                        build_row_js_object(
                            &ctx,
                            *pid,
                            &rows,
                            &computed,
                            &schema,
                            Some(&plan.tree_aggregating),
                        )
                        .map_err(|e| (FormulaError::Runtime(e), false))?
                        .into_value()
                    } else {
                        JsValue::new_null(ctx.clone())
                    }
                } else {
                    JsValue::new_null(ctx.clone())
                };

                let js_ref_fn: JsValue = if col_plan.deps.uses_ref {
                    let ref_map = Object::new(ctx.clone())
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    if let Some(row_vals) = rows.get(&row_id) {
                        for rcol in &ref_columns {
                            let target_obj: JsValue = if let Some(ref_table) =
                                rcol.options.ref_table.as_deref()
                                && let Some(target_id) =
                                    row_vals.get(&rcol.name).and_then(CellValue::as_row_id)
                                && let Some(target_row) =
                                    refs.tables.get(ref_table).and_then(|t| t.get(&target_id))
                            {
                                build_plain_map_js_object(&ctx, target_row)
                                    .map_err(|e| (FormulaError::Runtime(e), false))?
                                    .into_value()
                            } else {
                                JsValue::new_null(ctx.clone())
                            };
                            ref_map
                                .set(rcol.name.as_str(), target_obj)
                                .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                        }
                    }
                    let make_ref: Function = ctx
                        .globals()
                        .get("__teabloom_make_ref")
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    make_ref
                        .call::<_, JsValue>((ref_map,))
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?
                } else {
                    let make_ref: Function = ctx
                        .globals()
                        .get("__teabloom_make_ref")
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    make_ref
                        .call::<_, JsValue>((JsValue::new_null(ctx.clone()),))
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?
                };

                let js_descendants: JsValue = if descendant_entries.is_empty() {
                    ctx.globals()
                        .get("__teabloom_empty_arr")
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?
                } else {
                    let row_cache: Object = ctx
                        .globals()
                        .get("__teabloom_row_cache")
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    let freeze_fn: Function = ctx
                        .globals()
                        .get("__teabloom_freeze")
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    let wrap_fn: Function = ctx
                        .globals()
                        .get("__teabloom_wrap_descendant")
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    let arr = rquickjs::Array::new(ctx.clone())
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    for (idx, entry) in descendant_entries.iter().enumerate() {
                        let key = entry.row_id.to_string();
                        let cached_val: JsValue = row_cache
                            .get(key.as_str())
                            .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                        let base_val = if cached_val.is_undefined() {
                            let base_obj = build_row_js_object(
                                &ctx,
                                entry.row_id,
                                &rows,
                                &computed,
                                &schema,
                                None,
                            )
                            .map_err(|e| (FormulaError::Runtime(e), false))?;
                            let frozen = freeze_fn
                                .call::<_, JsValue>((base_obj,))
                                .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                            row_cache
                                .set(key.as_str(), frozen.clone())
                                .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                            newly_cached.push(entry.row_id);
                            frozen
                        } else {
                            cached_val
                        };
                        let wrapped: JsValue = wrap_fn
                            .call::<_, JsValue>((base_val, entry.depth as i32, entry.is_leaf))
                            .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                        arr.set(idx, wrapped)
                            .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;
                    }
                    freeze_fn
                        .call::<_, JsValue>((arr,))
                        .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?
                };

                let func: Function = ctx
                    .globals()
                    .get("__teabloom_curr_fn")
                    .map_err(|e| (FormulaError::Runtime(e.to_string()), false))?;

                let deadline = state.now_ms().saturating_add(cell_timeout_ms).max(1);
                state.deadline_ms.store(deadline, AtomicOrdering::Relaxed);
                let call_result = func
                    .call::<_, JsValue>((js_row, js_children, js_parent, js_ref_fn, js_descendants))
                    .catch(&ctx);
                let timed_out = state.now_ms() >= deadline;
                state.deadline_ms.store(0, AtomicOrdering::Relaxed);

                match call_result {
                    Ok(val) => Ok(js_value_to_cell(val)),
                    Err(caught) => {
                        let msg = format_caught_error(&caught);
                        let lower = msg.to_lowercase();
                        if timed_out || lower.contains("interrupted") {
                            Err((FormulaError::Timeout, false))
                        } else if lower.contains("out of memory") {
                            Err((FormulaError::MemoryLimit, true))
                        } else {
                            Err((FormulaError::Runtime(msg), false))
                        }
                    }
                }
            });

            for rid in newly_cached {
                cached_descendant_rows.insert(rid);
            }

            let cell = match eval_res {
                Ok(v) => v,
                Err((err, reset_needed)) => {
                    if reset_needed {
                        needs_runtime_reset = true;
                    }
                    CellValue::Error(err)
                }
            };
            let _ = col_id_by_name;
            computed.insert((row_id, col_plan.col_id), cell.clone());
            updated_entries.insert((row_id, col_plan.col_id), cell);

            if col_plan.deps.uses_descendants && !needs_runtime_reset {
                // If a dirty DB cycle caused `row_id` to be cached before its own evaluation,
                // evict the stale cached base object so subsequent rows see the updated value.
                if cached_descendant_rows.remove(&row_id) {
                    let key = row_id.to_string();
                    let _ = state.context.with(|ctx| -> rquickjs::Result<()> {
                        let row_cache: Object = ctx.globals().get("__teabloom_row_cache")?;
                        row_cache.remove(key.as_str())
                    });
                }
                descendant_views_since_gc += descendant_entries.len();
                if descendant_views_since_gc >= 8_000 {
                    descendant_views_since_gc = 0;
                    state.deadline_ms.store(0, AtomicOrdering::Relaxed);
                    state.runtime.run_gc();
                }
            }
        }

        // Release per-column row cache and run GC between formula columns to keep memory tight.
        state.deadline_ms.store(0, AtomicOrdering::Relaxed);
        if col_plan.deps.uses_descendants && !needs_runtime_reset {
            let _ = state.context.with(|ctx| {
                ctx.eval::<(), _>("globalThis.__teabloom_row_cache = null;")
            });
        }
        state.runtime.run_gc();
    }

    state.clear_clock();
    (Ok(updated_entries), reply)
}

fn build_row_js_object<'js>(
    ctx: &Ctx<'js>,
    row_id: RowId,
    rows: &HashMap<RowId, HashMap<String, CellValue>>,
    computed: &HashMap<(RowId, ColId), CellValue>,
    schema: &TableSchema,
    exclude_formula_names: Option<&HashSet<String>>,
) -> std::result::Result<Object<'js>, String> {
    let obj = Object::new(ctx.clone()).map_err(|e| e.to_string())?;
    obj.set("id", row_id).map_err(|e| e.to_string())?;

    let raw_row = rows.get(&row_id);
    for col in &schema.columns {
        if col.is_formula {
            if let Some(excluded) = exclude_formula_names
                && excluded.contains(&col.name)
            {
                continue;
            }
            let val = computed
                .get(&(row_id, col.id))
                .unwrap_or(&CellValue::Null);
            let js_v = cell_to_js_value(ctx, val)?;
            obj.set(col.name.as_str(), js_v)
                .map_err(|e| e.to_string())?;
        } else {
            let val = raw_row
                .and_then(|r| r.get(&col.name))
                .unwrap_or(&CellValue::Null);
            let js_v = cell_to_js_value(ctx, val)?;
            obj.set(col.name.as_str(), js_v)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(obj)
}

fn build_plain_map_js_object<'js>(
    ctx: &Ctx<'js>,
    map: &HashMap<String, CellValue>,
) -> std::result::Result<Object<'js>, String> {
    let obj = Object::new(ctx.clone()).map_err(|e| e.to_string())?;
    for (k, v) in map {
        let js_v = cell_to_js_value(ctx, v)?;
        obj.set(k.as_str(), js_v).map_err(|e| e.to_string())?;
    }
    Ok(obj)
}

fn cell_to_js_value<'js>(ctx: &Ctx<'js>, val: &CellValue) -> std::result::Result<JsValue<'js>, String> {
    match val {
        CellValue::Null | CellValue::Error(_) => Ok(JsValue::new_null(ctx.clone())),
        CellValue::Text(s) => rquickjs::String::from_str(ctx.clone(), s)
            .map(JsValue::from_string)
            .map_err(|e| e.to_string()),
        CellValue::Number(n) => Ok(JsValue::new_float(ctx.clone(), *n)),
        CellValue::Integer(i) => {
            if *i >= i32::MIN as i64 && *i <= i32::MAX as i64 {
                Ok(JsValue::new_int(ctx.clone(), *i as i32))
            } else {
                Ok(JsValue::new_float(ctx.clone(), *i as f64))
            }
        }
        CellValue::Boolean(b) => Ok(JsValue::new_bool(ctx.clone(), *b)),
        CellValue::Date(d) => rquickjs::String::from_str(ctx.clone(), &d.format("%Y-%m-%d").to_string())
            .map(JsValue::from_string)
            .map_err(|e| e.to_string()),
        CellValue::Timestamp(dt) => rquickjs::String::from_str(
            ctx.clone(),
            &dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        )
        .map(JsValue::from_string)
        .map_err(|e| e.to_string()),
        CellValue::MultiSelect(items) => {
            let arr = rquickjs::Array::new(ctx.clone()).map_err(|e| e.to_string())?;
            for (idx, item) in items.iter().enumerate() {
                arr.set(idx, item.as_str()).map_err(|e| e.to_string())?;
            }
            Ok(arr.into_value())
        }
        CellValue::Attachments(items) => {
            let arr = rquickjs::Array::new(ctx.clone()).map_err(|e| e.to_string())?;
            for (idx, item) in items.iter().enumerate() {
                let obj = Object::new(ctx.clone()).map_err(|e| e.to_string())?;
                obj.set("id", item.id.as_str()).map_err(|e| e.to_string())?;
                obj.set("key", item.key.as_str())
                    .map_err(|e| e.to_string())?;
                obj.set("filename", item.filename.as_str())
                    .map_err(|e| e.to_string())?;
                obj.set("content_type", item.content_type.as_str())
                    .map_err(|e| e.to_string())?;
                obj.set("size_bytes", item.size_bytes as f64)
                    .map_err(|e| e.to_string())?;
                obj.set("sha256", item.sha256.as_str())
                    .map_err(|e| e.to_string())?;
                match item.width {
                    Some(w) => obj.set("width", w as i32).map_err(|e| e.to_string())?,
                    None => obj
                        .set("width", JsValue::new_null(ctx.clone()))
                        .map_err(|e| e.to_string())?,
                }
                match item.height {
                    Some(h) => obj.set("height", h as i32).map_err(|e| e.to_string())?,
                    None => obj
                        .set("height", JsValue::new_null(ctx.clone()))
                        .map_err(|e| e.to_string())?,
                }
                obj.set("uploaded_at", item.uploaded_at.as_str())
                    .map_err(|e| e.to_string())?;
                arr.set(idx, obj).map_err(|e| e.to_string())?;
            }
            Ok(arr.into_value())
        }
    }
}

fn js_value_to_cell(val: JsValue<'_>) -> CellValue {
    if val.is_null() || val.is_undefined() {
        return CellValue::Null;
    }
    if let Some(b) = val.as_bool() {
        return CellValue::Boolean(b);
    }
    if let Some(i) = val.as_int() {
        return CellValue::Integer(i as i64);
    }
    if let Some(f) = val.as_float() {
        if !f.is_finite() {
            return CellValue::Error(FormulaError::Runtime(
                "formula returned NaN or Infinity".to_string(),
            ));
        }
        if f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 {
            return CellValue::Integer(f as i64);
        }
        return CellValue::Number(f);
    }
    if let Some(s) = val.as_string() {
        return match s.to_string() {
            Ok(text) => CellValue::Text(text),
            Err(e) => CellValue::Error(FormulaError::Runtime(e.to_string())),
        };
    }
    if let Some(arr) = val.as_array() {
        let mut items = Vec::with_capacity(arr.len());
        for i in 0..arr.len() {
            if let Ok(elem) = arr.get::<JsValue>(i) {
                items.push(js_value_to_cell(elem).display_string());
            }
        }
        return CellValue::MultiSelect(items);
    }
    // Fallback: convert via JS String() / JSON
    if let Some(obj) = val.as_object() {
        return CellValue::Text(format!("[object {:?}]", obj.keys::<String>().count()));
    }
    CellValue::Null
}

fn format_caught_error(err: &CaughtError<'_>) -> String {
    match err {
        CaughtError::Error(e) => e.to_string(),
        CaughtError::Exception(ex) => ex.message().unwrap_or_else(|| format!("{ex:?}")),
        CaughtError::Value(v) => js_value_to_cell(v.clone()).display_string(),
    }
}
} // mod native_runtime

#[cfg(feature = "native")]
pub use native_runtime::FormulaEngine;

/// Lightweight no-op formula engine compiled when the `native` QuickJS runtime is disabled
/// (e.g. `wasm32-unknown-unknown`). Formulas are evaluated server-side by `teabloom-server`
/// and delivered in `TableSnapshot.computed`; dependency cycle validation (`FormulaPlan::build`)
/// remains active client-side.
#[cfg(not(feature = "native"))]
#[derive(Debug, Clone, Default)]
pub struct FormulaEngine;

#[cfg(not(feature = "native"))]
impl FormulaEngine {
    pub fn new() -> Self {
        Self
    }

    pub fn with_timeouts(_cell_timeout_ms: u64, _batch_timeout_ms: u64) -> Self {
        Self
    }

    pub fn check_syntax(&self, expr: &str) -> Result<()> {
        if expr.trim().is_empty() {
            return Err(CoreError::FormulaError {
                column: "<syntax>".to_string(),
                detail: "formula expression cannot be empty".to_string(),
            });
        }
        Ok(())
    }

    pub fn evaluate_snapshot(
        &self,
        _snapshot: &mut TableSnapshot,
        _refs: &RefTableIndex,
    ) -> Result<()> {
        Ok(())
    }

    pub fn evaluate_snapshot_with_clock(
        &self,
        _snapshot: &mut TableSnapshot,
        _refs: &RefTableIndex,
        _clock: &FormulaClock,
    ) -> Result<()> {
        Ok(())
    }

    pub fn recompute_incremental(
        &self,
        _snapshot: &mut TableSnapshot,
        _changed_row_ids: &[RowId],
        _refs: &RefTableIndex,
    ) -> Result<()> {
        Ok(())
    }

    pub fn recompute_incremental_with_clock(
        &self,
        _snapshot: &mut TableSnapshot,
        _changed_row_ids: &[RowId],
        _refs: &RefTableIndex,
        _clock: &FormulaClock,
    ) -> Result<()> {
        Ok(())
    }

    pub fn evaluate_default_formula(
        &self,
        column_name: &str,
        col_type: ColType,
        _options: &ColumnOptions,
        expr: &str,
        _clock: &FormulaClock,
    ) -> Result<CellValue> {
        validate_default_formula_static(column_name, col_type, expr)?;
        Ok(CellValue::Null)
    }

    pub fn validate_default_formula(
        &self,
        column_name: &str,
        col_type: ColType,
        options: &ColumnOptions,
        expr: &str,
    ) -> Result<CellValue> {
        self.evaluate_default_formula(column_name, col_type, options, expr, &FormulaClock::now())
    }

    pub fn evaluate_configured_column_default(
        &self,
        col: &ColumnSchema,
        _clock: &FormulaClock,
    ) -> Option<CellValue> {
        if col.is_virtual() {
            return None;
        }
        if col
            .options
            .default_formula
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            return None;
        }
        if let Some(dv) = &col.options.default_value
            && !dv.is_null()
        {
            return Some(dv.clone());
        }
        None
    }

    pub fn apply_configured_column_defaults(
        &self,
        schema: &TableSchema,
        values: &mut BTreeMap<String, CellValue>,
        clock: &FormulaClock,
    ) {
        for col in &schema.columns {
            if col.is_virtual() || values.contains_key(&col.name) {
                continue;
            }
            if let Some(val) = self.evaluate_configured_column_default(col, clock) {
                values.insert(col.name.clone(), val);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_trigger_formula(
        &self,
        column_name: &str,
        col_type: ColType,
        options: &ColumnOptions,
        expr: &str,
        _row: &BTreeMap<String, CellValue>,
        _old: Option<&BTreeMap<String, CellValue>>,
        _value: &CellValue,
        _clock: &FormulaClock,
    ) -> Result<TriggerEvalOutcome> {
        validate_trigger_formula_static(
            column_name,
            col_type,
            expr,
            &options.trigger_watch_columns,
        )?;
        Ok(TriggerEvalOutcome::Keep)
    }

    pub fn apply_trigger_formulas_for_create(
        &self,
        _schema: &TableSchema,
        _values: &mut BTreeMap<String, CellValue>,
        _explicit_keys: &HashSet<String>,
        _clock: &FormulaClock,
    ) -> Vec<TriggerWarning> {
        Vec::new()
    }

    pub fn apply_trigger_formulas_for_update(
        &self,
        _schema: &TableSchema,
        _old_row: &BTreeMap<String, CellValue>,
        _effective_patch: &mut BTreeMap<String, CellValue>,
        _explicit_keys: &HashSet<String>,
        _clock: &FormulaClock,
    ) -> Vec<TriggerWarning> {
        Vec::new()
    }

    pub fn evaluate_filter_formula(
        &self,
        _snapshot: &TableSnapshot,
        _expr: &str,
        _clock: &FormulaClock,
    ) -> Result<EvaluateFilterFormulaResult> {
        Err(CoreError::FormulaError {
            column: "<filter>".to_string(),
            detail: "Formula filter requires a connected server or native QuickJS runtime"
                .to_string(),
        })
    }

    pub fn validate_and_dry_run(
        &self,
        base_schema: &TableSchema,
        candidate: &ColumnSchema,
        _snapshot: &TableSnapshot,
        _refs: &RefTableIndex,
        _sample_limit: usize,
    ) -> Result<Vec<(RowId, CellValue)>> {
        let mut test_schema = base_schema.clone();
        if let Some(existing) = test_schema
            .columns
            .iter_mut()
            .find(|c| c.name == candidate.name)
        {
            *existing = candidate.clone();
        } else {
            test_schema.columns.push(candidate.clone());
        }
        let _ = FormulaPlan::build(&test_schema)?;
        Ok(Vec::new())
    }
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Utc;

    use super::*;
    use crate::model::{ColumnOptions, RowData};

    fn col(id: ColId, name: &str, col_type: ColType) -> ColumnSchema {
        ColumnSchema {
            id,
            table_id: 1,
            name: name.to_string(),
            display_name: name.to_string(),
            col_type,
            is_formula: false,
            formula_expr: None,
            formula_version: 1,
            options: ColumnOptions::default(),
            width_px: 120.0,
            position: id as i32,
        }
    }

    fn formula_col(id: ColId, name: &str, expr: &str) -> ColumnSchema {
        ColumnSchema {
            id,
            table_id: 1,
            name: name.to_string(),
            display_name: name.to_string(),
            col_type: ColType::Formula,
            is_formula: true,
            formula_expr: Some(expr.to_string()),
            formula_version: 1,
            options: ColumnOptions::default(),
            width_px: 120.0,
            position: id as i32,
        }
    }

    fn row(id: RowId, parent_id: Option<RowId>, vals: Vec<(&str, CellValue)>) -> RowData {
        let now = Utc::now();
        RowData {
            id,
            parent_id,
            sort_order: (id as f64) * 1000.0,
            row_version: 1,
            values: vals
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect::<BTreeMap<_, _>>(),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn inline_formula_and_bottom_up_tree_rollup() {
        let schema = TableSchema {
            id: 1,
            name: "inventory".to_string(),
            display_name: "Inventory".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "name", ColType::Text),
                col(2, "qty", ColType::Integer),
                col(3, "unit_price", ColType::Number),
                formula_col(4, "stock_value", "(row.qty ?? 0) * (row.unit_price ?? 0)"),
                formula_col(
                    5,
                    "total_qty",
                    "(row.qty ?? 0) + sum(children.map(c => c.total_qty))",
                ),
            ],
        };

        let rows = vec![
            row(1, None, vec![("name", CellValue::Text("Warehouse".into())), ("qty", CellValue::Integer(0)), ("unit_price", CellValue::Number(0.0))]),
            row(2, Some(1), vec![("name", CellValue::Text("Shelf A".into())), ("qty", CellValue::Integer(0)), ("unit_price", CellValue::Number(0.0))]),
            row(3, Some(2), vec![("name", CellValue::Text("Item 1".into())), ("qty", CellValue::Integer(10)), ("unit_price", CellValue::Number(2.5))]),
            row(4, Some(2), vec![("name", CellValue::Text("Item 2".into())), ("qty", CellValue::Integer(5)), ("unit_price", CellValue::Number(4.0))]),
        ];

        let mut snap = TableSnapshot::new(schema, rows);
        let engine = FormulaEngine::new();
        engine
            .evaluate_snapshot(&mut snap, &RefTableIndex::default())
            .unwrap();

        assert_eq!(snap.computed.get(&(3, 4)), Some(&CellValue::Integer(25)));
        assert_eq!(snap.computed.get(&(4, 4)), Some(&CellValue::Integer(20)));
        assert_eq!(snap.computed.get(&(3, 5)), Some(&CellValue::Integer(10)));
        assert_eq!(snap.computed.get(&(2, 5)), Some(&CellValue::Integer(15)));
        assert_eq!(snap.computed.get(&(1, 5)), Some(&CellValue::Integer(15)));

        // Test incremental ancestor recomputation when a leaf changes
        snap.rows
            .get_mut(&3)
            .unwrap()
            .values
            .insert("qty".to_string(), CellValue::Integer(20));
        engine
            .recompute_incremental(&mut snap, &[3], &RefTableIndex::default())
            .unwrap();
        assert_eq!(snap.computed.get(&(3, 4)), Some(&CellValue::Integer(50)));
        assert_eq!(snap.computed.get(&(2, 5)), Some(&CellValue::Integer(25)));
        assert_eq!(snap.computed.get(&(1, 5)), Some(&CellValue::Integer(25)));
    }

    #[test]
    fn todo_progress_rollup_matches_design_example() {
        let schema = TableSchema {
            id: 1,
            name: "todos".to_string(),
            display_name: "Todos".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "title", ColType::Text),
                col(2, "done", ColType::Boolean),
                formula_col(
                    3,
                    "progress",
                    "children.length === 0 ? (row.done ? 100 : 0) : Math.round(sum(children.map(c => c.progress)) / children.length)",
                ),
            ],
        };

        let rows = vec![
            row(1, None, vec![("title", CellValue::Text("Epic".into())), ("done", CellValue::Boolean(false))]),
            row(2, Some(1), vec![("title", CellValue::Text("Sub 1".into())), ("done", CellValue::Boolean(true))]),
            row(3, Some(1), vec![("title", CellValue::Text("Sub 2".into())), ("done", CellValue::Boolean(false))]),
        ];

        let mut snap = TableSnapshot::new(schema, rows);
        let engine = FormulaEngine::new();
        engine
            .evaluate_snapshot(&mut snap, &RefTableIndex::default())
            .unwrap();

        assert_eq!(snap.computed.get(&(2, 3)), Some(&CellValue::Integer(100)));
        assert_eq!(snap.computed.get(&(3, 3)), Some(&CellValue::Integer(0)));
        assert_eq!(snap.computed.get(&(1, 3)), Some(&CellValue::Integer(50)));
    }

    #[test]
    fn ref_cross_table_lookup_works() {
        let suppliers_schema = TableSchema {
            id: 2,
            name: "suppliers".to_string(),
            display_name: "Suppliers".to_string(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![col(1, "name", ColType::Text)],
        };
        let suppliers_snap = TableSnapshot::new(
            suppliers_schema,
            vec![row(10, None, vec![("name", CellValue::Text("DigiKey".into()))])],
        );

        let mut ref_col = col(2, "supplier_id", ColType::Reference);
        ref_col.options.ref_table = Some("suppliers".to_string());
        let inv_schema = TableSchema {
            id: 1,
            name: "inventory".to_string(),
            display_name: "Inventory".to_string(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "name", ColType::Text),
                ref_col,
                formula_col(3, "supplier_name", r#"ref("supplier_id")?.name ?? "未指定""#),
            ],
        };
        let mut inv_snap = TableSnapshot::new(
            inv_schema,
            vec![
                row(1, None, vec![("name", CellValue::Text("ESP32".into())), ("supplier_id", CellValue::Integer(10))]),
                row(2, None, vec![("name", CellValue::Text("Resistor".into())), ("supplier_id", CellValue::Null)]),
            ],
        );

        let mut snaps = HashMap::new();
        snaps.insert("suppliers".to_string(), suppliers_snap);
        let ref_index = RefTableIndex::from_snapshots(&snaps);

        let engine = FormulaEngine::new();
        engine.evaluate_snapshot(&mut inv_snap, &ref_index).unwrap();

        assert_eq!(
            inv_snap.computed.get(&(1, 3)),
            Some(&CellValue::Text("DigiKey".to_string()))
        );
        assert_eq!(
            inv_snap.computed.get(&(2, 3)),
            Some(&CellValue::Text("未指定".to_string()))
        );
    }

    #[test]
    fn dag_cycle_is_rejected() {
        let schema = TableSchema {
            id: 1,
            name: "t".to_string(),
            display_name: "T".to_string(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "x", ColType::Integer),
                formula_col(2, "a", "row.b + 1"),
                formula_col(3, "b", "row.a + 1"),
            ],
        };
        let err = FormulaPlan::build(&schema).unwrap_err();
        assert!(matches!(err, CoreError::FormulaCycle(_)));
    }

    #[test]
    fn infinite_loop_times_out_safely_within_budget() {
        let schema = TableSchema {
            id: 1,
            name: "t".to_string(),
            display_name: "T".to_string(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "x", ColType::Integer),
                formula_col(2, "loop_col", "while (true) {}"),
                formula_col(3, "ok_col", "row.x * 2"),
            ],
        };
        let mut snap = TableSnapshot::new(schema, vec![row(1, None, vec![("x", CellValue::Integer(21))])]);
        let engine = FormulaEngine::with_timeouts(50, 500);
        let start = Instant::now();
        engine
            .evaluate_snapshot(&mut snap, &RefTableIndex::default())
            .unwrap();
        let elapsed = start.elapsed();

        assert_eq!(
            snap.computed.get(&(1, 2)),
            Some(&CellValue::Error(FormulaError::Timeout))
        );
        // Subsequent formula evaluation still works cleanly after timeout!
        assert_eq!(snap.computed.get(&(1, 3)), Some(&CellValue::Integer(42)));
        assert!(elapsed < Duration::from_millis(400), "took {elapsed:?}");
    }

    #[test]
    fn descendants_multilevel_rollup_leaf_progress_depth_and_preorder() {
        let schema = TableSchema {
            id: 1,
            name: "todos".to_string(),
            display_name: "Todos".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "title", ColType::Text),
                col(2, "done", ColType::Boolean),
                col(3, "qty", ColType::Integer),
                formula_col(
                    4,
                    "subtree_qty",
                    "(row.qty ?? 0) + sum(descendants.map(d => d.qty))",
                ),
                formula_col(
                    5,
                    "leaf_progress",
                    "const l = descendants.filter(d => d._is_leaf); return l.length ? round(l.filter(d => d.done).length / l.length * 100, 0) : (row.done ? 100 : 0);",
                ),
                formula_col(
                    6,
                    "near_count",
                    "descendants.filter(d => d._depth <= 2).length",
                ),
                formula_col(
                    7,
                    "preorder_ids",
                    "descendants.map(d => d.id).join(',')",
                ),
                formula_col(
                    8,
                    "mutation_probe",
                    "if (descendants.length > 0) { descendants[0].qty = 9999; try { descendants.push({ qty: 1 }); } catch (_) {} } return sum(descendants.map(d => d.qty));",
                ),
            ],
        };

        // 4-level unbalanced tree:
        // 1 (Epic, qty=1)
        // ├── 2 (Milestone A, sort=2000, qty=2)
        // │   └── 4 (Task A1, leaf, done=true, qty=10)
        // └── 3 (Milestone B, sort=1000, qty=3) -- earlier sort_order than 2!
        //     └── 5 (Task B1, qty=4)
        //         ├── 6 (Sub B1a, leaf, done=false, qty=5)
        //         ├── 7 (Sub B1b, leaf, done=false, qty=6)
        //         └── 8 (Sub B1c, leaf, done=false, qty=7)
        let mut r2 = row(
            2,
            Some(1),
            vec![
                ("title", CellValue::Text("Milestone A".into())),
                ("done", CellValue::Boolean(false)),
                ("qty", CellValue::Integer(2)),
            ],
        );
        r2.sort_order = 2000.0;
        let mut r3 = row(
            3,
            Some(1),
            vec![
                ("title", CellValue::Text("Milestone B".into())),
                ("done", CellValue::Boolean(false)),
                ("qty", CellValue::Integer(3)),
            ],
        );
        r3.sort_order = 1000.0;

        let rows = vec![
            row(
                1,
                None,
                vec![
                    ("title", CellValue::Text("Epic".into())),
                    ("done", CellValue::Boolean(false)),
                    ("qty", CellValue::Integer(1)),
                ],
            ),
            r2,
            r3,
            row(
                4,
                Some(2),
                vec![
                    ("title", CellValue::Text("Task A1".into())),
                    ("done", CellValue::Boolean(true)),
                    ("qty", CellValue::Integer(10)),
                ],
            ),
            row(
                5,
                Some(3),
                vec![
                    ("title", CellValue::Text("Task B1".into())),
                    ("done", CellValue::Boolean(false)),
                    ("qty", CellValue::Integer(4)),
                ],
            ),
            row(
                6,
                Some(5),
                vec![
                    ("title", CellValue::Text("Sub B1a".into())),
                    ("done", CellValue::Boolean(false)),
                    ("qty", CellValue::Integer(5)),
                ],
            ),
            row(
                7,
                Some(5),
                vec![
                    ("title", CellValue::Text("Sub B1b".into())),
                    ("done", CellValue::Boolean(false)),
                    ("qty", CellValue::Integer(6)),
                ],
            ),
            row(
                8,
                Some(5),
                vec![
                    ("title", CellValue::Text("Sub B1c".into())),
                    ("done", CellValue::Boolean(false)),
                    ("qty", CellValue::Integer(7)),
                ],
            ),
        ];

        let mut snap = TableSnapshot::new(schema, rows);
        let engine = FormulaEngine::new();
        engine
            .evaluate_snapshot(&mut snap, &RefTableIndex::default())
            .unwrap();

        // Subtree qty (self + all descendants, no double count)
        assert_eq!(snap.computed.get(&(1, 4)), Some(&CellValue::Integer(38)));
        assert_eq!(snap.computed.get(&(2, 4)), Some(&CellValue::Integer(12)));
        assert_eq!(snap.computed.get(&(3, 4)), Some(&CellValue::Integer(25)));
        assert_eq!(snap.computed.get(&(5, 4)), Some(&CellValue::Integer(22)));
        assert_eq!(snap.computed.get(&(4, 4)), Some(&CellValue::Integer(10)));

        // True leaf-weighted completion rate: 1 of 4 leaves done -> 25% (not 50% from avg(children)!)
        assert_eq!(snap.computed.get(&(1, 5)), Some(&CellValue::Integer(25)));
        assert_eq!(snap.computed.get(&(2, 5)), Some(&CellValue::Integer(100)));
        assert_eq!(snap.computed.get(&(3, 5)), Some(&CellValue::Integer(0)));
        assert_eq!(snap.computed.get(&(4, 5)), Some(&CellValue::Integer(100)));
        assert_eq!(snap.computed.get(&(6, 5)), Some(&CellValue::Integer(0)));

        // Relative _depth <= 2 from root 1: nodes {3, 5, 2, 4} => 4 nodes (excludes 6,7,8 at depth 3)
        assert_eq!(snap.computed.get(&(1, 6)), Some(&CellValue::Integer(4)));
        // From node 3: {5 (d=1), 6 (d=2), 7 (d=2), 8 (d=2)} => 4 nodes
        assert_eq!(snap.computed.get(&(3, 6)), Some(&CellValue::Integer(4)));
        // Leaf has empty descendants
        assert_eq!(snap.computed.get(&(6, 6)), Some(&CellValue::Integer(0)));

        // Deterministic preorder DFS by (sort_order ASC, id ASC): 3 comes before 2
        assert_eq!(
            snap.computed.get(&(1, 7)),
            Some(&CellValue::Text("3,5,6,7,8,2,4".to_string()))
        );
        assert_eq!(
            snap.computed.get(&(6, 7)),
            Some(&CellValue::Text(String::new()))
        );

        // Read-only protection: attempted mutation in formula did not corrupt qty sum (37 = 38 - 1)
        assert_eq!(snap.computed.get(&(1, 8)), Some(&CellValue::Integer(37)));

        // Non-tree table (`tree_enabled: false`) always gets empty `descendants`
        let mut flat_schema = snap.schema.clone();
        flat_schema.tree_enabled = false;
        let flat_rows: Vec<RowData> = snap.rows.values().cloned().collect();
        let mut flat_snap = TableSnapshot::new(flat_schema, flat_rows);
        engine
            .evaluate_snapshot(&mut flat_snap, &RefTableIndex::default())
            .unwrap();
        assert_eq!(flat_snap.computed.get(&(1, 4)), Some(&CellValue::Integer(1)));
        assert_eq!(
            flat_snap.computed.get(&(1, 7)),
            Some(&CellValue::Text(String::new()))
        );
    }

    #[test]
    fn descendants_dag_deps_bracket_access_self_recursion_and_parent_cycle_guard() {
        // Place dependent columns BEFORE upstream `stock_value` to verify topological sorting
        let schema = TableSchema {
            id: 1,
            name: "inv".to_string(),
            display_name: "Inv".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "qty", ColType::Integer),
                col(2, "price", ColType::Integer),
                formula_col(
                    3,
                    "desc_val_dot",
                    "sum(descendants.map(d => d.stock_value))",
                ),
                formula_col(
                    4,
                    "desc_val_bracket",
                    r#"sum(descendants.map(d => d["stock_value"]))"#,
                ),
                formula_col(
                    5,
                    "self_rec",
                    "descendants.length === 0 ? (row.qty ?? 0) : max(descendants.map(d => d.self_rec))",
                ),
                formula_col(6, "stock_value", "(row.qty ?? 0) * (row.price ?? 0)"),
                // Dynamic parent lookup must NOT expose tree_aggregating columns at runtime
                formula_col(
                    7,
                    "parent_probe",
                    r#"const k = "desc_val_dot"; return parent ? (parent[k] ?? -1) : -2;"#,
                ),
            ],
        };

        let rows = vec![
            row(1, None, vec![("qty", CellValue::Integer(0)), ("price", CellValue::Integer(0))]),
            row(2, Some(1), vec![("qty", CellValue::Integer(3)), ("price", CellValue::Integer(10))]),
            row(3, Some(2), vec![("qty", CellValue::Integer(5)), ("price", CellValue::Integer(20))]),
        ];

        let mut snap = TableSnapshot::new(schema.clone(), rows);
        let engine = FormulaEngine::new();
        engine
            .evaluate_snapshot(&mut snap, &RefTableIndex::default())
            .unwrap();

        // stock_value: row 2 = 30, row 3 = 100 -> row 1 descendants sum = 130
        assert_eq!(snap.computed.get(&(1, 3)), Some(&CellValue::Integer(130)));
        assert_eq!(snap.computed.get(&(1, 4)), Some(&CellValue::Integer(130)));
        // self_rec: row 3 = 5, row 2 = max([5]) = 5, row 1 = max([5, 5]) = 5
        assert_eq!(snap.computed.get(&(1, 5)), Some(&CellValue::Integer(5)));
        // parent_probe: row 1 has no parent (-2), row 2 has parent 1 but desc_val_dot is hidden (-1)
        assert_eq!(snap.computed.get(&(1, 7)), Some(&CellValue::Integer(-2)));
        assert_eq!(snap.computed.get(&(2, 7)), Some(&CellValue::Integer(-1)));

        // Static cycle guard: reading `parent.desc_val_dot` must be rejected by FormulaPlan & dry-run
        let bad_col = formula_col(8, "bad_parent_read", "parent?.desc_val_dot ?? 0");
        let mut bad_schema = schema.clone();
        bad_schema.columns.push(bad_col.clone());
        assert!(matches!(
            FormulaPlan::build(&bad_schema),
            Err(CoreError::FormulaCycle(_))
        ));
        assert!(matches!(
            engine.validate_and_dry_run(&schema, &bad_col, &snap, &RefTableIndex::default(), 5),
            Err(CoreError::FormulaCycle(_))
        ));

        // Valid dry-run with descendants returns expected samples
        let good_col = formula_col(9, "desc_count", "descendants.length");
        let samples = engine
            .validate_and_dry_run(&schema, &good_col, &snap, &RefTableIndex::default(), 5)
            .unwrap();
        let by_id: HashMap<RowId, CellValue> = samples.into_iter().collect();
        assert_eq!(by_id.get(&1), Some(&CellValue::Integer(2)));
        assert_eq!(by_id.get(&2), Some(&CellValue::Integer(1)));
        assert_eq!(by_id.get(&3), Some(&CellValue::Integer(0)));
    }

    #[test]
    fn descendants_dirty_cycle_depth_limit_and_count_limit_guardrails() {
        let engine = FormulaEngine::new();

        // 1. Dirty DB cycle: 1 -> 2 -> 3 -> 2 and 10 <-> 11
        let cycle_schema = TableSchema {
            id: 1,
            name: "cyc".to_string(),
            display_name: "Cyc".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "qty", ColType::Integer),
                formula_col(2, "desc_ids", "descendants.map(d => d.id).join(',')"),
            ],
        };
        let cycle_rows = vec![
            row(1, None, vec![("qty", CellValue::Integer(1))]),
            row(2, Some(1), vec![("qty", CellValue::Integer(2))]),
            row(3, Some(2), vec![("qty", CellValue::Integer(3))]),
            row(10, Some(11), vec![("qty", CellValue::Integer(10))]),
            row(11, Some(10), vec![("qty", CellValue::Integer(11))]),
        ];
        let mut cycle_snap = TableSnapshot::new(cycle_schema, cycle_rows);
        // Inject cycle 2 -> parent 3? Keep 1 -> 2 -> 3 -> 2 by making 2's parent 3 won't keep 1->2,
        // so inject 10 <-> 11 (already cyclic) and 1 -> 2 -> 1 by setting row 1's parent to 2.
        cycle_snap.rows.get_mut(&1).unwrap().parent_id = Some(2);
        engine
            .evaluate_snapshot(&mut cycle_snap, &RefTableIndex::default())
            .unwrap();
        // Terminated cleanly, never includes self, no duplicates
        assert_eq!(
            cycle_snap.computed.get(&(1, 2)),
            Some(&CellValue::Text("2,3".to_string()))
        );
        assert_eq!(
            cycle_snap.computed.get(&(10, 2)),
            Some(&CellValue::Text("11".to_string()))
        );
        assert_eq!(
            cycle_snap.computed.get(&(11, 2)),
            Some(&CellValue::Text("10".to_string()))
        );

        // 2. Depth > MAX_DESCENDANT_DEPTH (64): chain of 66 nodes (1 -> 2 -> ... -> 66)
        // Root 1 has descendant 66 at relative depth 65 (> 64) -> #ERR
        // Node 2 has descendant 66 at relative depth 64 (== 64) -> OK (64 descendants)
        let depth_schema = TableSchema {
            id: 2,
            name: "deep".to_string(),
            display_name: "Deep".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "qty", ColType::Integer),
                formula_col(2, "desc_cnt", "descendants.length"),
                formula_col(3, "ok_col", "(row.qty ?? 0) * 2"),
            ],
        };
        let mut depth_rows = Vec::with_capacity(MAX_DESCENDANT_DEPTH + 2);
        for id in 1..=(MAX_DESCENDANT_DEPTH as RowId + 2) {
            let pid = if id == 1 { None } else { Some(id - 1) };
            depth_rows.push(row(id, pid, vec![("qty", CellValue::Integer(id))]));
        }
        let mut depth_snap = TableSnapshot::new(depth_schema, depth_rows);
        engine
            .evaluate_snapshot(&mut depth_snap, &RefTableIndex::default())
            .unwrap();
        match depth_snap.computed.get(&(1, 2)) {
            Some(CellValue::Error(FormulaError::Runtime(msg))) => {
                assert!(msg.contains("descendants limit exceeded"), "msg={msg}");
                assert!(msg.contains("children"), "msg={msg}");
            }
            other => panic!("expected descendants limit error on root, got {other:?}"),
        }
        assert_eq!(
            depth_snap.computed.get(&(2, 2)),
            Some(&CellValue::Integer(MAX_DESCENDANT_DEPTH as i64))
        );
        // Subsequent formula column on root 1 still evaluates normally
        assert_eq!(depth_snap.computed.get(&(1, 3)), Some(&CellValue::Integer(2)));

        // 3. Descendants count > MAX_DESCENDANTS_PER_ROW (10,000): 1 root + 10,001 children
        let wide_schema = TableSchema {
            id: 3,
            name: "wide".to_string(),
            display_name: "Wide".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "qty", ColType::Integer),
                formula_col(2, "desc_cnt", "descendants.length"),
                formula_col(3, "ok_col", "(row.qty ?? 0) + 1"),
            ],
        };
        let mut wide_rows = Vec::with_capacity(MAX_DESCENDANTS_PER_ROW + 2);
        wide_rows.push(row(1, None, vec![("qty", CellValue::Integer(10))]));
        for id in 2..=(MAX_DESCENDANTS_PER_ROW as RowId + 2) {
            wide_rows.push(row(id, Some(1), vec![("qty", CellValue::Integer(1))]));
        }
        let mut wide_snap = TableSnapshot::new(wide_schema, wide_rows);
        engine
            .evaluate_snapshot(&mut wide_snap, &RefTableIndex::default())
            .unwrap();
        match wide_snap.computed.get(&(1, 2)) {
            Some(CellValue::Error(FormulaError::Runtime(msg))) => {
                assert!(msg.contains("descendants limit exceeded"), "msg={msg}");
                assert!(msg.contains("children"), "msg={msg}");
            }
            other => panic!("expected descendants count limit error on root, got {other:?}"),
        }
        assert_eq!(wide_snap.computed.get(&(2, 2)), Some(&CellValue::Integer(0)));
        assert_eq!(wide_snap.computed.get(&(1, 3)), Some(&CellValue::Integer(11)));
    }

    #[test]
    fn descendants_10k_stress_tree_and_incremental_recompute() {
        let mut snap = crate::seed::build_stress_test_snapshot(10_000);
        let next_col_id = snap
            .schema
            .columns
            .iter()
            .map(|c| c.id)
            .max()
            .unwrap_or(0)
            + 1;
        snap.schema.columns.push(formula_col(
            next_col_id,
            "desc_total_qty",
            "(row.qty ?? 0) + sum(descendants.map(d => d.qty))",
        ));

        let engine = FormulaEngine::new();
        engine
            .evaluate_snapshot(&mut snap, &RefTableIndex::default())
            .unwrap();

        // Zero Timeout or MemoryLimit errors across all 10,000 rows
        for &rid in snap.rows.keys() {
            let val = snap.computed.get(&(rid, next_col_id));
            assert!(
                !matches!(val, Some(CellValue::Error(_)) | None),
                "unexpected error/missing value for row {rid}: {val:?}"
            );
        }

        // Pick a leaf SKU and verify its root warehouse total matches manual sum
        let leaf_id = snap
            .rows
            .values()
            .find(|r| {
                r.parent_id.is_some()
                    && snap
                        .tree
                        .children_by_parent
                        .get(&Some(r.id))
                        .is_none_or(|c| c.is_empty())
            })
            .unwrap()
            .id;
        let ancestors = snap.ancestor_chain(leaf_id);
        assert_eq!(ancestors.len(), 3, "expected 4-level tree");
        let root_wh_id = *ancestors.last().unwrap();

        let before_wh = match snap.computed.get(&(root_wh_id, next_col_id)) {
            Some(CellValue::Integer(v)) => *v,
            other => panic!("expected integer warehouse sum, got {other:?}"),
        };

        // Mutate 1 leaf by +100 and run O(depth) incremental recompute
        let old_leaf_qty = match snap.rows[&leaf_id].get("qty") {
            CellValue::Integer(v) => *v,
            _ => 0,
        };
        snap.rows
            .get_mut(&leaf_id)
            .unwrap()
            .values
            .insert("qty".to_string(), CellValue::Integer(old_leaf_qty + 100));

        engine
            .recompute_incremental(&mut snap, &[leaf_id], &RefTableIndex::default())
            .unwrap();

        assert_eq!(
            snap.computed.get(&(root_wh_id, next_col_id)),
            Some(&CellValue::Integer(before_wh + 100))
        );
    }

    #[test]
    fn descendants_consistent_across_view_modes_and_tree_mutations() {
        use crate::model::{ChildDeletePolicy, SortDirection, SortSpec};

        let schema = TableSchema {
            id: 1,
            name: "items".to_string(),
            display_name: "Items".to_string(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "name", ColType::Text),
                col(2, "qty", ColType::Integer),
                formula_col(
                    3,
                    "subtree_qty",
                    "(row.qty ?? 0) + sum(descendants.map(d => d.qty))",
                ),
                formula_col(4, "desc_order", "descendants.map(d => d.id).join(',')"),
            ],
        };
        let rows = vec![
            row(1, None, vec![("name", CellValue::Text("Root A".into())), ("qty", CellValue::Integer(1))]),
            row(2, Some(1), vec![("name", CellValue::Text("Mid A1".into())), ("qty", CellValue::Integer(2))]),
            row(3, Some(2), vec![("name", CellValue::Text("Leaf A1a".into())), ("qty", CellValue::Integer(10))]),
            row(4, Some(2), vec![("name", CellValue::Text("Leaf A1b".into())), ("qty", CellValue::Integer(20))]),
            row(5, None, vec![("name", CellValue::Text("Root B".into())), ("qty", CellValue::Integer(5))]),
        ];

        let engine = FormulaEngine::new();
        let mut baseline = TableSnapshot::new(schema.clone(), rows.clone());
        engine
            .evaluate_snapshot(&mut baseline, &RefTableIndex::default())
            .unwrap();

        // 1. Collapsed + filtered + temporary descending sort on name
        let mut collapsed_sorted = TableSnapshot::new(schema.clone(), rows.clone());
        collapsed_sorted.collapse_all();
        collapsed_sorted.set_filter("Leaf A1a");
        collapsed_sorted.set_sort(Some(SortSpec {
            column_name: "name".to_string(),
            direction: SortDirection::Descending,
        }));
        engine
            .evaluate_snapshot(&mut collapsed_sorted, &RefTableIndex::default())
            .unwrap();
        assert_eq!(collapsed_sorted.computed, baseline.computed);

        // 2. Flat Grid mode (`flat_mode = true`): both full evaluate and incremental recompute
        let mut flat_snap = TableSnapshot::new(schema.clone(), rows.clone());
        flat_snap.set_flat_mode(true);
        engine
            .evaluate_snapshot(&mut flat_snap, &RefTableIndex::default())
            .unwrap();
        assert_eq!(flat_snap.computed, baseline.computed);

        flat_snap
            .rows
            .get_mut(&3)
            .unwrap()
            .values
            .insert("qty".to_string(), CellValue::Integer(15));
        engine
            .recompute_incremental(&mut flat_snap, &[3], &RefTableIndex::default())
            .unwrap();
        assert_eq!(flat_snap.computed.get(&(1, 3)), Some(&CellValue::Integer(38)));
        assert_eq!(flat_snap.computed.get(&(2, 3)), Some(&CellValue::Integer(37)));

        // 3. Tree mutations + incremental recompute match fresh full evaluation:
        // 3a. Add child row 6 under row 2
        let mut mut_snap = baseline.clone();
        mut_snap.upsert_row(row(
            6,
            Some(2),
            vec![("name", CellValue::Text("Leaf A1c".into())), ("qty", CellValue::Integer(7))],
        ));
        engine
            .recompute_incremental(&mut mut_snap, &[6], &RefTableIndex::default())
            .unwrap();
        let mut expected = mut_snap.clone();
        engine
            .evaluate_snapshot(&mut expected, &RefTableIndex::default())
            .unwrap();
        assert_eq!(mut_snap.computed, expected.computed);

        // 3b. Move subtree row 2 from parent 1 to parent 5
        let move_plan = mut_snap.plan_move_row(2, Some(5), None).unwrap();
        mut_snap.apply_move_local(2, Some(5), &move_plan).unwrap();
        engine
            .recompute_incremental(&mut mut_snap, &[2, 1, 5], &RefTableIndex::default())
            .unwrap();
        let mut expected = mut_snap.clone();
        engine
            .evaluate_snapshot(&mut expected, &RefTableIndex::default())
            .unwrap();
        assert_eq!(mut_snap.computed, expected.computed);

        // 3c. Delete row 2 with Reparent (children 3, 4, 6 move under 5)
        mut_snap
            .remove_row_local(2, ChildDeletePolicy::Reparent)
            .unwrap();
        engine
            .recompute_incremental(&mut mut_snap, &[5], &RefTableIndex::default())
            .unwrap();
        let mut expected = mut_snap.clone();
        engine
            .evaluate_snapshot(&mut expected, &RefTableIndex::default())
            .unwrap();
        assert_eq!(mut_snap.computed, expected.computed);

        // 3d. Delete row 5 with Cascade (removes 5, 3, 4, 6)
        mut_snap
            .remove_row_local(5, ChildDeletePolicy::Cascade)
            .unwrap();
        engine
            .recompute_incremental(&mut mut_snap, &[1], &RefTableIndex::default())
            .unwrap();
        let mut expected = mut_snap.clone();
        engine
            .evaluate_snapshot(&mut expected, &RefTableIndex::default())
            .unwrap();
        assert_eq!(mut_snap.computed, expected.computed);
    }

    #[test]
    fn quickjs_date_helpers_handle_leap_year_month_end_clock_isolation_and_compat_aliases() {
        use crate::model::SelectOption;

        let engine = FormulaEngine::new();
        let opts = ColumnOptions::default();

        // Leap year 2024-02-28 (Wednesday)
        let leap_clock = FormulaClock::from_parts(
            NaiveDate::from_ymd_opt(2024, 2, 28).unwrap(),
            "2024-02-28T23:30:00+08:00",
        );
        // Non-leap 2026-12-31 (Thursday) — tests cross-year & clock isolation on same worker
        let nye_clock = FormulaClock::from_parts(
            NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
            "2026-12-31T10:15:00+08:00",
        );

        let d = |y, m, day| CellValue::Date(NaiveDate::from_ymd_opt(y, m, day).unwrap());

        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "today()", &leap_clock)
                .unwrap(),
            d(2024, 2, 28)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "addDays(today(), 1)", &leap_clock)
                .unwrap(),
            d(2024, 2, 29)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "addDays(today(), 2)", &leap_clock)
                .unwrap(),
            d(2024, 3, 1)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "endOfMonth()", &leap_clock)
                .unwrap(),
            d(2024, 2, 29)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "startOfMonth()", &leap_clock)
                .unwrap(),
            d(2024, 2, 1)
        );
        // ISO 8601 Monday: 2024-02-28 is Wed -> Monday is 2024-02-26, Sunday is 2024-03-03
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "startOfWeek()", &leap_clock)
                .unwrap(),
            d(2024, 2, 26)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "endOfWeek()", &leap_clock)
                .unwrap(),
            d(2024, 3, 3)
        );
        // Month-end & leap-year clamping in dateAdd
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "dateAdd('2024-01-31', 1, 'month')", &leap_clock)
                .unwrap(),
            d(2024, 2, 29)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "dateAdd('2025-01-31', 1, 'month')", &leap_clock)
                .unwrap(),
            d(2025, 2, 28)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "dateAdd('2024-02-29', 1, 'year')", &leap_clock)
                .unwrap(),
            d(2025, 2, 28)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "dateAdd('2026-01-15', -2, 'month')", &leap_clock)
                .unwrap(),
            d(2025, 11, 15)
        );
        // Clock isolation: second clock on same worker produces 2026-12-31 -> +1 day = 2027-01-01
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "today()", &nye_clock)
                .unwrap(),
            d(2026, 12, 31)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "addDays(today(), 1)", &nye_clock)
                .unwrap(),
            d(2027, 1, 1)
        );
        // now() returns injected RFC 3339 timestamp; formatDate has no UTC shift
        assert_eq!(
            engine
                .evaluate_default_formula("t", ColType::Text, &opts, "now()", &leap_clock)
                .unwrap(),
            CellValue::Text("2024-02-28T23:30:00+08:00".into())
        );
        assert_eq!(
            engine
                .evaluate_default_formula("t", ColType::Text, &opts, "formatDate(today(), 'YYYYMMDD')", &leap_clock)
                .unwrap(),
            CellValue::Text("20240228".into())
        );
        // Snake_case compatibility aliases for persisted configs
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "add_days(today(), 1)", &leap_clock)
                .unwrap(),
            d(2024, 2, 29)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "start_of_week()", &leap_clock)
                .unwrap(),
            d(2024, 2, 26)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "start_of_month()", &leap_clock)
                .unwrap(),
            d(2024, 2, 1)
        );

        // Formula column directly calling today() / addDays() with deterministic clock
        let schema = TableSchema {
            id: 1,
            name: "milestones".into(),
            display_name: "Milestones".into(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "due", ColType::Date),
                formula_col(2, "next_week", "addDays(today(), 7)"),
                formula_col(3, "days_left", "daysBetween(today(), row.due)"),
            ],
        };
        let mut snap = TableSnapshot::new(
            schema,
            vec![row(
                1,
                None,
                vec![("due", d(2024, 3, 2))],
            )],
        );
        engine
            .evaluate_snapshot_with_clock(&mut snap, &RefTableIndex::default(), &leap_clock)
            .unwrap();
        assert_eq!(
            snap.computed.get(&(1, 2)),
            Some(&CellValue::Text("2024-03-06".into()))
        );
        assert_eq!(snap.computed.get(&(1, 3)), Some(&CellValue::Integer(3)));

        // Strict coercion & JS implicit-type trap rejection
        assert!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "today() + 7", &leap_clock)
                .is_err(),
            "JS string concat `today() + 7` -> '2024-02-287' must be rejected for Date column"
        );
        assert!(
            engine
                .evaluate_default_formula("d", ColType::Date, &opts, "'2026-02-30'", &leap_clock)
                .is_err()
        );
        assert!(
            engine
                .evaluate_default_formula("i", ColType::Integer, &opts, "3.14", &leap_clock)
                .is_err()
        );
        assert_eq!(
            engine
                .evaluate_default_formula("i", ColType::Integer, &opts, "year()", &leap_clock)
                .unwrap(),
            CellValue::Integer(2024)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("b", ColType::Boolean, &opts, "weekday() <= 5", &leap_clock)
                .unwrap(),
            CellValue::Boolean(true)
        );
        assert_eq!(
            engine
                .evaluate_default_formula("u", ColType::Url, &opts, "'example.com/' + formatDate(today())", &leap_clock)
                .unwrap(),
            CellValue::Text("https://example.com/2024-02-28".into())
        );
        assert!(
            engine
                .evaluate_default_formula("u", ColType::Url, &opts, "'javascript:alert(1)'", &leap_clock)
                .is_err()
        );
        let sel_opts = ColumnOptions {
            choices: vec![
                SelectOption::new("Todo", None),
                SelectOption::new("Done", None),
            ],
            ..Default::default()
        };
        assert_eq!(
            engine
                .evaluate_default_formula("s", ColType::SingleSelect, &sel_opts, "'Todo'", &leap_clock)
                .unwrap(),
            CellValue::Text("Todo".into())
        );
        assert!(
            engine
                .evaluate_default_formula("s", ColType::SingleSelect, &sel_opts, "'Invalid'", &leap_clock)
                .is_err()
        );
        assert_eq!(
            engine
                .evaluate_default_formula("m", ColType::MultiSelect, &sel_opts, "['Todo', 'Done', 'Todo']", &leap_clock)
                .unwrap(),
            CellValue::MultiSelect(vec!["Todo".into(), "Done".into()])
        );
        assert!(
            engine
                .evaluate_default_formula("m", ColType::MultiSelect, &sel_opts, "[123]", &leap_clock)
                .is_err()
        );
        // Forbidden row context rejected statically
        for forbidden in ["row.title", "children.length", "parent.id", "descendants.length", "ref('a')"] {
            assert!(
                engine
                    .evaluate_default_formula("t", ColType::Text, &opts, forbidden, &leap_clock)
                    .is_err(),
                "expected `{forbidden}` to be rejected in default_formula"
            );
        }
        // Infinite loop times out safely and worker remains usable afterwards
        assert!(
            engine
                .evaluate_default_formula("i", ColType::Integer, &opts, "while (true) {}", &leap_clock)
                .is_err()
        );
        assert_eq!(
            engine
                .evaluate_default_formula("i", ColType::Integer, &opts, "1 + 2", &leap_clock)
                .unwrap(),
            CellValue::Integer(3)
        );
    }

    #[test]
    fn trigger_plan_dag_cycle_and_validation() {
        let mut schema = TableSchema {
            id: 1,
            name: "tasks".into(),
            display_name: "Tasks".into(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "status".into(),
                    display_name: "Status".into(),
                    col_type: ColType::SingleSelect,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        choices: vec![
                            crate::model::SelectOption::new("Todo", None),
                            crate::model::SelectOption::new("Done", None),
                        ],
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "finish_date".into(),
                    display_name: "Finish Date".into(),
                    col_type: ColType::Date,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        trigger_formula: Some(
                            "row.status === 'Done' ? (value ?? today()) : value".into(),
                        ),
                        trigger_watch_columns: vec!["status".into()],
                        trigger_on_create: true,
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 1,
                },
                ColumnSchema {
                    id: 3,
                    table_id: 1,
                    name: "summary".into(),
                    display_name: "Summary".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        trigger_formula: Some(
                            "row.finish_date ? concat('Done on ', row.finish_date) : old.summary"
                                .into(),
                        ),
                        trigger_watch_columns: vec!["finish_date".into()],
                        trigger_on_create: true,
                        ..Default::default()
                    },
                    width_px: 160.0,
                    position: 2,
                },
                ColumnSchema {
                    id: 4,
                    table_id: 1,
                    name: "virt_calc".into(),
                    display_name: "Calc".into(),
                    col_type: ColType::Formula,
                    is_formula: true,
                    formula_expr: Some("1 + 1".into()),
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 100.0,
                    position: 3,
                },
            ],
        };

        // Valid topological DAG: finish_date before summary
        let plan = TriggerPlan::build(&schema).expect("valid trigger DAG");
        assert_eq!(
            plan.ordered.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["finish_date", "summary"]
        );

        // Evaluate cascade update: status -> Done triggers finish_date -> summary in one pass
        let engine = FormulaEngine::new();
        let clock = FormulaClock::from_local_date(NaiveDate::from_ymd_opt(2026, 12, 28).unwrap());
        let old_row = BTreeMap::from([
            ("status".into(), CellValue::Text("Todo".into())),
            ("finish_date".into(), CellValue::Null),
            ("summary".into(), CellValue::Null),
        ]);
        let mut patch = BTreeMap::from([("status".into(), CellValue::Text("Done".into()))]);
        let explicit = HashSet::from(["status".to_string()]);
        engine.apply_trigger_formulas_for_update(&schema, &old_row, &mut patch, &explicit, &clock);
        assert_eq!(
            patch.get("finish_date"),
            Some(&CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 28).unwrap()))
        );
        assert_eq!(
            patch.get("summary"),
            Some(&CellValue::Text("Done on 2026-12-28".into()))
        );

        // Explicit write wins: finish_date explicitly set is NOT overwritten by trigger
        let custom_date = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let mut patch_explicit = BTreeMap::from([
            ("status".into(), CellValue::Text("Done".into())),
            ("finish_date".into(), CellValue::Date(custom_date)),
        ]);
        let explicit_both = HashSet::from(["status".to_string(), "finish_date".to_string()]);
        engine.apply_trigger_formulas_for_update(
            &schema,
            &old_row,
            &mut patch_explicit,
            &explicit_both,
            &clock,
        );
        assert_eq!(
            patch_explicit.get("finish_date"),
            Some(&CellValue::Date(custom_date))
        );
        // Downstream summary still sees the explicit finish_date!
        assert_eq!(
            patch_explicit.get("summary"),
            Some(&CellValue::Text("Done on 2026-12-01".into()))
        );

        // Cycle rejection: status watches summary -> status -> finish_date -> summary -> status
        let mut cyclic = schema.clone();
        cyclic.columns[0].options.trigger_formula = Some("'Done'".into());
        cyclic.columns[0].options.trigger_watch_columns = vec!["summary".into()];
        let err = TriggerPlan::build(&cyclic).expect_err("must reject trigger cycle");
        assert!(matches!(err, CoreError::FormulaCycle(_)));

        // Virtual formula column reference rejected
        let mut virt_ref = schema.clone();
        virt_ref.columns[2].options.trigger_formula = Some("String(row.virt_calc)".into());
        assert!(TriggerPlan::build(&virt_ref).is_err());

        // Self-watch rejected
        schema.columns[1].options.trigger_watch_columns = vec!["finish_date".into()];
        assert!(TriggerPlan::build(&schema).is_err());
    }

    #[test]
    fn unified_quickjs_string_math_and_variadic_min_max_helpers_work_across_all_formula_modes() {
        let engine = FormulaEngine::new();
        let opts = ColumnOptions::default();
        let clock = FormulaClock::from_local_date(NaiveDate::from_ymd_opt(2026, 12, 24).unwrap());

        // 1. Default-value formula mode: full parity for string & math helpers
        assert_eq!(
            engine
                .evaluate_default_formula(
                    "title",
                    ColType::Text,
                    &opts,
                    "upper(trim('  hello  ')) + '-' + lower('WORLD')",
                    &clock,
                )
                .unwrap(),
            CellValue::Text("HELLO-world".into())
        );
        assert_eq!(
            engine
                .evaluate_default_formula(
                    "score",
                    ColType::Number,
                    &opts,
                    "round(clamp(max(1, 3.456), 0, 10), 2)",
                    &clock,
                )
                .unwrap(),
            CellValue::Number(3.46)
        );
        assert_eq!(
            engine
                .evaluate_default_formula(
                    "qty",
                    ColType::Integer,
                    &opts,
                    "floor(3.9) + ceil(1.1) + abs(-5) - min(2, 4)",
                    &clock,
                )
                .unwrap(),
            CellValue::Integer(8)
        );
        assert_eq!(
            engine
                .evaluate_default_formula(
                    "d",
                    ColType::Integer,
                    &opts,
                    "days_between('2026-12-20', today())",
                    &clock,
                )
                .unwrap(),
            CellValue::Integer(4)
        );
        // Null/edge safety
        assert_eq!(
            engine
                .evaluate_default_formula("t", ColType::Text, &opts, "upper(null) + lower(undefined) + trim(null)", &clock)
                .unwrap(),
            CellValue::Null
        );
        assert_eq!(
            engine
                .evaluate_default_formula("n", ColType::Number, &opts, "min([])", &clock)
                .unwrap(),
            CellValue::Null
        );
        assert_eq!(
            engine
                .evaluate_default_formula("n", ColType::Number, &opts, "max()", &clock)
                .unwrap(),
            CellValue::Null
        );
        assert!(
            engine
                .evaluate_default_formula("n", ColType::Number, &opts, "clamp(5, 10, 1)", &clock)
                .is_err()
        );

        // 2. Virtual formula column mode: both array and variadic min/max + string/math helpers
        let schema = TableSchema {
            id: 1,
            name: "items".into(),
            display_name: "Items".into(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "raw", ColType::Text),
                col(2, "a", ColType::Number),
                col(3, "b", ColType::Number),
                formula_col(4, "norm", "upper(trim(row.raw))"),
                formula_col(5, "hi_var", "max(row.a, row.b)"),
                formula_col(6, "lo_arr", "min([row.a, row.b, null])"),
                formula_col(7, "math_mix", "floor(row.a) + ceil(row.b) + abs(-3)"),
            ],
        };
        let mut snap = TableSnapshot::new(
            schema,
            vec![row(
                1,
                None,
                vec![
                    ("raw", CellValue::Text("  tea  ".into())),
                    ("a", CellValue::Number(3.7)),
                    ("b", CellValue::Number(1.2)),
                ],
            )],
        );
        engine
            .evaluate_snapshot_with_clock(&mut snap, &RefTableIndex::default(), &clock)
            .unwrap();
        assert_eq!(snap.computed.get(&(1, 4)), Some(&CellValue::Text("TEA".into())));
        assert_eq!(snap.computed.get(&(1, 5)), Some(&CellValue::Number(3.7)));
        assert_eq!(snap.computed.get(&(1, 6)), Some(&CellValue::Number(1.2)));
        assert_eq!(snap.computed.get(&(1, 7)), Some(&CellValue::Integer(8)));

        // 3. Trigger formula mode shares the exact same QuickJS helpers
        let trigger_row = BTreeMap::from([("raw".into(), CellValue::Text("  Done  ".into()))]);
        let trig_res = engine
            .evaluate_trigger_formula(
                "norm",
                ColType::Text,
                &opts,
                "lower(trim(row.raw))",
                &trigger_row,
                None,
                &CellValue::Null,
                &clock,
            )
            .unwrap();
        assert_eq!(trig_res, TriggerEvalOutcome::Set(CellValue::Text("done".into())));
    }

    #[test]
    fn trigger_formula_undefined_keeps_value_while_null_clears() {
        let engine = FormulaEngine::new();
        let clock = FormulaClock::from_local_date(NaiveDate::from_ymd_opt(2026, 12, 29).unwrap());
        let opts = ColumnOptions::default();

        // Direct evaluation: undefined -> Keep, null -> Set(Null)
        let row_todo = BTreeMap::from([("status".into(), CellValue::Text("Todo".into()))]);
        let row_done = BTreeMap::from([("status".into(), CellValue::Text("Done".into()))]);
        let existing_date = CellValue::Date(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap());

        assert_eq!(
            engine
                .evaluate_trigger_formula(
                    "finish_date",
                    ColType::Date,
                    &opts,
                    "row.status === 'Done' ? today() : undefined",
                    &row_todo,
                    None,
                    &existing_date,
                    &clock,
                )
                .unwrap(),
            TriggerEvalOutcome::Keep
        );
        // Statement-form trigger without return when condition is false also yields undefined -> Keep
        assert_eq!(
            engine
                .evaluate_trigger_formula(
                    "finish_date",
                    ColType::Date,
                    &opts,
                    "if (row.status === 'Done') { return today(); }",
                    &row_todo,
                    None,
                    &existing_date,
                    &clock,
                )
                .unwrap(),
            TriggerEvalOutcome::Keep
        );
        assert_eq!(
            engine
                .evaluate_trigger_formula(
                    "finish_date",
                    ColType::Date,
                    &opts,
                    "row.status === 'Done' ? today() : null",
                    &row_todo,
                    None,
                    &existing_date,
                    &clock,
                )
                .unwrap(),
            TriggerEvalOutcome::Set(CellValue::Null)
        );
        assert_eq!(
            engine
                .evaluate_trigger_formula(
                    "finish_date",
                    ColType::Date,
                    &opts,
                    "if (row.status === 'Done') { return today(); }",
                    &row_done,
                    None,
                    &CellValue::Null,
                    &clock,
                )
                .unwrap(),
            TriggerEvalOutcome::Set(CellValue::Date(
                NaiveDate::from_ymd_opt(2026, 12, 29).unwrap()
            ))
        );

        // End-to-end update pass: undefined preserves existing value & does NOT cascade; null clears & cascades
        let schema = TableSchema {
            id: 1,
            name: "tasks".into(),
            display_name: "Tasks".into(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "status".into(),
                    display_name: "Status".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "keep_on_reopen".into(),
                    display_name: "Keep On Reopen".into(),
                    col_type: ColType::Date,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        trigger_formula: Some(
                            "if (row.status === 'Done') { return today(); }".into(),
                        ),
                        trigger_watch_columns: vec!["status".into()],
                        trigger_on_create: true,
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 1,
                },
                ColumnSchema {
                    id: 3,
                    table_id: 1,
                    name: "clear_on_reopen".into(),
                    display_name: "Clear On Reopen".into(),
                    col_type: ColType::Date,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        trigger_formula: Some(
                            "row.status === 'Done' ? today() : null".into(),
                        ),
                        trigger_watch_columns: vec!["status".into()],
                        trigger_on_create: true,
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 2,
                },
            ],
        };

        let old_row = BTreeMap::from([
            ("status".into(), CellValue::Text("Done".into())),
            ("keep_on_reopen".into(), existing_date.clone()),
            ("clear_on_reopen".into(), existing_date.clone()),
        ]);
        let mut patch = BTreeMap::from([("status".into(), CellValue::Text("Todo".into()))]);
        let explicit = HashSet::from(["status".to_string()]);
        engine.apply_trigger_formulas_for_update(&schema, &old_row, &mut patch, &explicit, &clock);

        // `keep_on_reopen` returned undefined -> NOT touched in patch (original value preserved)
        assert!(!patch.contains_key("keep_on_reopen"));
        // `clear_on_reopen` returned null -> explicitly cleared in patch
        assert_eq!(patch.get("clear_on_reopen"), Some(&CellValue::Null));

        // Create pass: default value present -> undefined keeps default, null clears default
        let mut create_vals = BTreeMap::from([
            ("status".into(), CellValue::Text("Todo".into())),
            ("keep_on_reopen".into(), existing_date.clone()),
            ("clear_on_reopen".into(), existing_date.clone()),
        ]);
        let create_explicit = HashSet::from(["status".to_string()]);
        let warns =
            engine.apply_trigger_formulas_for_create(&schema, &mut create_vals, &create_explicit, &clock);
        assert!(warns.is_empty());
        assert_eq!(create_vals.get("keep_on_reopen"), Some(&existing_date));
        assert_eq!(create_vals.get("clear_on_reopen"), Some(&CellValue::Null));
    }

    #[test]
    fn trigger_eval_limit_aborts_entire_batch_without_partial_writes() {
        let engine = FormulaEngine::new();
        let clock = FormulaClock::from_local_date(NaiveDate::from_ymd_opt(2026, 12, 29).unwrap());

        let build_fanout_schema = |trigger_count: usize| -> TableSchema {
            let mut columns = vec![ColumnSchema {
                id: 1,
                table_id: 1,
                name: "src".into(),
                display_name: "Source".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                formula_version: 1,
                options: ColumnOptions::default(),
                width_px: 120.0,
                position: 0,
            }];
            for i in 0..trigger_count {
                columns.push(ColumnSchema {
                    id: (i + 2) as i64,
                    table_id: 1,
                    name: format!("t_{i}"),
                    display_name: format!("T {i}"),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        trigger_formula: Some(format!("row.src ? row.src + '_{i}' : undefined")),
                        trigger_watch_columns: vec!["src".into()],
                        trigger_on_create: true,
                        ..Default::default()
                    },
                    width_px: 100.0,
                    position: (i + 1) as i32,
                });
            }
            TableSchema {
                id: 1,
                name: "fanout".into(),
                display_name: "Fanout".into(),
                tree_enabled: false,
                primary_col_id: Some(1),
                columns,
            }
        };

        // Exactly MAX_TRIGGER_EVALS_PER_WRITE (32) triggers succeed with all 32 applied and 0 warnings
        let schema_ok = build_fanout_schema(MAX_TRIGGER_EVALS_PER_WRITE);
        let mut create_ok = BTreeMap::from([("src".into(), CellValue::Text("go".into()))]);
        let explicit = HashSet::from(["src".to_string()]);
        let warns_ok = engine.apply_trigger_formulas_for_create(
            &schema_ok,
            &mut create_ok,
            &explicit,
            &clock,
        );
        assert!(warns_ok.is_empty(), "32 evals should succeed without warnings");
        assert_eq!(create_ok.len(), 1 + MAX_TRIGGER_EVALS_PER_WRITE);
        assert_eq!(create_ok.get("t_0"), Some(&CellValue::Text("go_0".into())));
        assert_eq!(
            create_ok.get(&format!("t_{}", MAX_TRIGGER_EVALS_PER_WRITE - 1)),
            Some(&CellValue::Text(format!(
                "go_{}",
                MAX_TRIGGER_EVALS_PER_WRITE - 1
            )))
        );

        // MAX_TRIGGER_EVALS_PER_WRITE + 1 (33) triggers: discard ENTIRE batch (zero partial results)
        let schema_over = build_fanout_schema(MAX_TRIGGER_EVALS_PER_WRITE + 1);
        let mut create_over = BTreeMap::from([("src".into(), CellValue::Text("go".into()))]);
        let warns_create = engine.apply_trigger_formulas_for_create(
            &schema_over,
            &mut create_over,
            &explicit,
            &clock,
        );
        assert_eq!(warns_create.len(), 1);
        assert_eq!(warns_create[0].kind, TriggerWarningKind::EvalLimitExceeded);
        // Only explicit `src` remains; none of t_0..t_32 were partially applied!
        assert_eq!(create_over.len(), 1);
        assert!(!create_over.contains_key("t_0"));

        // Same atomic abort on update pass
        let old_row = BTreeMap::from([("src".into(), CellValue::Text("old".into()))]);
        let mut patch_over = BTreeMap::from([("src".into(), CellValue::Text("new".into()))]);
        let warns_update = engine.apply_trigger_formulas_for_update(
            &schema_over,
            &old_row,
            &mut patch_over,
            &explicit,
            &clock,
        );
        assert_eq!(warns_update.len(), 1);
        assert_eq!(warns_update[0].kind, TriggerWarningKind::EvalLimitExceeded);
        assert_eq!(patch_over.len(), 1);
        assert!(!patch_over.contains_key("t_0"));
    }

    #[test]
    fn trigger_plan_build_failure_and_single_col_eval_failure_emit_warnings() {
        let engine = FormulaEngine::new();
        let clock = FormulaClock::from_local_date(NaiveDate::from_ymd_opt(2026, 12, 29).unwrap());

        // 1. TriggerPlan::build failure (unknown watch column) emits PlanBuildFailed
        let broken_plan_schema = TableSchema {
            id: 1,
            name: "broken".into(),
            display_name: "Broken".into(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "status".into(),
                    display_name: "Status".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "out".into(),
                    display_name: "Out".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        trigger_formula: Some("'x'".into()),
                        trigger_watch_columns: vec!["ghost_col".into()],
                        trigger_on_create: true,
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 1,
                },
            ],
        };
        let mut vals = BTreeMap::from([("status".into(), CellValue::Text("Done".into()))]);
        let explicit = HashSet::from(["status".to_string()]);
        let warns = engine.apply_trigger_formulas_for_create(
            &broken_plan_schema,
            &mut vals,
            &explicit,
            &clock,
        );
        assert_eq!(warns.len(), 1);
        assert_eq!(warns[0].kind, TriggerWarningKind::PlanBuildFailed);
        assert!(!vals.contains_key("out"));

        // 2. Single-column eval failure emits EvalFailed while healthy sibling still writes
        let partial_fail_schema = TableSchema {
            id: 2,
            name: "partial".into(),
            display_name: "Partial".into(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 2,
                    name: "status".into(),
                    display_name: "Status".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 2,
                    name: "bad_date".into(),
                    display_name: "Bad Date".into(),
                    col_type: ColType::Date,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        trigger_formula: Some("'not-a-date'".into()),
                        trigger_watch_columns: vec!["status".into()],
                        trigger_on_create: true,
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 1,
                },
                ColumnSchema {
                    id: 3,
                    table_id: 2,
                    name: "good_note".into(),
                    display_name: "Good Note".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        trigger_formula: Some("concat('status=', row.status)".into()),
                        trigger_watch_columns: vec!["status".into()],
                        trigger_on_create: true,
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 2,
                },
            ],
        };
        let old_row = BTreeMap::from([("status".into(), CellValue::Text("Todo".into()))]);
        let mut patch = BTreeMap::from([("status".into(), CellValue::Text("Done".into()))]);
        let warns = engine.apply_trigger_formulas_for_update(
            &partial_fail_schema,
            &old_row,
            &mut patch,
            &explicit,
            &clock,
        );
        assert_eq!(warns.len(), 1);
        assert_eq!(warns[0].kind, TriggerWarningKind::EvalFailed);
        assert_eq!(warns[0].column.as_deref(), Some("bad_date"));
        assert!(!patch.contains_key("bad_date"));
        assert_eq!(
            patch.get("good_note"),
            Some(&CellValue::Text("status=Done".into()))
        );
    }

    #[test]
    fn trigger_column_ref_diagnostics_expose_physical_cols_and_suggest_case_fixes() {
        let schema = TableSchema {
            id: 1,
            name: "tasks".into(),
            display_name: "Tasks".into(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                col(1, "status", ColType::Text),
                col(2, "finish_date", ColType::Date),
                formula_col(3, "total_calc", "1 + 1"),
            ],
        };
        let cols = trigger_addressable_column_names(&schema);
        assert_eq!(cols, vec!["status".to_string(), "finish_date".to_string()]);

        // Valid references produce zero issues
        assert!(
            diagnose_trigger_column_refs_for_schema(
                "row.status === 'Done' ? (old.finish_date ?? today()) : undefined",
                &schema,
            )
            .is_empty()
        );

        // Case mismatch & camelCase mismatch produce exact suggestions; completely unknown has None
        let issues = diagnose_trigger_column_refs_for_schema(
            "row.Status === 'Done' && old.finishDate == null ? row.unknownCol : undefined",
            &schema,
        );
        assert_eq!(
            issues,
            vec![
                TriggerColumnRefIssue {
                    root: "row".into(),
                    referenced: "Status".into(),
                    suggestion: Some("status".into()),
                },
                TriggerColumnRefIssue {
                    root: "old".into(),
                    referenced: "finishDate".into(),
                    suggestion: Some("finish_date".into()),
                },
                TriggerColumnRefIssue {
                    root: "row".into(),
                    referenced: "unknownCol".into(),
                    suggestion: None,
                },
            ]
        );
    }
}

#[cfg(test)]
mod autocomplete_tests {
    use super::*;
    use crate::model::{ColumnOptions, SelectOption};

    fn autocomplete_test_schema() -> TableSchema {
        TableSchema {
            id: 10,
            name: "orders".into(),
            display_name: "Orders".into(),
            tree_enabled: true,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 10,
                    name: "title".into(),
                    display_name: "标题".into(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 180.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 10,
                    name: "status".into(),
                    display_name: "状态".into(),
                    col_type: ColType::SingleSelect,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        choices: vec![
                            SelectOption::new("Todo", None),
                            SelectOption::new("In Progress", None),
                            SelectOption::new("进行中", None),
                            SelectOption::new("Won't Fix", None),
                            SelectOption::new("Say \"Hi\"", None),
                            SelectOption::new("Done", None),
                        ],
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 1,
                },
                ColumnSchema {
                    id: 3,
                    table_id: 10,
                    name: "tags".into(),
                    display_name: "标签".into(),
                    col_type: ColType::MultiSelect,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        choices: vec![
                            SelectOption::new("Urgent", None),
                            SelectOption::new("Backend", None),
                            SelectOption::new("Frontend", None),
                        ],
                        ..Default::default()
                    },
                    width_px: 140.0,
                    position: 2,
                },
                ColumnSchema {
                    id: 4,
                    table_id: 10,
                    name: "finish_date".into(),
                    display_name: "完成日期".into(),
                    col_type: ColType::Date,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 3,
                },
                // Non-JS-identifier physical column names (spaces, hyphens, leading digits)
                ColumnSchema {
                    id: 5,
                    table_id: 10,
                    name: "due date".into(),
                    display_name: "截止时间".into(),
                    col_type: ColType::Date,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 4,
                },
                ColumnSchema {
                    id: 6,
                    table_id: 10,
                    name: "task-priority".into(),
                    display_name: "优先级".into(),
                    col_type: ColType::SingleSelect,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        choices: vec![
                            SelectOption::new("P0", None),
                            SelectOption::new("P1", None),
                        ],
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 5,
                },
                ColumnSchema {
                    id: 7,
                    table_id: 10,
                    name: "1st_quarter".into(),
                    display_name: "第一季度".into(),
                    col_type: ColType::Number,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 6,
                },
                ColumnSchema {
                    id: 8,
                    table_id: 10,
                    name: "qty".into(),
                    display_name: "qty".into(),
                    col_type: ColType::Integer,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 100.0,
                    position: 7,
                },
                // Virtual columns (formula + system timestamp)
                ColumnSchema {
                    id: 9,
                    table_id: 10,
                    name: "total_calc".into(),
                    display_name: "total_calc".into(),
                    col_type: ColType::Formula,
                    is_formula: true,
                    formula_expr: Some("row.qty * 2".into()),
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 8,
                },
                ColumnSchema {
                    id: 10,
                    table_id: 10,
                    name: "created_at".into(),
                    display_name: "创建时间".into(),
                    col_type: ColType::CreatedAt,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 140.0,
                    position: 9,
                },
            ],
        }
    }

    fn apply_completion(before_cursor: &str, item: &FormulaCompletionItem) -> String {
        format!("{}{}", &before_cursor[..item.replace_start], item.insert_text)
    }

    #[test]
    fn autocomplete_js_identifier_and_member_formatting() {
        assert!(is_valid_js_identifier("status"));
        assert!(is_valid_js_identifier("_private"));
        assert!(is_valid_js_identifier("$col2"));
        assert!(!is_valid_js_identifier(""));
        assert!(!is_valid_js_identifier("due date"));
        assert!(!is_valid_js_identifier("task-priority"));
        assert!(!is_valid_js_identifier("1st_quarter"));
        assert!(!is_valid_js_identifier("状态"));

        assert_eq!(format_formula_member_access("row", "status", false), "row.status");
        assert_eq!(format_formula_member_access("old", "status", true), "old?.status");
        assert_eq!(
            format_formula_member_access("row", "due date", false),
            r#"row["due date"]"#
        );
        assert_eq!(
            format_formula_member_access("old", "task-priority", false),
            r#"old["task-priority"]"#
        );
        assert_eq!(
            format_formula_member_access("row", "1st_quarter", false),
            r#"row["1st_quarter"]"#
        );
        assert_eq!(
            format_formula_member_access("old", "due date", true),
            r#"old?.["due date"]"#
        );
        assert_eq!(
            format_formula_member_access("row", r#"a"b"#, false),
            r#"row["a\"b"]"#
        );
    }

    #[test]
    fn autocomplete_row_and_old_columns_fuzzy_and_invalid_js_idents() {
        let schema = autocomplete_test_schema();

        // Trigger: `row.` lists only physical columns (excludes virtual formula & created_at)
        let items = formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "row.");
        assert!(items.iter().all(|i| i.kind == FormulaCompletionKind::Column));
        let inserts: Vec<&str> = items.iter().map(|i| i.insert_text.as_str()).collect();
        assert!(inserts.contains(&"row.status"));
        assert!(inserts.contains(&r#"row["due date"]"#));
        assert!(inserts.contains(&r#"row["task-priority"]"#));
        assert!(inserts.contains(&r#"row["1st_quarter"]"#));
        assert!(!inserts.contains(&"row.total_calc"));
        assert!(!inserts.contains(&"row.created_at"));

        // Label format: `展示名 (物理名)` when distinct, plain `物理名` when equal
        let status_item = items.iter().find(|i| i.insert_text == "row.status").unwrap();
        assert_eq!(status_item.label, "状态 (status)");
        let qty_item = items.iter().find(|i| i.insert_text == "row.qty").unwrap();
        assert_eq!(qty_item.label, "qty");

        // Fuzzy filter by Chinese display name (`row.完日` -> `完成日期 (finish_date)`)
        let before = "if (row.完日";
        let zh_items = formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, before);
        assert_eq!(zh_items.len(), 1);
        assert_eq!(zh_items[0].label, "完成日期 (finish_date)");
        assert_eq!(apply_completion(before, &zh_items[0]), "if (row.finish_date");

        // Fuzzy filter by physical name subsequence (`row.fd` -> `finish_date`)
        let fd_items = formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "row.fd");
        assert_eq!(fd_items[0].insert_text, "row.finish_date");

        // Non-JS identifier column names via `row.` and `old.`
        let space_items =
            formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "if (row.截止");
        assert_eq!(space_items.len(), 1);
        assert_eq!(space_items[0].label, "截止时间 (due date)");
        assert_eq!(
            apply_completion("if (row.截止", &space_items[0]),
            r#"if (row["due date"]"#
        );

        let hyphen_items =
            formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "old.task-");
        assert_eq!(hyphen_items.len(), 1);
        assert_eq!(
            apply_completion("old.task-", &hyphen_items[0]),
            r#"old["task-priority"]"#
        );

        let digit_items =
            formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "old.1st");
        assert_eq!(digit_items.len(), 1);
        assert_eq!(
            apply_completion("old.1st", &digit_items[0]),
            r#"old["1st_quarter"]"#
        );

        // Optional chaining preserved on `old?.`
        let opt_items =
            formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "old?.due");
        assert_eq!(
            apply_completion("old?.due", &opt_items[0]),
            r#"old?.["due date"]"#
        );

        // Subtraction `row.qty-tod` (no column matches `qty-tod`) still completes `today()`!
        let sub_items =
            formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "row.qty-tod");
        assert_eq!(sub_items[0].insert_text, "today()");
        assert_eq!(apply_completion("row.qty-tod", &sub_items[0]), "row.qty-today()");

        // Formula & Summary contexts include virtual columns on `row.` and `parent.`
        for ctx in [FormulaAutocompleteContext::Formula, FormulaAutocompleteContext::Summary] {
            let f_items = formula_autocomplete_candidates(&schema, ctx, "row.");
            let f_inserts: Vec<&str> = f_items.iter().map(|i| i.insert_text.as_str()).collect();
            assert!(f_inserts.contains(&"row.total_calc"));
            assert!(f_inserts.contains(&"row.created_at"));

            let p_items = formula_autocomplete_candidates(&schema, ctx, "parent.st");
            assert_eq!(p_items[0].insert_text, "parent.status");
        }
    }

    #[test]
    fn autocomplete_context_isolation_across_all_five_contexts() {
        let schema = autocomplete_test_schema();

        let top_labels = |ctx: FormulaAutocompleteContext| -> Vec<String> {
            formula_autocomplete_candidates(&schema, ctx, "")
                .into_iter()
                .map(|c| c.label)
                .collect()
        };

        // 1. Trigger: has `row`, `old`, `value`, helpers like `today()`; NO `children`/`parent`/`descendants`/`ref`/`sum`
        let trig = top_labels(FormulaAutocompleteContext::Trigger);
        assert!(trig.contains(&"row".to_string()));
        assert!(trig.contains(&"old".to_string()));
        assert!(trig.contains(&"value".to_string()));
        assert!(trig.contains(&"today()".to_string()));
        assert!(!trig.contains(&"children".to_string()));
        assert!(!trig.contains(&"parent".to_string()));
        assert!(!trig.contains(&"descendants".to_string()));
        assert!(!trig.contains(&"ref(colName)".to_string()));
        assert!(!trig.contains(&"sum(arr)".to_string()));

        // 2. Default: NO top-level variables at all; helpers like `today()` available; `row.`/`old.` empty
        let def = top_labels(FormulaAutocompleteContext::Default);
        for forbidden in ["row", "old", "value", "children", "parent", "descendants", "ref(colName)", "sum(arr)"] {
            assert!(!def.contains(&forbidden.to_string()), "Default must not expose `{forbidden}`");
        }
        assert!(def.contains(&"today()".to_string()));
        assert!(def.contains(&"addDays(date, days)".to_string()));
        assert!(formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Default, "row.").is_empty());
        assert!(formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Default, "old.").is_empty());

        // 3. Formula & 4. Summary: `row`, `children`, `parent`, `descendants`, `ref(colName)`, `sum(arr)`, `today()`; NO `old` / `value`
        for ctx in [FormulaAutocompleteContext::Formula, FormulaAutocompleteContext::Summary] {
            let labels = top_labels(ctx);
            assert!(labels.contains(&"row".to_string()));
            assert!(labels.contains(&"children".to_string()));
            assert!(labels.contains(&"parent".to_string()));
            assert!(labels.contains(&"descendants".to_string()));
            assert!(labels.contains(&"ref(colName)".to_string()));
            assert!(labels.contains(&"sum(arr)".to_string()));
            assert!(labels.contains(&"today()".to_string()));
            assert!(!labels.contains(&"old".to_string()), "{ctx:?} must not expose `old`");
            assert!(!labels.contains(&"value".to_string()), "{ctx:?} must not expose `value`");
            assert!(formula_autocomplete_candidates(&schema, ctx, "old.").is_empty());
            assert!(formula_autocomplete_candidates(&schema, ctx, "old.st").is_empty());
            assert!(formula_autocomplete_candidates(&schema, ctx, "old.状态").is_empty());
        }

        // 5. Unit: `row` + standard helpers; NO `old`, `value`, `children`, `parent`, `descendants`, `ref`
        let unit = top_labels(FormulaAutocompleteContext::Unit);
        assert!(unit.contains(&"row".to_string()));
        assert!(unit.contains(&"today()".to_string()));
        for forbidden in ["old", "value", "children", "parent", "descendants", "ref(colName)", "sum(arr)"] {
            assert!(!unit.contains(&forbidden.to_string()), "Unit must not expose `{forbidden}`");
        }
        assert!(formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Unit, "old.").is_empty());
        assert!(!formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Unit, "row.").is_empty());

        // Every sandbox function includes signature & bilingual descriptions
        let trig_fns: Vec<FormulaCompletionItem> =
            formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "tod");
        let today_item = trig_fns.iter().find(|i| i.insert_text == "today()").unwrap();
        assert_eq!(today_item.kind, FormulaCompletionKind::Function);
        assert_eq!(today_item.detail.as_deref(), Some("today()"));
        assert!(today_item.desc_en.as_deref().is_some_and(|s| !s.is_empty()));
        assert!(today_item.desc_zh.as_deref().is_some_and(|s| !s.is_empty()));
    }

    #[test]
    fn autocomplete_select_option_values_in_comparison_quotes() {
        let schema = autocomplete_test_schema();

        // SingleSelect with all 4 comparison operators and both single & double quotes
        for (op, quote) in [
            ("==", '"'),
            ("===", '\''),
            ("!=", '"'),
            ("!==", '\''),
        ] {
            let before = format!("row.status {op} {quote}");
            let items = formula_autocomplete_candidates(
                &schema,
                FormulaAutocompleteContext::Trigger,
                &before,
            );
            assert_eq!(items.len(), 6, "failed for `{before}`");
            assert!(items.iter().all(|i| i.kind == FormulaCompletionKind::SelectOption));
            let done = items.iter().find(|i| i.label == "Done").unwrap();
            // Insert text omits opening & closing quotes so auto-closed quote is never duplicated
            assert_eq!(done.insert_text, "Done");
            let simulated_auto_closed = format!("{}{}{}", &before[..done.replace_start], done.insert_text, quote);
            assert_eq!(simulated_auto_closed, format!("row.status {op} {quote}Done{quote}"));
        }

        // Quote-aware escaping: single-quote escapes `'`, double-quote escapes `"`
        let sq_before = "row.status === 'Won";
        let sq_items = formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, sq_before);
        assert_eq!(sq_items.len(), 1);
        assert_eq!(sq_items[0].label, "Won't Fix");
        assert_eq!(sq_items[0].insert_text, r"Won\'t Fix");
        assert_eq!(
            format!("{}{}'", &sq_before[..sq_items[0].replace_start], sq_items[0].insert_text),
            r"row.status === 'Won\'t Fix'"
        );

        let dq_before = r#"row.status === "Say"#;
        let dq_items = formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, dq_before);
        assert_eq!(dq_items.len(), 1);
        assert_eq!(dq_items[0].label, r#"Say "Hi""#);
        assert_eq!(dq_items[0].insert_text, r#"Say \"Hi\""#);

        // CJK option fuzzy filter inside quotes
        let zh_before = r#"row.status == "进"#;
        let zh_items = formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Formula, zh_before);
        assert_eq!(zh_items.len(), 1);
        assert_eq!(zh_items[0].insert_text, "进行中");
        assert_eq!(
            format!("{}{}\"", &zh_before[..zh_items[0].replace_start], zh_items[0].insert_text),
            r#"row.status == "进行中""#
        );

        // MultiSelect column completion
        let ms_before = "row.tags != 'Ur";
        let ms_items = formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Formula, ms_before);
        assert_eq!(ms_items.len(), 1);
        assert_eq!(ms_items[0].insert_text, "Urgent");

        // Invalid JS identifier column accessed via bracket notation before `==`
        let br_before = r#"row["task-priority"] === ""#;
        let br_items = formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, br_before);
        let labels: Vec<&str> = br_items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["P0", "P1"]);

        // `old.status == "` works in Trigger, rejected in Formula & Default
        assert!(!formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, r#"old.status == ""#).is_empty());
        assert!(formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Formula, r#"old.status == ""#).is_empty());
        assert!(formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Default, r#"row.status == ""#).is_empty());

        // Non-select column, single `=`, backtick, chained `foo.row.status`, and closed quote must not pop up
        for no_popup in [
            r#"row.title == ""#,
            r#"row.status = ""#,
            "row.status == `",
            r#"foo.row.status == ""#,
            r#"row.status == "Done""#,
        ] {
            assert!(
                formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, no_popup).is_empty(),
                "expected no popup for `{no_popup}`"
            );
        }
    }

    #[test]
    fn autocomplete_suppressed_in_strings_comments_and_non_expression_positions() {
        let schema = autocomplete_test_schema();

        for suppressed in [
            "// row.",
            "// today",
            r#"// row.status == ""#,
            "/* row.",
            "/* today",
            "/*/",
            r#""row."#,
            "'today",
            "`row.",
            r#"concat("row."#,
            r#"row.status == "Done" && "row."#,
            r#"row.title == "a\"row."#,
            "foo.",
            "foo.st",
            "row.status.to",
            "foo.row.",
            "42",
            "today()",
            "'Done'",
            "row.status ",
        ] {
            let items = formula_autocomplete_candidates(
                &schema,
                FormulaAutocompleteContext::Trigger,
                suppressed,
            );
            assert!(
                items.is_empty(),
                "expected empty completions for `{suppressed}`, got {:?}",
                items.iter().map(|i| &i.label).collect::<Vec<_>>()
            );
        }

        // Closed comments resume normal completion
        assert!(
            !formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "// note\nrow.")
                .is_empty()
        );
        assert!(
            !formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "/* note */ row.")
                .is_empty()
        );
        assert!(
            formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, "return tod")
                .iter()
                .any(|i| i.insert_text == "today()")
        );
    }

    #[test]
    fn autocomplete_multiselect_includes_option_values() {
        let mut schema = autocomplete_test_schema();
        // Add a non-JS-identifier MultiSelect column to test bracket + `.includes(`
        schema.columns.push(ColumnSchema {
            id: 20,
            table_id: 1,
            name: "my-labels".to_string(),
            display_name: "自定义标签".to_string(),
            col_type: ColType::MultiSelect,
            is_formula: false,
            formula_expr: None,
            formula_version: 0,
            options: ColumnOptions {
                choices: vec![
                    SelectOption::new("Frontend", None),
                    SelectOption::new("Backend", None),
                    SelectOption::new("Q&A", None),
                ],
                ..Default::default()
            },
            width_px: 140.0,
            position: 20,
        });

        // Double & single quotes with `.includes(` and optional chaining `?.includes(`
        for before in [
            r#"row.tags.includes(""#,
            "row.tags.includes('",
            r#"row.tags?.includes(""#,
            "row?.tags?.includes('",
            r#"(row.tags ?? []).includes(""#,
            "(row.tags || []).includes('",
        ] {
            let items = formula_autocomplete_candidates(
                &schema,
                FormulaAutocompleteContext::Trigger,
                before,
            );
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(
                labels,
                vec!["Urgent", "Backend", "Frontend"],
                "unexpected candidates for `{before}`"
            );
            assert!(items.iter().all(|i| i.kind == FormulaCompletionKind::SelectOption));
        }

        // Fuzzy filter inside `.includes(...)`
        let fuzzy = formula_autocomplete_candidates(
            &schema,
            FormulaAutocompleteContext::Formula,
            r#"row.tags.includes("ba"#,
        );
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].insert_text, "Backend");
        assert_eq!(
            format!("{}{}\")", &r#"row.tags.includes("ba"#[..fuzzy[0].replace_start], fuzzy[0].insert_text),
            r#"row.tags.includes("Backend")"#
        );

        // Bracket-notation MultiSelect column with `.includes(` and `?.includes(`
        for before in [
            r#"row["my-labels"].includes(""#,
            r#"row?.["my-labels"]?.includes('"#,
        ] {
            let items = formula_autocomplete_candidates(
                &schema,
                FormulaAutocompleteContext::Trigger,
                before,
            );
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(labels, vec!["Frontend", "Backend", "Q&A"]);
        }

        // Context isolation: `old.tags.includes("` works in Trigger, rejected in Formula/Default;
        // `parent.tags.includes("` works in Formula/Summary, rejected in Trigger/Unit
        assert!(!formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, r#"old.tags.includes(""#).is_empty());
        assert!(formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Formula, r#"old.tags.includes(""#).is_empty());
        assert!(formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Default, r#"row.tags.includes(""#).is_empty());
        assert!(!formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Formula, r#"parent.tags.includes(""#).is_empty());
        assert!(!formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Summary, r#"parent.tags.includes(""#).is_empty());
        assert!(formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, r#"parent.tags.includes(""#).is_empty());
        assert!(formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Unit, r#"parent.tags.includes(""#).is_empty());

        // Non-MultiSelect columns (SingleSelect/Text), chained roots, second argument, or closed quotes must NOT trigger
        for no_popup in [
            r#"row.status.includes(""#,
            r#"row.title.includes(""#,
            r#"foo.row.tags.includes(""#,
            r#"row.tags.includes("Urgent", ""#,
            r#"row.tags.includes("Urgent")"#,
            "row.tags.includes(`",
        ] {
            assert!(
                formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Trigger, no_popup).is_empty(),
                "expected no popup for `{no_popup}`"
            );
        }
    }

    #[test]
    fn autocomplete_and_trigger_helper_catalogs_are_consistent() {
        use std::collections::BTreeSet;

        // 1. AUTOCOMPLETE_SANDBOX_FUNCTIONS has unique names
        let mut ac_all = BTreeSet::new();
        let mut ac_non_agg = BTreeSet::new();
        for spec in AUTOCOMPLETE_SANDBOX_FUNCTIONS {
            assert!(
                ac_all.insert(spec.name),
                "duplicate function `{}` in AUTOCOMPLETE_SANDBOX_FUNCTIONS",
                spec.name
            );
            if !spec.aggregate_only {
                ac_non_agg.insert(spec.name);
            }
        }

        // 2. Every function referenced by TRIGGER_FORMULA_HELPERS (signatures & snippets)
        // must exist in non-aggregate AUTOCOMPLETE_SANDBOX_FUNCTIONS (no aggregate leak).
        let mut trigger_fns = BTreeSet::new();
        for helper in TRIGGER_FORMULA_HELPERS {
            for part in helper.signature.split('/') {
                let fn_name = part
                    .trim()
                    .split('(')
                    .next()
                    .expect("signature must contain `(`")
                    .trim();
                assert!(
                    ac_non_agg.contains(fn_name),
                    "TRIGGER_FORMULA_HELPERS signature `{}` references `{fn_name}`, missing from non-aggregate AUTOCOMPLETE_SANDBOX_FUNCTIONS",
                    helper.signature
                );
                trigger_fns.insert(fn_name);
            }
            let snippet_fn = helper
                .snippet
                .trim()
                .split('(')
                .next()
                .expect("snippet must contain `(`")
                .trim();
            assert!(
                ac_non_agg.contains(snippet_fn),
                "TRIGGER_FORMULA_HELPERS snippet `{}` references `{snippet_fn}`, missing from non-aggregate AUTOCOMPLETE_SANDBOX_FUNCTIONS",
                helper.snippet
            );
        }
        assert!(!trigger_fns.is_empty());

        // 3. Under `native`, verify exact 1-to-1 parity between AUTOCOMPLETE_SANDBOX_FUNCTIONS
        // and the public (non-`__`) top-level `function <name>(` set defined in HELPER_PRELUDE.
        #[cfg(feature = "native")]
        {
            let mut prelude_public_fns = BTreeSet::new();
            for line in HELPER_PRELUDE.lines() {
                let trimmed = line.trim_start();
                if let Some(rest) = trimmed.strip_prefix("function ") {
                    let name = rest
                        .split('(')
                        .next()
                        .expect("function declaration must contain `(`")
                        .trim();
                    if !name.is_empty() && !name.starts_with("__") {
                        assert!(
                            prelude_public_fns.insert(name),
                            "duplicate public function `{name}` in HELPER_PRELUDE"
                        );
                    }
                }
            }
            assert_eq!(
                ac_all, prelude_public_fns,
                "AUTOCOMPLETE_SANDBOX_FUNCTIONS must stay strictly in sync with HELPER_PRELUDE public functions"
            );
            for fn_name in &trigger_fns {
                assert!(
                    prelude_public_fns.contains(fn_name),
                    "TRIGGER_FORMULA_HELPERS function `{fn_name}` missing from HELPER_PRELUDE"
                );
            }
        }
    }

    #[test]
    fn autocomplete_unit_context_exposes_is_same_and_formula_columns() {
        let mut schema = autocomplete_test_schema();
        schema.columns.push(ColumnSchema {
            id: 99,
            table_id: 1,
            name: "is_finished".into(),
            display_name: "Is Finished".into(),
            col_type: ColType::Formula,
            is_formula: true,
            formula_expr: Some("row.status === 'Done'".into()),
            formula_version: 1,
            options: ColumnOptions::default(),
            position: 99,
            width_px: 120.0,
        });

        let fn_items = formula_autocomplete_candidates(
            &schema,
            FormulaAutocompleteContext::Unit,
            "isSa",
        );
        assert!(
            fn_items
                .iter()
                .any(|i| i.kind == FormulaCompletionKind::Function && i.insert_text == "isSame("),
            "expected isSame( in Unit autocomplete: {fn_items:?}"
        );

        let col_items = formula_autocomplete_candidates(
            &schema,
            FormulaAutocompleteContext::Unit,
            "row.is_f",
        );
        assert!(
            col_items
                .iter()
                .any(|i| i.kind == FormulaCompletionKind::Column && i.insert_text == "row.is_finished"),
            "expected formula column row.is_finished in Unit autocomplete: {col_items:?}"
        );

        let opt_items = formula_autocomplete_candidates(
            &schema,
            FormulaAutocompleteContext::Unit,
            r#"row.status === ""#,
        );
        assert!(!opt_items.is_empty());
        assert!(
            formula_autocomplete_candidates(&schema, FormulaAutocompleteContext::Unit, "old.")
                .is_empty()
        );
    }

    #[cfg(feature = "native")]
    #[test]
    fn is_same_helper_covers_units_cross_year_week_and_invalid_inputs() {
        let engine = FormulaEngine::new();
        let clock = FormulaClock::from_local_date(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap());
        let opts = ColumnOptions::default();

        let eval_bool = |expr: &str| -> bool {
            match engine
                .evaluate_default_formula("flag", ColType::Boolean, &opts, expr, &clock)
                .unwrap_or_else(|e| panic!("expr `{expr}` failed: {e}"))
            {
                CellValue::Boolean(b) => b,
                other => panic!("expected boolean for `{expr}`, got {other:?}"),
            }
        };

        // day
        assert!(eval_bool("isSame('2026-12-31', '2026-12-31', 'day')"));
        assert!(eval_bool("isSame('2026-12-31T08:00:00Z', '2026-12-31 23:59:59', 'day')"));
        assert!(!eval_bool("isSame('2026-12-31', '2027-01-01', 'day')"));

        // week (Monday-start via startOfWeek, including cross-year week 2026-12-31 / 2027-01-01)
        assert!(eval_bool("isSame('2026-12-31', '2027-01-01', 'week')"));
        assert!(eval_bool("isSame('2026-12-28', '2027-01-03', 'week')")); // Mon..Sun same week
        assert!(!eval_bool("isSame('2026-12-27', '2026-12-28', 'week')")); // Sun vs next Mon
        assert!(!eval_bool("isSame('2027-01-03', '2027-01-04', 'week')")); // Sun vs next Mon
        assert!(eval_bool("isSame('2026-12-31', today(), 'week')"));

        // month
        assert!(eval_bool("isSame('2026-12-01', '2026-12-31', 'month')"));
        assert!(!eval_bool("isSame('2026-12-31', '2027-01-01', 'month')"));
        assert!(!eval_bool("isSame('2025-12-15', '2026-12-15', 'month')"));

        // year
        assert!(eval_bool("isSame('2026-01-01', '2026-12-31', 'year')"));
        assert!(!eval_bool("isSame('2026-12-31', '2027-01-01', 'year')"));

        // case-insensitive unit
        assert!(eval_bool("isSame('2026-12-31', '2027-01-01', ' WEEK ')"));

        // null / undefined / invalid date / unknown unit safely return false
        assert!(!eval_bool("isSame(null, '2026-12-31', 'day')"));
        assert!(!eval_bool("isSame('2026-12-31', null, 'day')"));
        assert!(!eval_bool("isSame(undefined, '2026-12-31', 'week')"));
        assert!(!eval_bool("isSame('2026-12-31', undefined, 'month')"));
        assert!(!eval_bool("isSame('not-a-date', '2026-12-31', 'day')"));
        assert!(!eval_bool("isSame('2026-02-30', '2026-02-28', 'month')"));
        assert!(!eval_bool("isSame('2026-12-31', '2026-12-31', 'quarter')"));
        assert!(!eval_bool("isSame('2026-12-31', '2026-12-31', '')"));
        assert!(!eval_bool("isSame('2026-12-31', '2026-12-31', null)"));
        assert!(!eval_bool("isSame('2026-12-31', '2026-12-31', 123)"));
    }
}
