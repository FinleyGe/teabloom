#![cfg_attr(target_family = "wasm", allow(dead_code))]

use gpui_kit::component::input::InputState;
use gpui_kit::{App, AppContext as _, Entity, Subscription, Task, Window};
#[cfg(not(target_family = "wasm"))]
use teabloom_core::{StorageConfig, TeabloomConfig};
use teabloom_core::{
    CellValue, ColType, ColumnOptions, ColumnSchema, ColumnUpdatePatch, ConditionalStyleRule,
    DataFileFormat, ExportScope, ImportMappingConfig, ImportValidationReport, NewColumnDef,
    NewTableDef, ParsedImportTable, RowId, SelectOption, StyleConditionOp, StyleTarget, ViewType,
    validate_column_name_for_type, validate_table_name,
};

use crate::date_picker::DatePickerState;
use crate::formula_autocomplete::FormulaAutocompleteState;
use crate::i18n::{Locale, current_locale};
use crate::markdown_editor::TeabloomMarkdownEditor;

pub const PHYSICAL_COL_TYPES: &[ColType] = &[
    ColType::Text,
    ColType::Url,
    ColType::Integer,
    ColType::Number,
    ColType::Boolean,
    ColType::Date,
    ColType::SingleSelect,
    ColType::MultiSelect,
    ColType::Attachment,
    ColType::Reference,
];

pub const ADDABLE_COL_TYPES: &[ColType] = &[
    ColType::Text,
    ColType::Url,
    ColType::Integer,
    ColType::Number,
    ColType::Boolean,
    ColType::Date,
    ColType::CreatedAt,
    ColType::UpdatedAt,
    ColType::SingleSelect,
    ColType::MultiSelect,
    ColType::Attachment,
    ColType::Reference,
];

pub fn col_type_label(ty: ColType, locale: Locale) -> &'static str {
    locale.col_type_label(ty)
}

/// Convert a human-readable title into a safe `snake_case` SQL identifier candidate.
pub fn slugify_identifier(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        return String::new();
    }
    let prefixed = if trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        format!("t_{trimmed}")
    } else {
        trimmed
    };
    prefixed.chars().take(60).collect()
}

/// Ensure a generated SQL column identifier is unique within a table by appending
/// `_2`, `_3`, … while staying within the 60-character identifier budget.
pub fn deduplicate_column_name<F>(base: &str, exists: F) -> String
where
    F: Fn(&str) -> bool,
{
    if !exists(base) {
        return base.to_string();
    }
    for n in 2usize..=9999 {
        let suffix = format!("_{n}");
        let max_prefix_len = 60usize.saturating_sub(suffix.len());
        let prefix: String = base.chars().take(max_prefix_len).collect();
        let trimmed = prefix.trim_end_matches('_');
        let stem = if trimmed.is_empty() { "col" } else { trimmed };
        let candidate = format!("{stem}{suffix}");
        if !exists(&candidate) {
            return candidate;
        }
    }
    base.to_string()
}

pub fn parse_choices_csv(raw: &str) -> Vec<SelectOption> {
    const PALETTE: &[&str] = &["blue", "green", "amber", "purple", "red", "slate"];
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, val)| SelectOption::new(val, Some(PALETTE[i % PALETTE.len()])))
        .collect()
}

pub enum ActiveSheet {
    CreateTable(CreateTableForm),
    RenameTable(RenameTableForm),
    ViewForm(ViewForm),
    ExportTable(ExportTableForm),
    ImportTable(ImportTableForm),
    MarkdownFocus(MarkdownFocusForm),
}

pub struct MarkdownFocusForm {
    pub table_name: String,
    pub row_id: RowId,
    pub col_name: String,
    pub row_title: String,
    pub col_display_name: String,
    pub editor: Entity<TeabloomMarkdownEditor>,
    pub read_only: bool,
    pub _subscriptions: Vec<Subscription>,
}

impl ActiveSheet {
    /// Returns the table name if this sheet is bound to a specific table's schema/snapshot
    /// (such as `ExportTable`, `ImportTable`, or `MarkdownFocus`).
    pub fn bound_table_name(&self) -> Option<&str> {
        match self {
            ActiveSheet::ExportTable(f) => Some(&f.table_name),
            ActiveSheet::ImportTable(f) => Some(&f.table_name),
            ActiveSheet::MarkdownFocus(f) => Some(&f.table_name),
            _ => None,
        }
    }

    /// True when this sheet is bound to a table other than `active_table_name`.
    pub fn is_mismatched_for_table(&self, active_table_name: &str) -> bool {
        self.bound_table_name()
            .is_some_and(|bound| bound != active_table_name)
    }
}

pub struct ExportTableForm {
    pub table_name: String,
    pub format: DataFileFormat,
    pub scope: ExportScope,
    pub include_formulas: bool,
    pub include_hierarchy: bool,
    pub exclude_hidden_columns: bool,
    pub submitting: bool,
    pub error: Option<String>,
}

impl ExportTableForm {
    pub fn new(table_name: String, tree_enabled: bool) -> Self {
        Self {
            table_name,
            format: DataFileFormat::Csv,
            scope: ExportScope::CurrentView,
            include_formulas: true,
            include_hierarchy: tree_enabled,
            exclude_hidden_columns: true,
            submitting: false,
            error: None,
        }
    }
}

pub struct ImportTableForm {
    pub table_name: String,
    pub file_name: String,
    pub parsed: ParsedImportTable,
    pub mapping: ImportMappingConfig,
    pub report: ImportValidationReport,
    pub submitting: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsSection {
    #[default]
    General,
    Workspaces,
    Database,
    Storage,
    Mcp,
    Plugins,
    Workspace,
    Developer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpClientTarget {
    #[default]
    Delta,
    ClaudeCode,
    Cursor,
}

impl McpClientTarget {
    pub fn label(self) -> &'static str {
        match self {
            Self::Delta => "Delta",
            Self::ClaudeCode => "Claude Code",
            Self::Cursor => "Cursor",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpTransportPreset {
    #[default]
    Stdio,
    Http,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum McpBinaryStatus {
    #[default]
    Checking,
    Found {
        path: String,
        version: String,
    },
    NotFound,
}

pub struct McpSettingsState {
    pub client: McpClientTarget,
    pub transport: McpTransportPreset,
    pub status: McpBinaryStatus,
}

impl Default for McpSettingsState {
    fn default() -> Self {
        Self {
            client: McpClientTarget::Delta,
            transport: McpTransportPreset::Stdio,
            status: McpBinaryStatus::Checking,
        }
    }
}

/// Resolve the `teabloom-mcp` binary path: first alongside the current executable
/// (covers `Teabloom.app/Contents/MacOS/teabloom-mcp` and `target/{debug,release}/teabloom-mcp`),
/// then on `PATH`.
pub fn resolve_teabloom_mcp_binary() -> Option<std::path::PathBuf> {
    let bin_name = if cfg!(windows) {
        "teabloom-mcp.exe"
    } else {
        "teabloom-mcp"
    };

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(bin_name);
        if sibling.is_file() {
            return Some(sibling);
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(bin_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Generate a credential-free MCP client configuration snippet.
///
/// Never embeds raw `DATABASE_URL` passwords or real `TEABLOOM_MCP_TOKEN` secrets.
pub fn build_mcp_config_snippet(
    client: McpClientTarget,
    transport: McpTransportPreset,
    binary_path: &str,
) -> String {
    let cmd = if binary_path.trim().is_empty() {
        "teabloom-mcp"
    } else {
        binary_path.trim()
    };

    match transport {
        McpTransportPreset::Stdio => match client {
            McpClientTarget::Delta | McpClientTarget::ClaudeCode | McpClientTarget::Cursor => {
                serde_json::to_string_pretty(&serde_json::json!({
                    "mcpServers": {
                        "teabloom": {
                            "command": cmd,
                            "args": []
                        }
                    }
                }))
                .unwrap_or_default()
            }
        },
        McpTransportPreset::Http => match client {
            McpClientTarget::Delta | McpClientTarget::ClaudeCode => {
                serde_json::to_string_pretty(&serde_json::json!({
                    "mcpServers": {
                        "teabloom": {
                            "type": "http",
                            "url": "http://127.0.0.1:8787/mcp",
                            "headers": {
                                "Authorization": "Bearer <YOUR_TEABLOOM_MCP_TOKEN>"
                            }
                        }
                    }
                }))
                .unwrap_or_default()
            }
            McpClientTarget::Cursor => {
                serde_json::to_string_pretty(&serde_json::json!({
                    "mcpServers": {
                        "teabloom": {
                            "url": "http://127.0.0.1:8787/mcp",
                            "headers": {
                                "Authorization": "Bearer <YOUR_TEABLOOM_MCP_TOKEN>"
                            }
                        }
                    }
                }))
                .unwrap_or_default()
            }
        },
    }
}

pub fn build_mcp_http_launch_command(binary_path: &str) -> String {
    let cmd = if binary_path.trim().is_empty() {
        "teabloom-mcp"
    } else {
        binary_path.trim()
    };
    format!("TEABLOOM_MCP_TOKEN=\"<YOUR_TEABLOOM_MCP_TOKEN>\" \"{cmd}\" --http 127.0.0.1:8787")
}

pub fn build_claude_code_cli_command(binary_path: &str) -> String {
    let cmd = if binary_path.trim().is_empty() {
        "teabloom-mcp"
    } else {
        binary_path.trim()
    };
    format!("claude mcp add teabloom -- \"{cmd}\"")
}

pub struct DraftColumnInput {
    pub id_input: Entity<InputState>,
    pub title_input: Entity<InputState>,
    pub col_type: ColType,
    pub choices_input: Entity<InputState>,
    pub ref_table: Option<String>,
    pub stepper: bool,
    pub markdown: bool,
}

impl DraftColumnInput {
    pub fn new(
        default_id: &str,
        default_title: &str,
        col_type: ColType,
        default_ref: Option<String>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let locale = current_locale(cx);
        let id_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(locale.ph_col_id());
            if !default_id.is_empty() {
                s.set_value(default_id, window, cx);
            }
            s
        });
        let title_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(locale.ph_col_title());
            if !default_title.is_empty() {
                s.set_value(default_title, window, cx);
            }
            s
        });
        let choices_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale.ph_choices())
        });
        Self {
            id_input,
            title_input,
            col_type,
            choices_input,
            ref_table: default_ref,
            stepper: false,
            markdown: false,
        }
    }

    pub fn build_def(&self, cx: &App) -> Result<NewColumnDef, String> {
        let locale = current_locale(cx);
        let raw_title = self.title_input.read(cx).value().trim().to_string();
        let raw_id = self.id_input.read(cx).value().trim().to_string();
        let name = if raw_id.is_empty() {
            slugify_identifier(&raw_title)
        } else {
            raw_id
        };
        if name.is_empty() {
            return Err(locale
                .pick(
                    "Every column needs a valid identifier (snake_case).",
                    "每一列都需要有效的标识（snake_case）。",
                )
                .to_string());
        }
        validate_column_name_for_type(&name, self.col_type).map_err(|e| e.to_string())?;
        let display_name = if raw_title.is_empty() {
            name.clone()
        } else {
            raw_title
        };

        let mut options = ColumnOptions::default();
        match self.col_type {
            ColType::SingleSelect | ColType::MultiSelect => {
                options.choices = parse_choices_csv(&self.choices_input.read(cx).value());
            }
            ColType::Reference => {
                let target = self
                    .ref_table
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| match locale {
                        Locale::En => {
                            format!("Reference column `{name}` requires a target table.")
                        }
                        Locale::ZhCn => format!("关联列 `{name}` 需要选择一个目标表。"),
                    })?;
                options.ref_table = Some(target.to_string());
            }
            ColType::Integer | ColType::Number => {
                options.stepper = self.stepper;
            }
            ColType::Text => {
                options.markdown = self.markdown;
            }
            _ => {}
        }

        let width_px = match self.col_type {
            ColType::Text | ColType::Url => 220.0,
            ColType::Boolean => 76.0,
            ColType::Integer | ColType::Number => 110.0,
            ColType::Date => 120.0,
            ColType::CreatedAt | ColType::UpdatedAt => 148.0,
            ColType::SingleSelect | ColType::MultiSelect | ColType::Reference => 140.0,
            ColType::Attachment => 200.0,
            ColType::Formula => 120.0,
        };

        Ok(NewColumnDef {
            name,
            display_name,
            col_type: self.col_type,
            is_formula: false,
            formula_expr: None,
            options,
            width_px,
        })
    }
}

pub struct CreateTableForm {
    pub display_name_input: Entity<InputState>,
    pub table_id_input: Entity<InputState>,
    pub tree_enabled: bool,
    pub show_advanced: bool,
    pub columns: Vec<DraftColumnInput>,
    pub error: Option<String>,
    pub submitting: bool,
}

impl CreateTableForm {
    pub fn new(default_ref: Option<String>, window: &mut Window, cx: &mut App) -> Self {
        let locale = current_locale(cx);
        let display_name_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder(locale.ph_table_name());
            s.focus(window, cx);
            s
        });
        let table_id_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale.ph_table_id())
        });
        let initial_col = DraftColumnInput::new(
            "title",
            locale.pick("Title", "标题"),
            ColType::Text,
            default_ref,
            window,
            cx,
        );
        Self {
            display_name_input,
            table_id_input,
            tree_enabled: true,
            show_advanced: false,
            columns: vec![initial_col],
            error: None,
            submitting: false,
        }
    }

    pub fn build_table_def(&self, cx: &App) -> Result<NewTableDef, String> {
        let locale = current_locale(cx);
        let display_raw = self.display_name_input.read(cx).value().trim().to_string();
        let id_raw = self.table_id_input.read(cx).value().trim().to_string();
        let mut name = if id_raw.is_empty() {
            slugify_identifier(&display_raw)
        } else {
            id_raw
        };
        if name.is_empty() && !display_raw.is_empty() {
            let hash = display_raw
                .bytes()
                .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
            name = format!("tbl_{:06x}", hash & 0x00ff_ffff);
        }
        if name.is_empty() {
            return Err(locale
                .pick("Enter a table name.", "请输入表名称。")
                .to_string());
        }
        validate_table_name(&name).map_err(|e| e.to_string())?;
        let display_name = if display_raw.is_empty() {
            name.clone()
        } else {
            display_raw
        };
        if self.columns.is_empty() {
            return Err(locale
                .pick("Add at least one column.", "请至少添加一列。")
                .to_string());
        }
        let mut columns = Vec::with_capacity(self.columns.len());
        let mut seen = std::collections::HashSet::new();
        for draft in &self.columns {
            let def = draft.build_def(cx)?;
            if !seen.insert(def.name.clone()) {
                return Err(match locale {
                    Locale::En => format!("Duplicate column identifier `{}`.", def.name),
                    Locale::ZhCn => format!("列标识 `{}` 重复。", def.name),
                });
            }
            columns.push(def);
        }
        let primary_column_name = columns.first().map(|c| c.name.clone());
        Ok(NewTableDef {
            name,
            display_name,
            tree_enabled: self.tree_enabled,
            primary_column_name,
            columns,
        })
    }
}

pub struct RenameTableForm {
    pub table_name: String,
    pub display_name_input: Entity<InputState>,
    pub tree_enabled: bool,
    pub error: Option<String>,
    pub submitting: bool,
}

impl RenameTableForm {
    pub fn new(
        table_name: String,
        current_display: &str,
        tree_enabled: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let locale = current_locale(cx);
        let display_name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(locale.field_display_name());
            s.set_value(current_display, window, cx);
            s.focus(window, cx);
            s
        });
        Self {
            table_name,
            display_name_input,
            tree_enabled,
            error: None,
            submitting: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DefaultValueMode {
    #[default]
    Fixed,
    Formula,
}

pub struct QuickAddColumnForm {
    pub display_name_input: Entity<InputState>,
    pub col_type: ColType,
    pub choices_input: Entity<InputState>,
    pub unit_input: Entity<InputState>,
    pub default_mode: DefaultValueMode,
    pub default_value_input: Entity<InputState>,
    pub default_formula_input: Entity<InputState>,
    pub default_formula_ac: Entity<FormulaAutocompleteState>,
    pub default_formula_preview: Option<Result<String, String>>,
    pub default_formula_preview_seq: u64,
    pub trigger_formula_input: Entity<InputState>,
    pub trigger_formula_ac: Entity<FormulaAutocompleteState>,
    pub trigger_watch_columns: Vec<String>,
    pub trigger_on_create: bool,
    pub trigger_formula_preview: Option<Result<String, String>>,
    pub trigger_preview_context: Option<String>,
    pub trigger_formula_preview_seq: u64,
    pub trigger_formula_preview_task: Option<Task<()>>,
    pub trigger_ref_issues: Vec<teabloom_core::TriggerColumnRefIssue>,
    pub show_trigger_help: bool,
    pub ref_table: Option<String>,
    pub stepper: bool,
    pub markdown: bool,
    pub error: Option<String>,
    pub submitting: bool,
    pub _subscriptions: Vec<Subscription>,
}

impl QuickAddColumnForm {
    pub fn new(default_ref: Option<String>, window: &mut Window, cx: &mut App) -> Self {
        let locale = current_locale(cx);
        let display_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(locale.ph_col_title()));
        let choices_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale.ph_choices())
        });
        let unit_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale.formula_unit_placeholder())
        });
        let default_value_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale.ph_default_value())
        });
        let default_formula_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale.ph_default_formula(ColType::Text))
        });
        let default_formula_ac = cx.new(|cx| {
            FormulaAutocompleteState::new(
                default_formula_input.clone(),
                teabloom_core::FormulaAutocompleteContext::Default,
                |_| Vec::new(),
                window,
                cx,
            )
        });
        let trigger_formula_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale.ph_trigger_formula())
        });
        let trigger_formula_ac = cx.new(|cx| {
            FormulaAutocompleteState::new(
                trigger_formula_input.clone(),
                teabloom_core::FormulaAutocompleteContext::Trigger,
                |_| Vec::new(),
                window,
                cx,
            )
        });
        Self {
            display_name_input,
            col_type: ColType::Text,
            choices_input,
            unit_input,
            default_mode: DefaultValueMode::Fixed,
            default_value_input,
            default_formula_input,
            default_formula_ac,
            default_formula_preview: None,
            default_formula_preview_seq: 0,
            trigger_formula_input,
            trigger_formula_ac,
            trigger_watch_columns: Vec::new(),
            trigger_on_create: false,
            trigger_formula_preview: None,
            trigger_preview_context: None,
            trigger_formula_preview_seq: 0,
            trigger_formula_preview_task: None,
            trigger_ref_issues: Vec::new(),
            show_trigger_help: false,
            ref_table: default_ref,
            stepper: false,
            markdown: false,
            error: None,
            submitting: false,
            _subscriptions: Vec::new(),
        }
    }

    pub fn build_default_formula_preview_request(
        &self,
        cx: &App,
    ) -> Option<teabloom_core::protocol::PreviewDefaultFormulaRequest> {
        if self.default_mode != DefaultValueMode::Formula
            || !teabloom_core::supports_default_formula(self.col_type)
        {
            return None;
        }
        let raw = self.default_formula_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return None;
        }
        let mut options = ColumnOptions::default();
        if matches!(self.col_type, ColType::SingleSelect | ColType::MultiSelect) {
            options.choices = parse_choices_csv(&self.choices_input.read(cx).value());
        }
        let col_name = {
            let s = slugify_identifier(self.display_name_input.read(cx).value().trim());
            if s.is_empty() { "column".to_string() } else { s }
        };
        Some(teabloom_core::protocol::PreviewDefaultFormulaRequest {
            col_name,
            col_type: self.col_type,
            formula_expr: raw,
            options,
            local_date: Some(teabloom_core::FormulaClock::now().local_date_string()),
        })
    }

    pub fn preview_default_formula_with(
        &self,
        formula: &teabloom_core::FormulaEngine,
        cx: &App,
    ) -> Option<Result<String, String>> {
        let req = self.build_default_formula_preview_request(cx)?;
        Some(
            formula
                .validate_default_formula(&req.col_name, req.col_type, &req.options, &req.formula_expr)
                .map(|val| {
                    if val.is_null() {
                        "null".to_string()
                    } else {
                        val.display_string()
                    }
                })
                .map_err(|e| e.to_string()),
        )
    }

    pub fn build_trigger_formula_preview_request(
        &self,
        sample_row: &std::collections::BTreeMap<String, CellValue>,
        cx: &App,
    ) -> Option<teabloom_core::protocol::PreviewTriggerFormulaRequest> {
        if !teabloom_core::supports_trigger_formula(self.col_type) {
            return None;
        }
        let raw = self.trigger_formula_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return None;
        }
        let mut options = ColumnOptions {
            trigger_formula: Some(raw.clone()),
            trigger_watch_columns: self.trigger_watch_columns.clone(),
            trigger_on_create: self.trigger_on_create,
            ..Default::default()
        };
        if matches!(self.col_type, ColType::SingleSelect | ColType::MultiSelect) {
            options.choices = parse_choices_csv(&self.choices_input.read(cx).value());
        }
        let col_name = {
            let s = slugify_identifier(self.display_name_input.read(cx).value().trim());
            if s.is_empty() {
                "column".to_string()
            } else {
                s
            }
        };
        let sample_value = sample_row
            .get(&col_name)
            .cloned()
            .unwrap_or(CellValue::Null);
        Some(teabloom_core::protocol::PreviewTriggerFormulaRequest {
            col_name,
            col_type: self.col_type,
            formula_expr: raw,
            options,
            sample_row: sample_row.clone(),
            sample_old: Some(sample_row.clone()),
            sample_value,
            local_date: Some(teabloom_core::FormulaClock::now().local_date_string()),
        })
    }

    pub fn build_column_def(&self, cx: &App) -> Result<NewColumnDef, String> {
        let locale = current_locale(cx);
        let mut raw_title = self.display_name_input.read(cx).value().trim().to_string();
        if raw_title.is_empty() {
            if self.col_type.is_system_timestamp() {
                raw_title = locale.col_type_label(self.col_type).to_string();
            } else {
                return Err(locale
                    .pick("Enter a column name.", "请输入列名。")
                    .to_string());
            }
        }
        let mut name = slugify_identifier(&raw_title);
        if name.is_empty() {
            if self.col_type == ColType::CreatedAt {
                name = "created_time".to_string();
            } else if self.col_type == ColType::UpdatedAt {
                name = "updated_time".to_string();
            } else {
                // Non-ASCII column names (e.g. Chinese) get a deterministic safe SQL identifier.
                let hash = raw_title
                    .bytes()
                    .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
                name = format!("col_{:06x}", hash & 0x00ff_ffff);
            }
        }
        validate_column_name_for_type(&name, self.col_type).map_err(|e| e.to_string())?;

        let unit = {
            let u = self.unit_input.read(cx).value().trim().to_string();
            if u.is_empty() { None } else { Some(u) }
        };

        let mut options = ColumnOptions {
            unit,
            ..Default::default()
        };
        match self.col_type {
            ColType::SingleSelect | ColType::MultiSelect => {
                options.choices = parse_choices_csv(&self.choices_input.read(cx).value());
            }
            ColType::Reference => {
                let target = self
                    .ref_table
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        locale
                            .pick(
                                "Select a target table for this reference column.",
                                "请为关联列选择目标表。",
                            )
                            .to_string()
                    })?;
                options.ref_table = Some(target.to_string());
            }
            ColType::Integer | ColType::Number => {
                options.stepper = self.stepper;
            }
            ColType::Text => {
                options.markdown = self.markdown;
            }
            _ => {}
        }

        if !self.col_type.is_virtual() {
            if self.default_mode == DefaultValueMode::Formula
                && teabloom_core::supports_default_formula(self.col_type)
            {
                let raw_formula = self.default_formula_input.read(cx).value().trim().to_string();
                if !raw_formula.is_empty() {
                    teabloom_core::validate_default_formula_static(
                        &name,
                        self.col_type,
                        &raw_formula,
                    )
                    .map_err(|e| e.to_string())?;
                    if let Some(Err(err_msg)) = &self.default_formula_preview {
                        return Err(err_msg.clone());
                    }
                    options.default_formula = Some(raw_formula);
                    options.default_value = None;
                }
            } else {
                let raw_default = self.default_value_input.read(cx).value().trim().to_string();
                if !raw_default.is_empty() {
                    let parsed =
                        CellValue::parse_from_input(&name, self.col_type, &raw_default, &options)
                            .map_err(|e| e.to_string())?;
                    if !parsed.is_null() {
                        options.default_value = Some(parsed);
                        options.default_formula = None;
                    }
                }
            }
            if teabloom_core::supports_trigger_formula(self.col_type) {
                let raw_trigger = self.trigger_formula_input.read(cx).value().trim().to_string();
                if !raw_trigger.is_empty() {
                    teabloom_core::validate_trigger_formula_static(
                        &name,
                        self.col_type,
                        &raw_trigger,
                        &self.trigger_watch_columns,
                    )
                    .map_err(|e| e.to_string())?;
                    if let Some(Err(err_msg)) = &self.trigger_formula_preview {
                        return Err(err_msg.clone());
                    }
                    options.trigger_formula = Some(raw_trigger);
                    options.trigger_watch_columns = self.trigger_watch_columns.clone();
                    options.trigger_on_create = self.trigger_on_create;
                }
            }
        }

        let width_px = match self.col_type {
            ColType::Text | ColType::Url => 200.0,
            ColType::Boolean => 80.0,
            ColType::Integer | ColType::Number => 110.0,
            ColType::Date => 120.0,
            ColType::CreatedAt | ColType::UpdatedAt => 148.0,
            ColType::SingleSelect | ColType::MultiSelect | ColType::Reference => 140.0,
            ColType::Attachment => 200.0,
            ColType::Formula => 120.0,
        };

        Ok(NewColumnDef {
            name,
            display_name: raw_title,
            col_type: self.col_type,
            is_formula: false,
            formula_expr: None,
            options,
            width_px,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditColumnTab {
    #[default]
    General,
    Options,
    Styles,
}

pub struct EditColumnForm {
    pub col_name: String,
    pub original_type: ColType,
    pub is_formula: bool,
    pub active_tab: EditColumnTab,
    pub display_name_input: Entity<InputState>,
    pub col_type: ColType,
    pub choices: Vec<SelectOption>,
    pub new_choice_input: Entity<InputState>,
    pub selected_choice_idx: Option<usize>,
    pub unit_input: Entity<InputState>,
    pub default_mode: DefaultValueMode,
    pub default_value_input: Entity<InputState>,
    pub default_formula_input: Entity<InputState>,
    pub default_formula_ac: Entity<FormulaAutocompleteState>,
    pub default_formula_preview: Option<Result<String, String>>,
    pub default_formula_preview_seq: u64,
    pub trigger_formula_input: Entity<InputState>,
    pub trigger_formula_ac: Entity<FormulaAutocompleteState>,
    pub trigger_watch_columns: Vec<String>,
    pub trigger_on_create: bool,
    pub trigger_formula_preview: Option<Result<String, String>>,
    pub trigger_preview_context: Option<String>,
    pub trigger_formula_preview_seq: u64,
    pub trigger_formula_preview_task: Option<Task<()>>,
    pub trigger_ref_issues: Vec<teabloom_core::TriggerColumnRefIssue>,
    pub show_trigger_help: bool,
    pub ref_table: Option<String>,
    pub stepper: bool,
    pub markdown: bool,
    pub style_rules: Vec<ConditionalStyleRule>,
    pub draft_rule_op: StyleConditionOp,
    pub draft_rule_value_input: Entity<InputState>,
    pub draft_rule_target: StyleTarget,
    pub draft_rule_bg: Option<String>,
    pub draft_rule_text: Option<String>,
    pub draft_rule_bold: bool,
    pub draft_rule_strike: bool,
    pub confirm_delete: bool,
    pub error: Option<String>,
    pub submitting: bool,
    pub _subscriptions: Vec<Subscription>,
}

impl EditColumnForm {
    pub fn from_schema(
        col: &ColumnSchema,
        default_ref: Option<String>,
        initial_tab: EditColumnTab,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let locale = current_locale(cx);
        let display_name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(locale.ph_col_title());
            s.set_value(&col.display_name, window, cx);
            s
        });
        let new_choice_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale.ph_add_option())
        });
        let unit_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(locale.formula_unit_placeholder());
            if let Some(u) = &col.options.unit {
                s.set_value(u, window, cx);
            }
            s
        });
        let default_value_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(locale.ph_default_value());
            if let Some(dv) = &col.options.default_value {
                let text = dv.display_string();
                if !text.is_empty() {
                    s.set_value(&text, window, cx);
                }
            }
            s
        });
        let has_default_formula = col
            .options
            .default_formula
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && teabloom_core::supports_default_formula(col.col_type);
        let default_mode = if has_default_formula {
            DefaultValueMode::Formula
        } else {
            DefaultValueMode::Fixed
        };
        let default_formula_input = cx.new(|cx| {
            let mut s =
                InputState::new(window, cx).placeholder(locale.ph_default_formula(col.col_type));
            if let Some(df) = &col.options.default_formula
                && !df.trim().is_empty()
            {
                s.set_value(df, window, cx);
            }
            s
        });
        let default_formula_ac = cx.new(|cx| {
            FormulaAutocompleteState::new(
                default_formula_input.clone(),
                teabloom_core::FormulaAutocompleteContext::Default,
                |_| Vec::new(),
                window,
                cx,
            )
        });
        let trigger_formula_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(locale.ph_trigger_formula());
            if let Some(tf) = &col.options.trigger_formula
                && !tf.trim().is_empty()
            {
                s.set_value(tf, window, cx);
            }
            s
        });
        let trigger_formula_ac = cx.new(|cx| {
            FormulaAutocompleteState::new(
                trigger_formula_input.clone(),
                teabloom_core::FormulaAutocompleteContext::Trigger,
                |_| Vec::new(),
                window,
                cx,
            )
        });
        let draft_rule_value_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(locale.ph_style_rule_value())
        });
        let is_select = matches!(col.col_type, ColType::SingleSelect | ColType::MultiSelect);
        let active_tab = if initial_tab == EditColumnTab::Options && !is_select {
            EditColumnTab::General
        } else {
            initial_tab
        };
        let selected_choice_idx = if col.options.choices.is_empty() {
            None
        } else {
            Some(0)
        };
        Self {
            col_name: col.name.clone(),
            original_type: col.col_type,
            is_formula: col.is_formula || col.col_type == ColType::Formula,
            active_tab,
            display_name_input,
            col_type: col.col_type,
            choices: col.options.choices.clone(),
            new_choice_input,
            selected_choice_idx,
            unit_input,
            default_mode,
            default_value_input,
            default_formula_input,
            default_formula_ac,
            default_formula_preview: None,
            default_formula_preview_seq: 0,
            trigger_formula_input,
            trigger_formula_ac,
            trigger_watch_columns: col.options.trigger_watch_columns.clone(),
            trigger_on_create: col.options.trigger_on_create,
            trigger_formula_preview: None,
            trigger_preview_context: None,
            trigger_formula_preview_seq: 0,
            trigger_formula_preview_task: None,
            trigger_ref_issues: Vec::new(),
            show_trigger_help: false,
            ref_table: col.options.ref_table.clone().or(default_ref),
            stepper: col.options.stepper,
            markdown: col.options.markdown,
            style_rules: col.options.style_rules.clone(),
            draft_rule_op: if col.col_type == ColType::Boolean {
                StyleConditionOp::IsTrue
            } else {
                StyleConditionOp::Equals
            },
            draft_rule_value_input,
            draft_rule_target: StyleTarget::Cell,
            draft_rule_bg: Some("green".to_string()),
            draft_rule_text: Some("green".to_string()),
            draft_rule_bold: false,
            draft_rule_strike: false,
            confirm_delete: false,
            error: None,
            submitting: false,
            _subscriptions: Vec::new(),
        }
    }

    pub fn add_choice_from_input(&mut self, window: &mut Window, cx: &mut App) {
        const PALETTE: &[&str] = &["blue", "green", "amber", "purple", "red", "slate", "teal", "pink"];
        let raw = self.new_choice_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return;
        }
        if self.choices.iter().any(|c| c.value.eq_ignore_ascii_case(&raw)) {
            self.new_choice_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            return;
        }
        let color = PALETTE[self.choices.len() % PALETTE.len()];
        self.choices.push(SelectOption::new(raw, Some(color)));
        self.selected_choice_idx = Some(self.choices.len() - 1);
        self.new_choice_input
            .update(cx, |s, cx| s.set_value("", window, cx));
    }

    pub fn move_choice_up(&mut self, idx: usize) -> bool {
        reorder_choice_up(&mut self.choices, &mut self.selected_choice_idx, idx)
    }

    pub fn move_choice_down(&mut self, idx: usize) -> bool {
        reorder_choice_down(&mut self.choices, &mut self.selected_choice_idx, idx)
    }

    pub fn add_style_rule_from_draft(&mut self, window: &mut Window, cx: &mut App) {
        let val = self.draft_rule_value_input.read(cx).value().trim().to_string();
        if self.draft_rule_op.needs_value() && val.is_empty() {
            self.error = Some(
                current_locale(cx)
                    .pick("Enter a value for this style condition.", "请输入条件匹配值。")
                    .to_string(),
            );
            return;
        }
        if self.draft_rule_bg.is_none()
            && self.draft_rule_text.is_none()
            && !self.draft_rule_bold
            && !self.draft_rule_strike
        {
            self.error = Some(
                current_locale(cx)
                    .pick(
                        "Pick at least one style (background, text color, bold, or strikethrough).",
                        "请至少选择一种样式（背景色、字体色、加粗或删除线）。",
                    )
                    .to_string(),
            );
            return;
        }
        self.style_rules.push(ConditionalStyleRule {
            op: self.draft_rule_op,
            value: if self.draft_rule_op.needs_value() {
                Some(val)
            } else {
                None
            },
            target: self.draft_rule_target,
            bg_color: self.draft_rule_bg.clone(),
            text_color: self.draft_rule_text.clone(),
            bold: self.draft_rule_bold,
            strikethrough: self.draft_rule_strike,
        });
        self.draft_rule_value_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.error = None;
    }

    pub fn build_default_formula_preview_request(
        &self,
        cx: &App,
    ) -> Option<teabloom_core::protocol::PreviewDefaultFormulaRequest> {
        if self.is_formula
            || self.original_type.is_virtual()
            || self.default_mode != DefaultValueMode::Formula
            || !teabloom_core::supports_default_formula(self.col_type)
        {
            return None;
        }
        let raw = self.default_formula_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return None;
        }
        let mut options = ColumnOptions::default();
        if matches!(self.col_type, ColType::SingleSelect | ColType::MultiSelect) {
            options.choices = self.choices.clone();
        }
        Some(teabloom_core::protocol::PreviewDefaultFormulaRequest {
            col_name: self.col_name.clone(),
            col_type: self.col_type,
            formula_expr: raw,
            options,
            local_date: Some(teabloom_core::FormulaClock::now().local_date_string()),
        })
    }

    pub fn preview_default_formula_with(
        &self,
        formula: &teabloom_core::FormulaEngine,
        cx: &App,
    ) -> Option<Result<String, String>> {
        let req = self.build_default_formula_preview_request(cx)?;
        Some(
            formula
                .validate_default_formula(&req.col_name, req.col_type, &req.options, &req.formula_expr)
                .map(|val| {
                    if val.is_null() {
                        "null".to_string()
                    } else {
                        val.display_string()
                    }
                })
                .map_err(|e| e.to_string()),
        )
    }

    pub fn build_trigger_formula_preview_request(
        &self,
        sample_row: &std::collections::BTreeMap<String, CellValue>,
        cx: &App,
    ) -> Option<teabloom_core::protocol::PreviewTriggerFormulaRequest> {
        if self.is_formula
            || self.original_type.is_virtual()
            || !teabloom_core::supports_trigger_formula(self.col_type)
        {
            return None;
        }
        let raw = self.trigger_formula_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return None;
        }
        let mut options = ColumnOptions {
            trigger_formula: Some(raw.clone()),
            trigger_watch_columns: self.trigger_watch_columns.clone(),
            trigger_on_create: self.trigger_on_create,
            ..Default::default()
        };
        if matches!(self.col_type, ColType::SingleSelect | ColType::MultiSelect) {
            options.choices = self.choices.clone();
        }
        let sample_value = sample_row
            .get(&self.col_name)
            .cloned()
            .unwrap_or(CellValue::Null);
        Some(teabloom_core::protocol::PreviewTriggerFormulaRequest {
            col_name: self.col_name.clone(),
            col_type: self.col_type,
            formula_expr: raw,
            options,
            sample_row: sample_row.clone(),
            sample_old: Some(sample_row.clone()),
            sample_value,
            local_date: Some(teabloom_core::FormulaClock::now().local_date_string()),
        })
    }

    pub fn build_patch(&self, cx: &App) -> Result<ColumnUpdatePatch, String> {
        let locale = current_locale(cx);
        let title = self.display_name_input.read(cx).value().trim().to_string();
        if title.is_empty() {
            return Err(locale
                .pick("Column name cannot be empty.", "列名不能为空。")
                .to_string());
        }
        let unit = {
            let u = self.unit_input.read(cx).value().trim().to_string();
            if u.is_empty() { None } else { Some(u) }
        };
        let mut options = ColumnOptions {
            unit,
            style_rules: self.style_rules.clone(),
            ..Default::default()
        };
        let is_virtual = self.is_formula || self.original_type.is_virtual();
        if !is_virtual {
            match self.col_type {
                ColType::SingleSelect | ColType::MultiSelect => {
                    options.choices = self.choices.clone();
                }
                ColType::Reference => {
                    let target = self
                        .ref_table
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            locale
                                .pick(
                                    "Select a target table for this reference column.",
                                    "请为关联列选择目标表。",
                                )
                                .to_string()
                        })?;
                    options.ref_table = Some(target.to_string());
                }
                ColType::Integer | ColType::Number => {
                    options.stepper = self.stepper;
                }
                ColType::Text => {
                    options.markdown = self.markdown;
                }
                _ => {}
            }

            if self.default_mode == DefaultValueMode::Formula
                && teabloom_core::supports_default_formula(self.col_type)
            {
                let raw_formula = self.default_formula_input.read(cx).value().trim().to_string();
                if !raw_formula.is_empty() {
                    teabloom_core::validate_default_formula_static(
                        &self.col_name,
                        self.col_type,
                        &raw_formula,
                    )
                    .map_err(|e| e.to_string())?;
                    if let Some(Err(err_msg)) = &self.default_formula_preview {
                        return Err(err_msg.clone());
                    }
                    options.default_formula = Some(raw_formula);
                    options.default_value = None;
                }
            } else {
                let raw_default = self.default_value_input.read(cx).value().trim().to_string();
                if !raw_default.is_empty() {
                    let parsed = CellValue::parse_from_input(
                        &self.col_name,
                        self.col_type,
                        &raw_default,
                        &options,
                    )
                    .map_err(|e| e.to_string())?;
                    if !parsed.is_null() {
                        options.default_value = Some(parsed);
                        options.default_formula = None;
                    }
                }
            }
            if teabloom_core::supports_trigger_formula(self.col_type) {
                let raw_trigger = self.trigger_formula_input.read(cx).value().trim().to_string();
                if !raw_trigger.is_empty() {
                    teabloom_core::validate_trigger_formula_static(
                        &self.col_name,
                        self.col_type,
                        &raw_trigger,
                        &self.trigger_watch_columns,
                    )
                    .map_err(|e| e.to_string())?;
                    if let Some(Err(err_msg)) = &self.trigger_formula_preview {
                        return Err(err_msg.clone());
                    }
                    options.trigger_formula = Some(raw_trigger);
                    options.trigger_watch_columns = self.trigger_watch_columns.clone();
                    options.trigger_on_create = self.trigger_on_create;
                }
            }
        }
        Ok(ColumnUpdatePatch {
            display_name: Some(title),
            col_type: if !is_virtual && self.col_type != self.original_type {
                Some(self.col_type)
            } else {
                None
            },
            options: Some(options),
            width_px: None,
        })
    }
}

/// Debounce interval for live trigger formula trial preview (<= 150ms per PRD §5).
pub const TRIGGER_PREVIEW_DEBOUNCE_MS: u64 = 120;

/// Format a physical column pill label as `展示名(物理名)` when display name differs from the
/// physical identifier, or single `物理名` when they match (avoiding `status(status)`).
pub fn format_trigger_column_label(display_name: &str, physical_name: &str) -> String {
    let disp = display_name.trim();
    if disp.is_empty() || disp == physical_name {
        physical_name.to_string()
    } else {
        format!("{disp}({physical_name})")
    }
}

fn format_sample_cell_js(val: &CellValue) -> String {
    const MAX_STR_CHARS: usize = 20;
    match val {
        CellValue::Null => "null".to_string(),
        CellValue::Boolean(b) => b.to_string(),
        CellValue::Integer(i) => i.to_string(),
        CellValue::Number(n) => {
            if n.fract().abs() < 1e-9 {
                format!("{}", *n as i64)
            } else {
                format!("{n}")
            }
        }
        CellValue::Text(s) => {
            let truncated: String = s.chars().take(MAX_STR_CHARS).collect();
            let suffix = if s.chars().count() > MAX_STR_CHARS {
                "…"
            } else {
                ""
            };
            let escaped = truncated.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{escaped}{suffix}\"")
        }
        CellValue::Date(d) => format!("\"{d}\""),
        CellValue::MultiSelect(items) => {
            let shown: Vec<String> = items
                .iter()
                .take(2)
                .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
                .collect();
            if items.len() > 2 {
                format!("[{}, …]", shown.join(", "))
            } else {
                format!("[{}]", shown.join(", "))
            }
        }
        _ => {
            let s = val.display_string();
            if s.is_empty() {
                "null".to_string()
            } else {
                format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
            }
        }
    }
}

/// Format a concise sample-row context hint for AC-12 live trigger formula preview,
/// e.g. `基于样本行 #1：status = "todo"` / `Based on sample row #1: status = "todo"`.
pub fn format_trigger_preview_sample_context(
    schema: &teabloom_core::TableSchema,
    sample_row_num: Option<usize>,
    sample_row: &std::collections::BTreeMap<String, CellValue>,
    watch_columns: &[String],
    raw_expr: &str,
    locale: Locale,
) -> String {
    let Some(row_num) = sample_row_num else {
        return locale.trigger_preview_sample_empty().to_string();
    };

    let physical_names: Vec<&str> = schema
        .columns
        .iter()
        .filter(|c| !c.is_virtual())
        .map(|c| c.name.as_str())
        .collect();

    // Prioritize watched columns, then columns referenced in the formula, then non-null columns.
    let mut picked: Vec<&str> = Vec::new();
    fn push_unique<'a>(
        picked: &mut Vec<&'a str>,
        sample_row: &std::collections::BTreeMap<String, CellValue>,
        name: &'a str,
    ) {
        if picked.len() < 3 && !picked.contains(&name) && sample_row.contains_key(name) {
            picked.push(name);
        }
    }

    for w in watch_columns {
        if let Some(&col_name) = physical_names.iter().find(|&&n| n == w) {
            push_unique(&mut picked, sample_row, col_name);
        }
    }
    for &col_name in &physical_names {
        if raw_expr.contains(col_name) {
            push_unique(&mut picked, sample_row, col_name);
        }
    }
    if picked.is_empty() {
        for &col_name in &physical_names {
            if sample_row.get(col_name).is_some_and(|v| !v.is_null()) {
                push_unique(&mut picked, sample_row, col_name);
            }
        }
    }
    if picked.is_empty()
        && let Some(&first) = physical_names.first()
    {
        push_unique(&mut picked, sample_row, first);
    }

    let pairs = picked
        .into_iter()
        .map(|name| {
            let val = sample_row.get(name).unwrap_or(&CellValue::Null);
            format!("{name} = {}", format_sample_cell_js(val))
        })
        .collect::<Vec<_>>()
        .join(", ");

    locale.trigger_preview_sample_row(row_num, &pairs)
}

/// Format a [`teabloom_core::TriggerEvalOutcome`] into a localized trial preview string.
pub fn format_trigger_preview_outcome(
    outcome: &teabloom_core::TriggerEvalOutcome,
    sample_value: &CellValue,
    locale: Locale,
) -> String {
    match outcome {
        teabloom_core::TriggerEvalOutcome::Keep => {
            if sample_value.is_null() {
                locale.trigger_preview_keep_empty().to_string()
            } else {
                locale.trigger_preview_keep_value(&sample_value.display_string())
            }
        }
        teabloom_core::TriggerEvalOutcome::Set(val) => {
            if val.is_null() {
                locale.trigger_preview_clear().to_string()
            } else {
                val.display_string()
            }
        }
    }
}

/// Schema-aware dynamic preset for the Trigger Formula configuration section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicTriggerPreset {
    pub label: String,
    pub expr: String,
    pub watch_columns: Vec<String>,
    pub trigger_on_create: bool,
}

fn escape_js_single_quoted(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('\'', "\\'")
}

fn pick_terminal_choice(choices: &[SelectOption]) -> Option<&str> {
    if choices.is_empty() {
        return None;
    }
    const TERMINAL_HINTS: &[&str] = &[
        "done",
        "complete",
        "completed",
        "finished",
        "closed",
        "resolved",
        "已完成",
        "完成",
        "已结束",
        "已关闭",
    ];
    if let Some(opt) = choices.iter().find(|c| {
        let lower = c.value.trim().to_lowercase();
        TERMINAL_HINTS.iter().any(|h| lower == *h || lower.contains(h))
    }) {
        return Some(opt.value.as_str());
    }
    choices.last().map(|c| c.value.as_str())
}

fn pick_status_select_column<'a>(cols: &[&'a ColumnSchema]) -> Option<&'a ColumnSchema> {
    const STATUS_HINTS: &[&str] = &["status", "state", "stage", "phase", "状态", "阶段", "进度"];
    let selects: Vec<&ColumnSchema> = cols
        .iter()
        .copied()
        .filter(|c| c.col_type == ColType::SingleSelect && !c.options.choices.is_empty())
        .collect();
    if let Some(preferred) = selects.iter().copied().find(|c| {
        let n = c.name.to_lowercase();
        let d = c.display_name.to_lowercase();
        STATUS_HINTS
            .iter()
            .any(|h| n.contains(h) || d.contains(h))
    }) {
        return Some(preferred);
    }
    selects.first().copied()
}

/// Build up to 3 schema-aware dynamic trigger presets tailored to `target_col_type` and the
/// actual physical columns (and select choices) present on `schema`.
pub fn build_dynamic_trigger_presets(
    schema: &teabloom_core::TableSchema,
    target_col_name: Option<&str>,
    target_col_type: ColType,
    target_choices: &[SelectOption],
    locale: Locale,
) -> Vec<DynamicTriggerPreset> {
    let watchable: Vec<&ColumnSchema> = schema
        .columns
        .iter()
        .filter(|c| !c.is_virtual() && target_col_name != Some(c.name.as_str()))
        .collect();
    if watchable.is_empty() {
        return Vec::new();
    }

    let status_col = pick_status_select_column(&watchable);
    let bool_col = watchable
        .iter()
        .copied()
        .find(|c| c.col_type == ColType::Boolean);
    let date_cols: Vec<&ColumnSchema> = watchable
        .iter()
        .copied()
        .filter(|c| c.col_type == ColType::Date)
        .collect();
    let num_cols: Vec<&ColumnSchema> = watchable
        .iter()
        .copied()
        .filter(|c| matches!(c.col_type, ColType::Integer | ColType::Number))
        .collect();
    let text_col = watchable
        .iter()
        .copied()
        .find(|c| c.col_type == ColType::Text);

    let mut presets = Vec::new();
    match target_col_type {
        ColType::Date => {
            if let Some(sel) = status_col
                && let Some(done) = pick_terminal_choice(&sel.options.choices)
            {
                let esc = escape_js_single_quoted(done);
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_choice_today_keep(&sel.display_name, done),
                    expr: format!("row.{} === '{esc}' ? (value ?? today()) : undefined", sel.name),
                    watch_columns: vec![sel.name.clone()],
                    trigger_on_create: true,
                });
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_choice_today_clear(&sel.display_name, done),
                    expr: format!("row.{} === '{esc}' ? today() : null", sel.name),
                    watch_columns: vec![sel.name.clone()],
                    trigger_on_create: true,
                });
            } else if let Some(flag) = bool_col {
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_flag_today_keep(&flag.display_name),
                    expr: format!("row.{} ? (value ?? today()) : undefined", flag.name),
                    watch_columns: vec![flag.name.clone()],
                    trigger_on_create: true,
                });
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_flag_today_clear(&flag.display_name),
                    expr: format!("row.{} ? today() : null", flag.name),
                    watch_columns: vec![flag.name.clone()],
                    trigger_on_create: true,
                });
            }
            if let Some(other_date) = date_cols.first() {
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_date_plus_7d(&other_date.display_name),
                    expr: format!(
                        "row.{} ? addDays(row.{}, 7) : undefined",
                        other_date.name, other_date.name
                    ),
                    watch_columns: vec![other_date.name.clone()],
                    trigger_on_create: true,
                });
            }
        }
        ColType::Boolean => {
            if let Some(sel) = status_col
                && let Some(done) = pick_terminal_choice(&sel.options.choices)
            {
                let esc = escape_js_single_quoted(done);
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_choice_bool(&sel.display_name, done),
                    expr: format!("row.{} === '{esc}'", sel.name),
                    watch_columns: vec![sel.name.clone()],
                    trigger_on_create: true,
                });
            }
            if let Some(d) = date_cols.first() {
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_date_filled_bool(&d.display_name),
                    expr: format!("row.{} != null", d.name),
                    watch_columns: vec![d.name.clone()],
                    trigger_on_create: true,
                });
            }
        }
        ColType::Integer | ColType::Number => {
            if num_cols.len() >= 2 {
                let a = num_cols[0];
                let b = num_cols[1];
                presets.push(DynamicTriggerPreset {
                    label: format!("{} × {}", a.display_name, b.display_name),
                    expr: format!("(row.{} ?? 0) * (row.{} ?? 0)", a.name, b.name),
                    watch_columns: vec![a.name.clone(), b.name.clone()],
                    trigger_on_create: true,
                });
            }
            if date_cols.len() >= 2 {
                let d1 = date_cols[0];
                let d2 = date_cols[1];
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_days_between(&d1.display_name, &d2.display_name),
                    expr: format!(
                        "(row.{} && row.{}) ? daysBetween(row.{}, row.{}) : undefined",
                        d1.name, d2.name, d1.name, d2.name
                    ),
                    watch_columns: vec![d1.name.clone(), d2.name.clone()],
                    trigger_on_create: true,
                });
            }
            if let Some(sel) = status_col
                && let Some(done) = pick_terminal_choice(&sel.options.choices)
            {
                let esc = escape_js_single_quoted(done);
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_choice_score(&sel.display_name, done),
                    expr: format!("row.{} === '{esc}' ? 100 : undefined", sel.name),
                    watch_columns: vec![sel.name.clone()],
                    trigger_on_create: true,
                });
            }
        }
        ColType::Text => {
            if let Some(sel) = status_col {
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_status_log(&sel.display_name),
                    expr: format!(
                        "row.{} ? concat(row.{}, ' @ ', today()) : undefined",
                        sel.name, sel.name
                    ),
                    watch_columns: vec![sel.name.clone()],
                    trigger_on_create: true,
                });
            }
            if let Some(t) = text_col {
                presets.push(DynamicTriggerPreset {
                    label: locale.preset_trigger_trim_text(&t.display_name),
                    expr: format!("row.{} ? trim(row.{}) : undefined", t.name, t.name),
                    watch_columns: vec![t.name.clone()],
                    trigger_on_create: true,
                });
            }
        }
        ColType::SingleSelect => {
            if let Some(done_c) = pick_terminal_choice(target_choices) {
                let esc_done = escape_js_single_quoted(done_c);
                if let Some(flag) = bool_col {
                    let fallback = target_choices
                        .first()
                        .map(|c| c.value.as_str())
                        .filter(|c| *c != done_c)
                        .map(|c| format!("'{}'", escape_js_single_quoted(c)))
                        .unwrap_or_else(|| "undefined".to_string());
                    presets.push(DynamicTriggerPreset {
                        label: locale.preset_trigger_flag_select(&flag.display_name, done_c),
                        expr: format!("row.{} ? '{esc_done}' : {fallback}", flag.name),
                        watch_columns: vec![flag.name.clone()],
                        trigger_on_create: true,
                    });
                }
                if let Some(d) = date_cols.first() {
                    presets.push(DynamicTriggerPreset {
                        label: locale.preset_trigger_date_select(&d.display_name, done_c),
                        expr: format!("row.{} ? '{esc_done}' : undefined", d.name),
                        watch_columns: vec![d.name.clone()],
                        trigger_on_create: true,
                    });
                }
            }
        }
        _ => {}
    }

    presets.truncate(3);
    presets
}

fn is_js_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Replace `root.wrong`, `root?.wrong`, `root['wrong']`, and `root["wrong"]` with `correct`
/// while preserving identifier boundaries (so `row.Status` does not alter `row.StatusCode`).
pub fn replace_trigger_column_ref(expr: &str, root: &str, wrong: &str, correct: &str) -> String {
    let bytes = expr.as_bytes();
    let root_bytes = root.as_bytes();
    let wrong_bytes = wrong.as_bytes();
    let mut out = String::with_capacity(expr.len());
    let mut i = 0usize;

    while i < bytes.len() {
        let at_root = i + root_bytes.len() <= bytes.len()
            && &bytes[i..i + root_bytes.len()] == root_bytes
            && (i == 0 || (!is_js_ident_byte(bytes[i - 1]) && bytes[i - 1] != b'.'));
        if at_root {
            let after_root = i + root_bytes.len();
            // Dot / optional chaining form: `row.Wrong` or `row?.Wrong`
            let dot_end = if after_root < bytes.len() && bytes[after_root] == b'.' {
                Some(after_root + 1)
            } else if after_root + 1 < bytes.len()
                && bytes[after_root] == b'?'
                && bytes[after_root + 1] == b'.'
            {
                Some(after_root + 2)
            } else {
                None
            };
            if let Some(prop_start) = dot_end
                && prop_start + wrong_bytes.len() <= bytes.len()
                && &bytes[prop_start..prop_start + wrong_bytes.len()] == wrong_bytes
            {
                let prop_end = prop_start + wrong_bytes.len();
                let boundary_ok = prop_end == bytes.len() || !is_js_ident_byte(bytes[prop_end]);
                if boundary_ok {
                    out.push_str(&expr[i..prop_start]);
                    out.push_str(correct);
                    i = prop_end;
                    continue;
                }
            }
            // Bracket string literal form: `row['Wrong']` / `row["Wrong"]` / `row?.['Wrong']`
            let bracket_pos = if after_root < bytes.len() && bytes[after_root] == b'[' {
                Some(after_root)
            } else if after_root + 2 < bytes.len()
                && bytes[after_root] == b'?'
                && bytes[after_root + 1] == b'.'
                && bytes[after_root + 2] == b'['
            {
                Some(after_root + 2)
            } else {
                None
            };
            if let Some(bpos) = bracket_pos
                && bpos + 2 + wrong_bytes.len() < bytes.len()
                && matches!(bytes[bpos + 1], b'\'' | b'"')
            {
                let quote = bytes[bpos + 1];
                let prop_start = bpos + 2;
                let prop_end = prop_start + wrong_bytes.len();
                if &bytes[prop_start..prop_end] == wrong_bytes
                    && prop_end + 1 < bytes.len()
                    && bytes[prop_end] == quote
                    && bytes[prop_end + 1] == b']'
                {
                    out.push_str(&expr[i..prop_start]);
                    out.push_str(correct);
                    i = prop_end;
                    continue;
                }
            }
        }
        let ch = expr[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Move `choices[idx]` one slot earlier and keep `selected_idx` pointing at the
/// same option item. Returns `true` when the order actually changed.
pub fn reorder_choice_up(
    choices: &mut [SelectOption],
    selected_idx: &mut Option<usize>,
    idx: usize,
) -> bool {
    if idx == 0 || idx >= choices.len() {
        return false;
    }
    choices.swap(idx - 1, idx);
    if let Some(sel) = *selected_idx {
        if sel == idx {
            *selected_idx = Some(idx - 1);
        } else if sel == idx - 1 {
            *selected_idx = Some(idx);
        }
    }
    true
}

/// Move `choices[idx]` one slot later and keep `selected_idx` pointing at the
/// same option item. Returns `true` when the order actually changed.
pub fn reorder_choice_down(
    choices: &mut [SelectOption],
    selected_idx: &mut Option<usize>,
    idx: usize,
) -> bool {
    if idx + 1 >= choices.len() {
        return false;
    }
    choices.swap(idx, idx + 1);
    if let Some(sel) = *selected_idx {
        if sel == idx {
            *selected_idx = Some(idx + 1);
        } else if sel == idx + 1 {
            *selected_idx = Some(idx);
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ViewFormMode {
    Create,
    Rename { view_id: i64 },
}

/// Generate a localized default view name for `view_type`, deduplicating against
/// `existing_names` (case-insensitive) by appending ` 2`, ` 3`, ... when needed.
pub fn default_view_name(
    view_type: ViewType,
    locale: Locale,
    existing_names: &[String],
) -> String {
    let base = locale.view_default_name_for_type(view_type);
    if !existing_names
        .iter()
        .any(|existing| existing.trim().eq_ignore_ascii_case(base))
    {
        return base.to_string();
    }
    for n in 2usize..=9999 {
        let candidate = format!("{base} {n}");
        if !existing_names
            .iter()
            .any(|existing| existing.trim().eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
    }
    base.to_string()
}

/// Resolve the default Kanban grouping column: keep `current` if valid and non-empty,
/// otherwise preselect the first available `SingleSelect` column.
pub fn resolve_default_kanban_group(
    current: Option<&str>,
    select_columns: &[(String, String)],
) -> Option<String> {
    current
        .map(str::trim)
        .filter(|col| !col.is_empty() && select_columns.iter().any(|(name, _)| name == col))
        .map(str::to_string)
        .or_else(|| select_columns.first().map(|(name, _)| name.clone()))
}

/// Resolve the default Gantt `(start_date_col, end_date_col)` pair:
/// - Keeps valid existing columns when present;
/// - Preselects the first date column for start and the second distinct date column for end
///   when `auto_pick_end` is true;
/// - Never allows `end_date_col` to equal `start_date_col`.
pub fn resolve_default_gantt_columns(
    current_start: Option<&str>,
    current_end: Option<&str>,
    date_columns: &[(String, String)],
    auto_pick_end: bool,
) -> (Option<String>, Option<String>) {
    let start = current_start
        .map(str::trim)
        .filter(|col| !col.is_empty() && date_columns.iter().any(|(name, _)| name == col))
        .map(str::to_string)
        .or_else(|| date_columns.first().map(|(name, _)| name.clone()));

    let mut end = current_end
        .map(str::trim)
        .filter(|col| {
            !col.is_empty()
                && start.as_deref() != Some(*col)
                && date_columns.iter().any(|(name, _)| name == col)
        })
        .map(str::to_string);

    if end.is_none()
        && auto_pick_end
        && let Some(ref start_col) = start
    {
        end = date_columns
            .iter()
            .find(|(name, _)| name != start_col)
            .map(|(name, _)| name.clone());
    }

    (start, end)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewFormValidationError {
    EmptyName,
    MissingKanbanColumn,
    MissingGanttColumn,
    DuplicateName(String),
}

impl ViewFormValidationError {
    pub fn message(&self, locale: Locale) -> String {
        match self {
            Self::EmptyName => locale.err_view_name_required().to_string(),
            Self::MissingKanbanColumn => locale.kanban_no_select_columns().to_string(),
            Self::MissingGanttColumn => locale.gantt_no_date_columns().to_string(),
            Self::DuplicateName(name) => locale.err_view_name_exists(name),
        }
    }
}

/// Validate view modal form fields prior to submission.
/// Returns the trimmed view name on success.
pub fn validate_view_form_inputs(
    raw_name: &str,
    view_type: ViewType,
    kanban_group_by: Option<&str>,
    gantt_start_col: Option<&str>,
    existing_names: &[String],
    original_name: Option<&str>,
) -> Result<String, ViewFormValidationError> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return Err(ViewFormValidationError::EmptyName);
    }
    if view_type == ViewType::Kanban
        && kanban_group_by.is_none_or(|col| col.trim().is_empty())
    {
        return Err(ViewFormValidationError::MissingKanbanColumn);
    }
    if view_type == ViewType::Gantt
        && gantt_start_col.is_none_or(|col| col.trim().is_empty())
    {
        return Err(ViewFormValidationError::MissingGanttColumn);
    }
    let unchanged = original_name.is_some_and(|orig| orig.trim().eq_ignore_ascii_case(trimmed));
    if !unchanged
        && existing_names
            .iter()
            .any(|existing| existing.trim().eq_ignore_ascii_case(trimmed))
    {
        return Err(ViewFormValidationError::DuplicateName(trimmed.to_string()));
    }
    Ok(trimmed.to_string())
}

pub struct ViewForm {
    pub mode: ViewFormMode,
    pub name_input: Entity<InputState>,
    pub view_type: ViewType,
    /// Available `(physical_name, display_name)` SingleSelect columns on the active table.
    pub select_columns: Vec<(String, String)>,
    /// Selected SingleSelect grouping column when `view_type == ViewType::Kanban`.
    pub kanban_group_by: Option<String>,
    /// Available `(physical_name, display_name)` Date columns on the active table.
    pub date_columns: Vec<(String, String)>,
    /// Selected start Date column when `view_type == ViewType::Gantt`.
    pub gantt_start_col: Option<String>,
    /// Optional end Date column when `view_type == ViewType::Gantt`.
    pub gantt_end_col: Option<String>,
    /// Optional SingleSelect color column when `view_type == ViewType::Gantt`.
    pub gantt_color_col: Option<String>,
    /// Existing view names on the active table (for default name deduplication & duplicate check).
    pub existing_view_names: Vec<String>,
    /// Original view name when renaming (allowed to match itself).
    pub original_name: Option<String>,
    /// Becomes `true` once the user manually edits the name input so type switching won't overwrite it.
    pub name_customized: bool,
    /// Guard to suppress `InputEvent::Change` from setting `name_customized` during programmatic updates.
    pub suppress_name_sync: bool,
    pub error: Option<String>,
    pub submitting: bool,
    pub _subscriptions: Vec<Subscription>,
}

impl ViewForm {
    pub fn new_create(
        default_type: ViewType,
        select_columns: Vec<(String, String)>,
        date_columns: Vec<(String, String)>,
        existing_view_names: Vec<String>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let locale = current_locale(cx);
        let initial_name = default_view_name(default_type, locale, &existing_view_names);
        let name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(locale.ph_view_name());
            s.set_value(&initial_name, window, cx);
            s
        });
        let kanban_group_by = resolve_default_kanban_group(None, &select_columns);
        let (gantt_start_col, gantt_end_col) =
            resolve_default_gantt_columns(None, None, &date_columns, true);
        Self {
            mode: ViewFormMode::Create,
            name_input,
            view_type: default_type,
            select_columns,
            kanban_group_by,
            date_columns,
            gantt_start_col,
            gantt_end_col,
            gantt_color_col: None,
            existing_view_names,
            original_name: None,
            name_customized: false,
            suppress_name_sync: false,
            error: None,
            submitting: false,
            _subscriptions: Vec::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_rename(
        view_id: i64,
        current_name: &str,
        view_type: ViewType,
        select_columns: Vec<(String, String)>,
        current_kanban_group_by: Option<String>,
        date_columns: Vec<(String, String)>,
        current_gantt: Option<&teabloom_core::GanttViewConfig>,
        existing_view_names: Vec<String>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let locale = current_locale(cx);
        let name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(locale.field_view_name());
            s.set_value(current_name, window, cx);
            s
        });
        let kanban_group_by =
            resolve_default_kanban_group(current_kanban_group_by.as_deref(), &select_columns);
        let (gantt_start_col, gantt_end_col) = resolve_default_gantt_columns(
            current_gantt.map(|g| g.start_date_col.as_str()),
            current_gantt.and_then(|g| g.end_date_col.as_deref()),
            &date_columns,
            current_gantt.is_none(),
        );
        let gantt_color_col = current_gantt
            .and_then(|g| g.color_by_column.clone())
            .filter(|col| !col.trim().is_empty());
        Self {
            mode: ViewFormMode::Rename { view_id },
            name_input,
            view_type,
            select_columns,
            kanban_group_by,
            date_columns,
            gantt_start_col,
            gantt_end_col,
            gantt_color_col,
            existing_view_names,
            original_name: Some(current_name.to_string()),
            name_customized: true,
            suppress_name_sync: false,
            error: None,
            submitting: false,
            _subscriptions: Vec::new(),
        }
    }
}

pub struct WorkspaceEditorForm {
    /// `None` when creating a new workspace; `Some(id)` when editing an existing one.
    pub editing_id: Option<String>,
    pub name_input: Entity<InputState>,
    pub url_input: Entity<InputState>,
    pub actor_input: Entity<InputState>,
    pub testing: bool,
    pub test_status: Option<String>,
    pub error: Option<String>,
}

#[cfg(not(target_family = "wasm"))]
impl WorkspaceEditorForm {
    pub fn new(
        editing: Option<&teabloom_core::WorkspaceProfile>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let locale = crate::i18n::current_locale(cx);
        let name_placeholder = locale.ws_field_name_placeholder();
        let actor_placeholder = locale.ws_field_actor_placeholder();

        let init_name = editing.map(|w| w.name.clone()).unwrap_or_default();
        let init_url = editing.map(|w| w.database_url.clone()).unwrap_or_default();
        let init_actor = editing
            .and_then(|w| w.actor_name.clone())
            .unwrap_or_default();

        let name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(name_placeholder);
            if !init_name.is_empty() {
                s.set_value(&init_name, window, cx);
            }
            s
        });
        let url_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("postgres://user:***@host:5432/teabloom");
            if !init_url.is_empty() {
                s.set_value(&init_url, window, cx);
                s.set_masked(true, window, cx);
            }
            s
        });
        let actor_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(actor_placeholder);
            if !init_actor.is_empty() {
                s.set_value(&init_actor, window, cx);
            }
            s
        });

        Self {
            editing_id: editing.map(|w| w.id.clone()),
            name_input,
            url_input,
            actor_input,
            testing: false,
            test_status: None,
            error: None,
        }
    }
}

pub struct WorkspacesSettingsState {
    pub global_actor_input: Entity<InputState>,
    pub editor: Option<WorkspaceEditorForm>,
    pub confirm_delete_id: Option<String>,
}

impl WorkspacesSettingsState {
    pub fn new(global_actor: Option<&str>, window: &mut Window, cx: &mut App) -> Self {
        let locale = crate::i18n::current_locale(cx);
        let placeholder = locale.ws_actor_placeholder();
        let init = global_actor.unwrap_or_default().to_string();
        let global_actor_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(placeholder);
            if !init.is_empty() {
                s.set_value(&init, window, cx);
            }
            s
        });
        Self {
            global_actor_input,
            editor: None,
            confirm_delete_id: None,
        }
    }
}

pub struct SettingsForm {
    pub section: SettingsSection,
    #[cfg(not(target_family = "wasm"))]
    pub workspaces: WorkspacesSettingsState,
    #[cfg(not(target_family = "wasm"))]
    pub connection: ConnectionForm,
    #[cfg(not(target_family = "wasm"))]
    pub storage: StorageForm,
    #[cfg(not(target_family = "wasm"))]
    pub mcp: McpSettingsState,
    pub notice: Option<String>,
}

impl SettingsForm {
    #[cfg(not(target_family = "wasm"))]
    pub fn new(
        section: SettingsSection,
        initial_url: Option<&str>,
        global_actor: Option<&str>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        Self {
            section,
            workspaces: WorkspacesSettingsState::new(global_actor, window, cx),
            connection: ConnectionForm::new(initial_url, window, cx),
            storage: StorageForm::new(window, cx),
            mcp: McpSettingsState::default(),
            notice: None,
        }
    }

    #[cfg(target_family = "wasm")]
    pub fn new_web(section: SettingsSection) -> Self {
        Self {
            section,
            notice: None,
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub struct StorageForm {
    pub endpoint_input: Entity<InputState>,
    pub region_input: Entity<InputState>,
    pub bucket_input: Entity<InputState>,
    pub prefix_input: Entity<InputState>,
    pub access_key_input: Entity<InputState>,
    pub secret_key_input: Entity<InputState>,
    pub path_style: bool,
    pub env_override_active: bool,
    pub testing: bool,
    pub error: Option<String>,
    pub status: Option<String>,
}

#[cfg(not(target_family = "wasm"))]
impl StorageForm {
    pub fn new(window: &mut Window, cx: &mut App) -> Self {
        let env_override_active = StorageConfig::has_env_override();
        let loaded = TeabloomConfig::load_storage_config()
            .ok()
            .flatten()
            .map(|(cfg, _)| cfg);
        let init = loaded.clone().unwrap_or_default();

        let endpoint_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("https://s3.amazonaws.com");
            if !init.endpoint.is_empty() {
                s.set_value(&init.endpoint, window, cx);
            }
            s
        });
        let region_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("us-east-1");
            if !init.region.is_empty() {
                s.set_value(&init.region, window, cx);
            }
            s
        });
        let bucket_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("my-teabloom-bucket");
            if !init.bucket.is_empty() {
                s.set_value(&init.bucket, window, cx);
            }
            s
        });
        let prefix_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("workspace/prod");
            if let Some(p) = &init.prefix {
                s.set_value(p, window, cx);
            }
            s
        });
        let access_key_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("AKIA...");
            if !init.access_key_id.is_empty() {
                s.set_value(&init.access_key_id, window, cx);
            }
            s
        });
        let secret_key_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("••••••••••••");
            s.set_masked(true, window, cx);
            if !init.secret_access_key.is_empty() {
                s.set_value(&init.secret_access_key, window, cx);
            }
            s
        });

        Self {
            endpoint_input,
            region_input,
            bucket_input,
            prefix_input,
            access_key_input,
            secret_key_input,
            path_style: init.path_style,
            env_override_active,
            testing: false,
            error: None,
            status: None,
        }
    }

    pub fn build_config(&self, cx: &App) -> StorageConfig {
        let prefix_raw = self.prefix_input.read(cx).value().trim().to_string();
        StorageConfig {
            endpoint: self.endpoint_input.read(cx).value().trim().to_string(),
            region: self.region_input.read(cx).value().trim().to_string(),
            bucket: self.bucket_input.read(cx).value().trim().to_string(),
            prefix: (!prefix_raw.is_empty()).then_some(prefix_raw),
            access_key_id: self.access_key_input.read(cx).value().trim().to_string(),
            secret_access_key: self.secret_key_input.read(cx).value().trim().to_string(),
            path_style: self.path_style,
        }
    }

    pub fn clear_inputs(&mut self, window: &mut Window, cx: &mut App) {
        self.endpoint_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.region_input.update(cx, |s, cx| s.set_value("us-east-1", window, cx));
        self.bucket_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.prefix_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.access_key_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.secret_key_input.update(cx, |s, cx| s.set_value("", window, cx));
        self.path_style = true;
        self.error = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseBackendMode {
    Sqlite,
    Postgres,
}

pub struct ConnectionForm {
    pub backend_mode: DatabaseBackendMode,
    pub url_input: Entity<InputState>,
    pub sqlite_path_input: Entity<InputState>,
    pub testing: bool,
    pub error: Option<String>,
    pub status: Option<String>,
    pub env_override_active: bool,
}

#[cfg(not(target_family = "wasm"))]
impl ConnectionForm {
    pub fn new(initial_url: Option<&str>, window: &mut Window, cx: &mut App) -> Self {
        let env_override_active = TeabloomConfig::env_database_url().is_some();
        let prefill = initial_url
            .map(ToOwned::to_owned)
            .or_else(|| {
                TeabloomConfig::default_config_path()
                    .and_then(|p| TeabloomConfig::load_from_path(&p).ok())
                    .map(|c| c.database_url)
            })
            .or_else(TeabloomConfig::env_database_url)
            .unwrap_or_default();

        let is_sqlite = TeabloomConfig::is_sqlite_url(&prefill);
        let backend_mode = if is_sqlite {
            DatabaseBackendMode::Sqlite
        } else {
            DatabaseBackendMode::Postgres
        };

        let pg_prefill = if is_sqlite {
            String::new()
        } else {
            prefill.clone()
        };
        let default_sqlite_str = TeabloomConfig::default_sqlite_path()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| "~/.local/share/teabloom/workspace.db".to_string());
        let sqlite_prefill = if is_sqlite {
            prefill
                .trim()
                .strip_prefix("sqlite://")
                .unwrap_or(prefill.trim())
                .to_string()
        } else {
            default_sqlite_str.clone()
        };

        let url_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("postgres://user:***@host:5432/teabloom");
            if !pg_prefill.is_empty() {
                s.set_value(&pg_prefill, window, cx);
                s.set_masked(true, window, cx);
            }
            s
        });
        let sqlite_path_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder(&default_sqlite_str);
            if !sqlite_prefill.is_empty() {
                s.set_value(&sqlite_prefill, window, cx);
            }
            s
        });
        Self {
            backend_mode,
            url_input,
            sqlite_path_input,
            testing: false,
            error: None,
            status: None,
            env_override_active,
        }
    }
}

pub struct BatchEditForm {
    pub col_name: String,
    pub value_input: Entity<InputState>,
    pub date_picker: Entity<DatePickerState>,
    pub date_picker_open: bool,
    pub bool_value: bool,
    pub select_value: Option<String>,
    pub multi_values: Vec<String>,
    pub ref_value: Option<RowId>,
    pub clear_to_null: bool,
    pub error: Option<String>,
}

impl BatchEditForm {
    pub fn new(initial_col: &ColumnSchema, window: &mut Window, cx: &mut App) -> Self {
        let placeholder = match initial_col.col_type {
            ColType::Date => "YYYY-MM-DD",
            ColType::Integer => "0",
            ColType::Number => "0.0",
            _ => "Value",
        };
        let value_input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let date_picker = cx.new(|cx| DatePickerState::new(None, cx));
        let select_value = initial_col
            .options
            .choices
            .first()
            .map(|c| c.value.clone());
        Self {
            col_name: initial_col.name.clone(),
            value_input,
            date_picker,
            date_picker_open: false,
            bool_value: true,
            select_value,
            multi_values: Vec::new(),
            ref_value: None,
            clear_to_null: false,
            error: None,
        }
    }

    pub fn switch_column(&mut self, col: &ColumnSchema, window: &mut Window, cx: &mut App) {
        self.col_name = col.name.clone();
        self.clear_to_null = false;
        self.date_picker_open = false;
        self.error = None;
        self.bool_value = true;
        self.select_value = col.options.choices.first().map(|c| c.value.clone());
        self.multi_values.clear();
        self.ref_value = None;
        let placeholder = match col.col_type {
            ColType::Date => "YYYY-MM-DD",
            ColType::Integer => "0",
            ColType::Number => "0.0",
            _ => "Value",
        };
        self.value_input.update(cx, |inp, cx| {
            inp.set_value("", window, cx);
            inp.set_placeholder(placeholder, window, cx);
        });
        self.date_picker.update(cx, |p, cx| p.reset_to_text("", cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicate_column_name_appends_incrementing_suffixes() {
        assert_eq!(deduplicate_column_name("status", |_| false), "status");
        assert_eq!(
            deduplicate_column_name("status", |n| n == "status"),
            "status_2"
        );
        assert_eq!(
            deduplicate_column_name("status", |n| matches!(n, "status" | "status_2")),
            "status_3"
        );
    }

    #[test]
    fn deduplicate_column_name_respects_60_char_limit_and_validates() {
        let base = "a".repeat(60);
        let deduped = deduplicate_column_name(&base, |n| n == base);
        assert!(deduped.len() <= 60);
        assert!(deduped.ends_with("_2"));
        assert!(teabloom_core::validate_column_name(&deduped).is_ok());
    }

    #[test]
    fn mcp_config_snippets_are_valid_json_and_credential_free() {
        for client in [
            McpClientTarget::Delta,
            McpClientTarget::ClaudeCode,
            McpClientTarget::Cursor,
        ] {
            for transport in [McpTransportPreset::Stdio, McpTransportPreset::Http] {
                let snippet = build_mcp_config_snippet(
                    client,
                    transport,
                    "/Applications/Teabloom.app/Contents/MacOS/teabloom-mcp",
                );
                let parsed: serde_json::Value =
                    serde_json::from_str(&snippet).expect("snippet must be valid JSON");
                assert!(parsed.get("mcpServers").is_some());
                assert!(!snippet.contains("postgres://"));
                assert!(!snippet.contains("DATABASE_URL"));
            }
        }
    }

    #[test]
    fn active_sheet_table_binding_detects_mismatched_tables() {
        let export_sheet = ActiveSheet::ExportTable(ExportTableForm::new("todo_tasks".into(), true));
        assert_eq!(export_sheet.bound_table_name(), Some("todo_tasks"));
        assert!(!export_sheet.is_mismatched_for_table("todo_tasks"));
        assert!(export_sheet.is_mismatched_for_table("suppliers"));

        let schema = teabloom_core::build_sample_todos_snapshot().schema;
        let parsed = teabloom_core::parse_import_bytes(b"title\nTask 1\n", DataFileFormat::Csv)
            .expect("valid sample CSV");
        let mapping = teabloom_core::auto_map_columns(&schema, &parsed.headers, false);
        let report = teabloom_core::validate_and_plan_import(&schema, &parsed, &mapping);
        let import_sheet = ActiveSheet::ImportTable(ImportTableForm {
            table_name: schema.name.clone(),
            file_name: "sample.csv".into(),
            parsed,
            mapping,
            report,
            submitting: false,
            error: None,
        });
        assert_eq!(import_sheet.bound_table_name(), Some(schema.name.as_str()));
        assert!(!import_sheet.is_mismatched_for_table(&schema.name));
        assert!(import_sheet.is_mismatched_for_table("suppliers"));
    }

    #[test]
    fn default_view_name_covers_all_types_and_deduplicates() {
        assert_eq!(default_view_name(ViewType::TreeGrid, Locale::En, &[]), "Tree view");
        assert_eq!(default_view_name(ViewType::Grid, Locale::En, &[]), "Grid view");
        assert_eq!(default_view_name(ViewType::Kanban, Locale::En, &[]), "Kanban view");
        assert_eq!(default_view_name(ViewType::Gantt, Locale::En, &[]), "Gantt view");

        assert_eq!(default_view_name(ViewType::TreeGrid, Locale::ZhCn, &[]), "树状视图");
        assert_eq!(default_view_name(ViewType::Grid, Locale::ZhCn, &[]), "平铺视图");
        assert_eq!(default_view_name(ViewType::Kanban, Locale::ZhCn, &[]), "看板视图");
        assert_eq!(default_view_name(ViewType::Gantt, Locale::ZhCn, &[]), "甘特图");

        let existing = vec!["kanban view".to_string(), "Kanban view 2".to_string()];
        assert_eq!(
            default_view_name(ViewType::Kanban, Locale::En, &existing),
            "Kanban view 3"
        );
        let existing_zh = vec!["看板视图".to_string()];
        assert_eq!(
            default_view_name(ViewType::Kanban, Locale::ZhCn, &existing_zh),
            "看板视图 2"
        );
    }

    #[test]
    fn resolve_default_kanban_and_gantt_columns_pick_sane_defaults() {
        let select_cols = vec![
            ("status".to_string(), "Status".to_string()),
            ("priority".to_string(), "Priority".to_string()),
        ];
        assert_eq!(
            resolve_default_kanban_group(None, &select_cols).as_deref(),
            Some("status")
        );
        assert_eq!(
            resolve_default_kanban_group(Some("priority"), &select_cols).as_deref(),
            Some("priority")
        );
        assert_eq!(
            resolve_default_kanban_group(Some("deleted_col"), &select_cols).as_deref(),
            Some("status")
        );
        assert_eq!(resolve_default_kanban_group(None, &[]), None);

        let date_cols = vec![
            ("start_date".to_string(), "Start".to_string()),
            ("due_date".to_string(), "Due".to_string()),
        ];
        assert_eq!(
            resolve_default_gantt_columns(None, None, &date_cols, true),
            (Some("start_date".to_string()), Some("due_date".to_string()))
        );
        // Same start and end should not produce identical columns.
        assert_eq!(
            resolve_default_gantt_columns(Some("start_date"), Some("start_date"), &date_cols, false),
            (Some("start_date".to_string()), None)
        );
        // Single date column leaves end as None.
        let one_date = vec![("due_date".to_string(), "Due".to_string())];
        assert_eq!(
            resolve_default_gantt_columns(None, None, &one_date, true),
            (Some("due_date".to_string()), None)
        );
        assert_eq!(resolve_default_gantt_columns(None, None, &[], true), (None, None));
    }

    #[test]
    fn validate_view_form_inputs_enforces_name_and_type_guards() {
        let existing = vec!["Default".to_string(), "Sprint Board".to_string()];

        assert_eq!(
            validate_view_form_inputs("   ", ViewType::TreeGrid, None, None, &existing, None),
            Err(ViewFormValidationError::EmptyName)
        );
        assert_eq!(
            validate_view_form_inputs("  My Grid  ", ViewType::Grid, None, None, &existing, None),
            Ok("My Grid".to_string())
        );
        assert_eq!(
            validate_view_form_inputs("sprint board", ViewType::Grid, None, None, &existing, None),
            Err(ViewFormValidationError::DuplicateName(
                "sprint board".to_string()
            ))
        );
        // Rename allows keeping the view's own name (case-insensitively).
        assert_eq!(
            validate_view_form_inputs(
                "Sprint Board",
                ViewType::Grid,
                None,
                None,
                &existing,
                Some("Sprint Board")
            ),
            Ok("Sprint Board".to_string())
        );
        // Kanban requires a grouping column.
        assert_eq!(
            validate_view_form_inputs("Board", ViewType::Kanban, None, None, &existing, None),
            Err(ViewFormValidationError::MissingKanbanColumn)
        );
        assert_eq!(
            validate_view_form_inputs(
                "Board",
                ViewType::Kanban,
                Some("status"),
                None,
                &existing,
                None
            ),
            Ok("Board".to_string())
        );
        // Gantt requires a start date column.
        assert_eq!(
            validate_view_form_inputs("Timeline", ViewType::Gantt, None, None, &existing, None),
            Err(ViewFormValidationError::MissingGanttColumn)
        );
        assert_eq!(
            validate_view_form_inputs(
                "Timeline",
                ViewType::Gantt,
                None,
                Some("start_date"),
                &existing,
                None
            ),
            Ok("Timeline".to_string())
        );
    }

    #[test]
    fn reorder_choice_up_and_down_track_selected_index_and_bounds() {
        let mut choices = vec![
            SelectOption::new("High", Some("red")),
            SelectOption::new("Medium", Some("amber")),
            SelectOption::new("Low", Some("blue")),
        ];
        let mut selected = Some(1); // "Medium"

        // Boundaries are no-ops.
        assert!(!reorder_choice_up(&mut choices, &mut selected, 0));
        assert!(!reorder_choice_down(&mut choices, &mut selected, 2));
        assert!(!reorder_choice_up(&mut choices, &mut selected, 99));
        assert_eq!(selected, Some(1));

        // Move selected item ("Medium") up: index 1 -> 0, selected follows to 0.
        assert!(reorder_choice_up(&mut choices, &mut selected, 1));
        assert_eq!(
            choices.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            vec!["Medium", "High", "Low"]
        );
        assert_eq!(selected, Some(0));

        // Move neighbor ("High" at 1) up past selected ("Medium" at 0): selected follows "Medium" to 1.
        assert!(reorder_choice_up(&mut choices, &mut selected, 1));
        assert_eq!(
            choices.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            vec!["High", "Medium", "Low"]
        );
        assert_eq!(selected, Some(1));

        // Move selected item ("Medium" at 1) down: index 1 -> 2, selected follows to 2.
        assert!(reorder_choice_down(&mut choices, &mut selected, 1));
        assert_eq!(
            choices.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            vec!["High", "Low", "Medium"]
        );
        assert_eq!(selected, Some(2));

        // Move unrelated pair (0 <-> 1) while selected is 2: selected stays 2.
        assert!(reorder_choice_down(&mut choices, &mut selected, 0));
        assert_eq!(
            choices.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            vec!["Low", "High", "Medium"]
        );
        assert_eq!(selected, Some(2));

        // Move neighbor ("High" at 1) down past selected ("Medium" at 2): selected follows "Medium" to 1.
        assert!(reorder_choice_down(&mut choices, &mut selected, 1));
        assert_eq!(
            choices.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            vec!["Low", "Medium", "High"]
        );
        assert_eq!(selected, Some(1));

        // None selection remains None.
        let mut none_sel = None;
        assert!(reorder_choice_up(&mut choices, &mut none_sel, 1));
        assert_eq!(none_sel, None);
    }

    #[gpui_kit::test]
    fn quick_add_and_edit_column_forms_wire_markdown_option_only_for_text(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(crate::i18n::I18n::from_config(Some("en")));
        });
        let window_cx = cx.add_empty_window();

        window_cx.update(|window, cx| {
            // QuickAddColumnForm: Text + markdown=true -> options.markdown=true
            let mut add_form = QuickAddColumnForm::new(None, window, cx);
            add_form
                .display_name_input
                .update(cx, |s, cx| s.set_value("Notes", window, cx));
            add_form.col_type = ColType::Text;
            add_form.markdown = true;
            let def = add_form.build_column_def(cx).expect("valid Text column");
            assert_eq!(def.col_type, ColType::Text);
            assert!(def.options.markdown);

            // QuickAddColumnForm: Integer + markdown=true -> ignored (options.markdown=false)
            add_form.col_type = ColType::Integer;
            let int_def = add_form.build_column_def(cx).expect("valid Integer column");
            assert!(!int_def.options.markdown);

            // EditColumnForm: toggling markdown on existing Text column keeps col_type=None
            // (zero ALTER TABLE, metadata-only update).
            let schema = ColumnSchema {
                id: 1,
                table_id: 1,
                name: "notes".to_string(),
                display_name: "Notes".to_string(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                formula_version: 0,
                options: ColumnOptions::default(),
                width_px: 200.0,
                position: 1,
            };
            let mut edit_form =
                EditColumnForm::from_schema(&schema, None, EditColumnTab::General, window, cx);
            assert!(!edit_form.markdown);
            edit_form.markdown = true;
            let patch = edit_form.build_patch(cx).expect("valid patch");
            assert_eq!(patch.col_type, None, "toggling markdown must not ALTER TABLE");
            assert!(patch.options.expect("options present").markdown);

            edit_form.markdown = false;
            let patch_off = edit_form.build_patch(cx).expect("valid patch");
            assert_eq!(patch_off.col_type, None);
            assert!(!patch_off.options.expect("options present").markdown);

            // DefaultValueMode::Formula in QuickAddColumnForm & EditColumnForm
            let engine = teabloom_core::FormulaEngine::new();
            let mut date_add = QuickAddColumnForm::new(None, window, cx);
            date_add
                .display_name_input
                .update(cx, |s, cx| s.set_value("Due Date", window, cx));
            date_add.col_type = ColType::Date;
            date_add.default_mode = DefaultValueMode::Formula;
            date_add
                .default_formula_input
                .update(cx, |s, cx| s.set_value("today()", window, cx));
            assert!(matches!(date_add.preview_default_formula_with(&engine, cx), Some(Ok(_))));
            let date_def = date_add.build_column_def(cx).expect("valid date formula col");
            assert_eq!(date_def.options.default_formula.as_deref(), Some("today()"));
            assert!(date_def.options.default_value.is_none());

            // Invalid formula shows error preview and blocks build_column_def
            date_add
                .default_formula_input
                .update(cx, |s, cx| s.set_value("row.title", window, cx));
            assert!(matches!(date_add.preview_default_formula_with(&engine, cx), Some(Err(_))));
            assert!(date_add.build_column_def(cx).is_err());

            // Non-standard `today() + 7` is rejected by QuickJS Date coercion
            date_add
                .default_formula_input
                .update(cx, |s, cx| s.set_value("today() + 7", window, cx));
            assert!(matches!(date_add.preview_default_formula_with(&engine, cx), Some(Err(_))));

            // EditColumnForm opens in Formula mode when default_formula is present & preserves col_type=None
            let date_schema = ColumnSchema {
                id: 2,
                table_id: 1,
                name: "due_date".to_string(),
                display_name: "Due Date".to_string(),
                col_type: ColType::Date,
                is_formula: false,
                formula_expr: None,
                formula_version: 0,
                options: ColumnOptions {
                    default_formula: Some("addDays(today(), 7)".to_string()),
                    ..Default::default()
                },
                width_px: 120.0,
                position: 2,
            };
            let edit_date =
                EditColumnForm::from_schema(&date_schema, None, EditColumnTab::General, window, cx);
            assert_eq!(edit_date.default_mode, DefaultValueMode::Formula);
            assert!(matches!(edit_date.preview_default_formula_with(&engine, cx), Some(Ok(_))));
            let date_patch = edit_date.build_patch(cx).expect("valid date patch");
            assert_eq!(date_patch.col_type, None, "updating default_formula must not ALTER TABLE");
            assert_eq!(
                date_patch.options.expect("options").default_formula.as_deref(),
                Some("addDays(today(), 7)")
            );
        });
    }

    #[test]
    fn trigger_ux_helpers_cover_labels_case_fix_debounce_and_dynamic_presets() {
        // 1. Debounce budget strictly <= 150ms (enforced at compile time)
        const {
            assert!(TRIGGER_PREVIEW_DEBOUNCE_MS <= 150);
        }

        // 2. Column display label uses 展示名(物理名) when distinct, single 物理名 when equal
        assert_eq!(
            format_trigger_column_label("状态", "status"),
            "状态(status)"
        );
        assert_eq!(
            format_trigger_column_label("Finish Date", "finish_date"),
            "Finish Date(finish_date)"
        );
        assert_eq!(format_trigger_column_label("status", "status"), "status");
        assert_eq!(format_trigger_column_label("", "status"), "status");
        assert_eq!(format_trigger_column_label("  status  ", "status"), "status");

        // 3. row.<unknown> case correction replacement respects word boundaries & bracket forms
        assert_eq!(
            replace_trigger_column_ref(
                "row.Status === 'Done' && row.StatusCode !== 1 ? row['Status'] : old?.Status",
                "row",
                "Status",
                "status"
            ),
            "row.status === 'Done' && row.StatusCode !== 1 ? row['status'] : old?.Status"
        );
        assert_eq!(
            replace_trigger_column_ref(
                "old?.Status === 'Done' ? old[\"Status\"] : undefined",
                "old",
                "Status",
                "status"
            ),
            "old?.status === 'Done' ? old[\"status\"] : undefined"
        );

        // 4. Dynamic presets adapt to actual schema column names & Chinese choices
        let schema = teabloom_core::TableSchema {
            id: 1,
            name: "proj".into(),
            display_name: "项目".into(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![
                ColumnSchema {
                    id: 1,
                    table_id: 1,
                    name: "stage".into(),
                    display_name: "阶段".into(),
                    col_type: ColType::SingleSelect,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions {
                        choices: vec![
                            SelectOption::new("待办", None),
                            SelectOption::new("进行中", None),
                            SelectOption::new("已完成", None),
                        ],
                        ..Default::default()
                    },
                    width_px: 120.0,
                    position: 0,
                },
                ColumnSchema {
                    id: 2,
                    table_id: 1,
                    name: "start_date".into(),
                    display_name: "开始日期".into(),
                    col_type: ColType::Date,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 120.0,
                    position: 1,
                },
                ColumnSchema {
                    id: 3,
                    table_id: 1,
                    name: "qty".into(),
                    display_name: "数量".into(),
                    col_type: ColType::Integer,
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
                    name: "price".into(),
                    display_name: "单价".into(),
                    col_type: ColType::Number,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    width_px: 100.0,
                    position: 3,
                },
            ],
        };

        let date_presets = build_dynamic_trigger_presets(
            &schema,
            Some("finish_date"),
            ColType::Date,
            &[],
            Locale::ZhCn,
        );
        assert_eq!(date_presets.len(), 3);
        assert_eq!(
            date_presets[0].expr,
            "row.stage === '已完成' ? (value ?? today()) : undefined"
        );
        assert_eq!(date_presets[0].watch_columns, vec!["stage".to_string()]);
        assert_eq!(
            date_presets[1].expr,
            "row.stage === '已完成' ? today() : null"
        );
        assert_eq!(
            date_presets[2].expr,
            "row.start_date ? addDays(row.start_date, 7) : undefined"
        );

        let num_presets = build_dynamic_trigger_presets(
            &schema,
            Some("total"),
            ColType::Number,
            &[],
            Locale::En,
        );
        assert!(
            num_presets
                .iter()
                .any(|p| p.expr == "(row.qty ?? 0) * (row.price ?? 0)"
                    && p.watch_columns == vec!["qty".to_string(), "price".to_string()])
        );

        // 5. AC-12 sample row context summary
        let sample_row = std::collections::BTreeMap::from([
            ("stage".to_string(), CellValue::Text("待办".to_string())),
            ("qty".to_string(), CellValue::Integer(3)),
            ("price".to_string(), CellValue::Number(19.5)),
        ]);
        assert_eq!(
            format_trigger_preview_sample_context(
                &schema,
                Some(1),
                &sample_row,
                &["stage".to_string()],
                "row.stage === '已完成' ? today() : undefined",
                Locale::ZhCn,
            ),
            "基于样本行 #1：stage = \"待办\""
        );
        assert_eq!(
            format_trigger_preview_sample_context(
                &schema,
                Some(1),
                &sample_row,
                &[],
                "(row.qty ?? 0) * (row.price ?? 0)",
                Locale::En,
            ),
            "Based on sample row #1: qty = 3, price = 19.5"
        );
        assert_eq!(
            format_trigger_preview_sample_context(
                &schema,
                None,
                &std::collections::BTreeMap::new(),
                &[],
                "today()",
                Locale::ZhCn,
            ),
            "基于空样本行（表暂无数据）"
        );
    }
}
