use gpui_kit::component::input::InputState;
use gpui_kit::{App, AppContext as _, Entity, Window};
use teabloom_core::{
    ColType, ColumnOptions, NewColumnDef, NewTableDef, SelectOption, TeabloomConfig,
    validate_column_name, validate_table_name,
};

pub const PHYSICAL_COL_TYPES: &[ColType] = &[
    ColType::Text,
    ColType::Integer,
    ColType::Number,
    ColType::Boolean,
    ColType::Date,
    ColType::SingleSelect,
    ColType::MultiSelect,
    ColType::Reference,
];

pub fn col_type_label(ty: ColType) -> &'static str {
    match ty {
        ColType::Text => "Text",
        ColType::Integer => "Integer",
        ColType::Number => "Number",
        ColType::Boolean => "Checkbox",
        ColType::Date => "Date",
        ColType::SingleSelect => "Select",
        ColType::MultiSelect => "Multi-Select",
        ColType::Reference => "Reference",
        ColType::Formula => "Formula",
    }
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
    ManageColumns(ManageColumnsForm),
    ConnectionSettings(ConnectionForm),
}

pub struct DraftColumnInput {
    pub id_input: Entity<InputState>,
    pub title_input: Entity<InputState>,
    pub col_type: ColType,
    pub choices_input: Entity<InputState>,
    pub ref_table: Option<String>,
    pub stepper: bool,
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
        let id_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("column_id");
            if !default_id.is_empty() {
                s.set_value(default_id, window, cx);
            }
            s
        });
        let title_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("Display Title");
            if !default_title.is_empty() {
                s.set_value(default_title, window, cx);
            }
            s
        });
        let choices_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Choices (comma-separated, e.g. Todo, Done)")
        });
        Self {
            id_input,
            title_input,
            col_type,
            choices_input,
            ref_table: default_ref,
            stepper: false,
        }
    }

    pub fn build_def(&self, cx: &App) -> Result<NewColumnDef, String> {
        let raw_title = self.title_input.read(cx).value().trim().to_string();
        let raw_id = self.id_input.read(cx).value().trim().to_string();
        let name = if raw_id.is_empty() {
            slugify_identifier(&raw_title)
        } else {
            raw_id
        };
        if name.is_empty() {
            return Err("Every column must have a valid identifier (snake_case).".to_string());
        }
        validate_column_name(&name).map_err(|e| e.to_string())?;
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
                    .ok_or_else(|| {
                        format!("Reference column `{name}` requires a target table.")
                    })?;
                options.ref_table = Some(target.to_string());
            }
            ColType::Integer | ColType::Number => {
                options.stepper = self.stepper;
            }
            _ => {}
        }

        let width_px = match self.col_type {
            ColType::Text => 220.0,
            ColType::Boolean => 76.0,
            ColType::Integer | ColType::Number => 110.0,
            ColType::Date => 120.0,
            ColType::SingleSelect | ColType::MultiSelect | ColType::Reference => 140.0,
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
    pub columns: Vec<DraftColumnInput>,
    pub error: Option<String>,
    pub submitting: bool,
}

impl CreateTableForm {
    pub fn new(default_ref: Option<String>, window: &mut Window, cx: &mut App) -> Self {
        let display_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Project Roadmap"));
        let table_id_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("auto snake_case (e.g. project_roadmap)")
        });
        let initial_col =
            DraftColumnInput::new("title", "Title", ColType::Text, default_ref, window, cx);
        Self {
            display_name_input,
            table_id_input,
            tree_enabled: true,
            columns: vec![initial_col],
            error: None,
            submitting: false,
        }
    }

    pub fn build_table_def(&self, cx: &App) -> Result<NewTableDef, String> {
        let display_raw = self.display_name_input.read(cx).value().trim().to_string();
        let id_raw = self.table_id_input.read(cx).value().trim().to_string();
        let name = if id_raw.is_empty() {
            slugify_identifier(&display_raw)
        } else {
            id_raw
        };
        if name.is_empty() {
            return Err("Enter a table display name or snake_case table ID.".to_string());
        }
        validate_table_name(&name).map_err(|e| e.to_string())?;
        let display_name = if display_raw.is_empty() {
            name.clone()
        } else {
            display_raw
        };
        if self.columns.is_empty() {
            return Err("Add at least one column.".to_string());
        }
        let mut columns = Vec::with_capacity(self.columns.len());
        let mut seen = std::collections::HashSet::new();
        for draft in &self.columns {
            let def = draft.build_def(cx)?;
            if !seen.insert(def.name.clone()) {
                return Err(format!("Duplicate column identifier `{}`.", def.name));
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

pub struct ManageColumnsForm {
    pub col_id_input: Entity<InputState>,
    pub display_name_input: Entity<InputState>,
    pub col_type: ColType,
    pub choices_input: Entity<InputState>,
    pub unit_input: Entity<InputState>,
    pub ref_table: Option<String>,
    pub stepper: bool,
    pub pending_drop_col: Option<String>,
    pub error: Option<String>,
    pub submitting: bool,
}

impl ManageColumnsForm {
    pub fn new(default_ref: Option<String>, window: &mut Window, cx: &mut App) -> Self {
        let col_id_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("auto snake_case (e.g. priority)"));
        let display_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. Priority"));
        let choices_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Comma-separated choices, e.g. Low, Medium, High")
        });
        let unit_input = cx.new(|cx| InputState::new(window, cx).placeholder("Unit (e.g. ¥, %)"));
        Self {
            col_id_input,
            display_name_input,
            col_type: ColType::Text,
            choices_input,
            unit_input,
            ref_table: default_ref,
            stepper: false,
            pending_drop_col: None,
            error: None,
            submitting: false,
        }
    }

    pub fn build_column_def(&self, cx: &App) -> Result<NewColumnDef, String> {
        let raw_title = self.display_name_input.read(cx).value().trim().to_string();
        let raw_id = self.col_id_input.read(cx).value().trim().to_string();
        let name = if raw_id.is_empty() {
            slugify_identifier(&raw_title)
        } else {
            raw_id
        };
        if name.is_empty() {
            return Err("Enter a column title or snake_case column ID.".to_string());
        }
        validate_column_name(&name).map_err(|e| e.to_string())?;
        let display_name = if raw_title.is_empty() {
            name.clone()
        } else {
            raw_title
        };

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
                    .ok_or_else(|| "Select a target table for this Reference column.".to_string())?;
                options.ref_table = Some(target.to_string());
            }
            ColType::Integer | ColType::Number => {
                options.stepper = self.stepper;
            }
            _ => {}
        }

        let width_px = match self.col_type {
            ColType::Text => 200.0,
            ColType::Boolean => 76.0,
            ColType::Integer | ColType::Number => 110.0,
            ColType::Date => 120.0,
            ColType::SingleSelect | ColType::MultiSelect | ColType::Reference => 140.0,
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

pub struct ConnectionForm {
    pub url_input: Entity<InputState>,
    pub testing: bool,
    pub error: Option<String>,
    pub status: Option<String>,
    pub env_override_active: bool,
}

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

        let url_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx)
                .placeholder("postgres://user:password@host:5432/teabloom");
            if !prefill.is_empty() {
                s.set_value(&prefill, window, cx);
            }
            s
        });
        Self {
            url_input,
            testing: false,
            error: None,
            status: None,
            env_override_active,
        }
    }
}
