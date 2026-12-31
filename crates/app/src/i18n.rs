//! Compile-time checked internationalization (English & Simplified Chinese) with system locale
//! auto-detection and runtime switching via a GPUI `Global`.

use gpui_kit::{App, Global};
use teabloom_core::{
    ColType, FilterCombinator, FilterOp, GroupAggOp, ImportErrorKind, ImportRowError, ViewType,
};
#[cfg(not(target_family = "wasm"))]
use teabloom_core::{RuntimeInstallCapability, UpdateChannel, UpdateErrorKind};

/// User-selected language preference persisted in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LocalePreference {
    #[default]
    System,
    En,
    ZhCn,
}

impl LocalePreference {
    pub fn from_config_str(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("zh") | Some("zh-cn") | Some("zh_cn") | Some("zh-hans") => Self::ZhCn,
            Some("en") | Some("en-us") | Some("en_us") => Self::En,
            _ => Self::System,
        }
    }

    pub fn as_config_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::En => "en",
            Self::ZhCn => "zh-CN",
        }
    }

    pub fn resolve(self) -> Locale {
        match self {
            Self::System => detect_system_locale(),
            Self::En => Locale::En,
            Self::ZhCn => Locale::ZhCn,
        }
    }
}

/// Active resolved UI language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Locale {
    #[default]
    En,
    ZhCn,
}

/// Global GPUI state holding the user's locale preference and resolved active locale.
#[derive(Debug, Clone, Copy)]
pub struct I18n {
    pub preference: LocalePreference,
    pub locale: Locale,
}

impl Global for I18n {}

impl I18n {
    pub fn from_config(raw: Option<&str>) -> Self {
        let preference = LocalePreference::from_config_str(raw);
        Self {
            preference,
            locale: preference.resolve(),
        }
    }

    pub fn with_preference(preference: LocalePreference) -> Self {
        Self {
            preference,
            locale: preference.resolve(),
        }
    }
}

/// Read the active resolved [`Locale`] from the GPUI global (defaults to English if uninitialized).
#[inline]
pub fn current_locale(cx: &App) -> Locale {
    cx.try_global::<I18n>().map(|g| g.locale).unwrap_or(Locale::En)
}

/// Read the active [`LocalePreference`] from the GPUI global.
#[inline]
pub fn current_preference(cx: &App) -> LocalePreference {
    cx.try_global::<I18n>()
        .map(|g| g.preference)
        .unwrap_or(LocalePreference::System)
}

/// Detect the OS UI language (checks macOS `NSLocale::preferredLanguages` first on macOS, then
/// `LC_ALL` / `LC_MESSAGES` / `LANG`).
pub fn detect_system_locale() -> Locale {
    #[cfg(target_family = "wasm")]
    {
        if let Some(lang) = crate::web_platform::detect_browser_locale() {
            let lower = lang.trim().to_ascii_lowercase();
            if lower.starts_with("zh") {
                return Locale::ZhCn;
            }
            if !lower.is_empty() {
                return Locale::En;
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::NSLocale;
        let langs = NSLocale::preferredLanguages();
        if let Some(first) = langs.firstObject() {
            let tag = first.to_string().to_ascii_lowercase();
            if tag.starts_with("zh") {
                return Locale::ZhCn;
            }
            if !tag.is_empty() {
                return Locale::En;
            }
        }
    }

    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(var) {
            let lower = val.trim().to_ascii_lowercase();
            if lower.starts_with("zh") {
                return Locale::ZhCn;
            }
            if !lower.is_empty() && lower != "c" && lower != "posix" {
                return Locale::En;
            }
        }
    }

    Locale::En
}

/// Format a non-negative integer with thousands separators (e.g. `10,000`) for uniform figures.
pub fn format_usize(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Format a signed 64-bit integer with thousands separators.
pub fn format_i64(n: i64) -> String {
    if n < 0 {
        format!("-{}", format_usize(n.unsigned_abs() as usize))
    } else {
        format_usize(n as usize)
    }
}

#[cfg_attr(target_family = "wasm", allow(dead_code))]
impl Locale {
    #[inline]
    pub fn pick<'a>(self, en: &'a str, zh: &'a str) -> &'a str {
        match self {
            Self::En => en,
            Self::ZhCn => zh,
        }
    }

    // --- Native menus ---

    pub fn menu_open_main_window(self) -> &'static str {
        self.pick("Open Main Window", "打开主窗口")
    }

    pub fn menu_settings(self) -> &'static str {
        self.pick("Settings…", "设置…")
    }

    pub fn menu_check_updates(self) -> &'static str {
        self.pick("Check for Updates…", "检查更新…")
    }

    pub fn menu_changelog(self) -> &'static str {
        self.pick("Changelog", "查看更新日志")
    }

    pub fn menu_quit(self) -> &'static str {
        self.pick("Quit Teabloom", "退出 Teabloom")
    }

    pub fn menu_edit(self) -> &'static str {
        self.pick("Edit", "编辑")
    }

    pub fn menu_undo(self) -> &'static str {
        self.pick("Undo", "撤销")
    }

    pub fn menu_redo(self) -> &'static str {
        self.pick("Redo", "重做")
    }

    pub fn menu_view(self) -> &'static str {
        self.pick("View", "视图")
    }

    pub fn menu_toggle_left_sidebar(self) -> &'static str {
        self.pick("Toggle Left Sidebar", "切换左侧边栏")
    }

    pub fn menu_toggle_right_dock(self) -> &'static str {
        self.pick("Toggle Right Dock", "切换右侧栏")
    }

    // --- Column types ---

    pub fn col_type_label(self, ty: ColType) -> &'static str {
        match ty {
            ColType::Text => self.pick("Text", "文本"),
            ColType::Url => self.pick("URL", "链接"),
            ColType::Integer => self.pick("Integer", "整数"),
            ColType::Number => self.pick("Number", "小数"),
            ColType::Boolean => self.pick("Checkbox", "复选框"),
            ColType::Date => self.pick("Date", "日期"),
            ColType::CreatedAt => self.pick("Created Time", "创建时间"),
            ColType::UpdatedAt => self.pick("Updated Time", "更新时间"),
            ColType::SingleSelect => self.pick("Select", "单选"),
            ColType::MultiSelect => self.pick("Multi-select", "多选"),
            ColType::Attachment => self.pick("Attachment", "附件"),
            ColType::Reference => self.pick("Reference", "关联"),
            ColType::Formula => self.pick("Formula", "公式"),
        }
    }

    pub fn ctx_open_link(self) -> &'static str {
        self.pick("Open link", "打开链接")
    }

    pub fn ctx_copy_link(self) -> &'static str {
        self.pick("Copy link", "复制链接")
    }

    pub fn ctx_edit_link(self) -> &'static str {
        self.pick("Edit link", "编辑链接")
    }

    pub fn url_placeholder(self) -> &'static str {
        "https://example.com"
    }

    pub fn readonly_system_timestamp_hint(self) -> &'static str {
        self.pick(
            "Automatically maintained by the system (read-only)",
            "由系统自动维护时间戳（只读）",
        )
    }

    // --- Connection & sidebar ---

    pub fn status_connecting(self) -> &'static str {
        self.pick("Connecting…", "正在连接…")
    }

    pub fn status_syncing(self) -> &'static str {
        self.pick("Syncing…", "正在同步…")
    }

    pub fn status_offline_ro(self) -> &'static str {
        self.pick("Offline · Read-only", "离线 · 只读")
    }

    pub fn status_seeding(self) -> &'static str {
        self.pick("Seeding…", "写入示例数据…")
    }

    pub fn status_live(self) -> &'static str {
        self.pick("Live sync", "实时同步")
    }

    pub fn status_connected(self) -> &'static str {
        self.pick("Connected", "已连接")
    }

    pub fn status_demo(self) -> &'static str {
        self.pick("Demo mode", "演示模式")
    }

    pub fn sidebar_tables(self) -> &'static str {
        self.pick("Tables", "数据表")
    }

    pub fn btn_new(self) -> &'static str {
        self.pick("New", "新建")
    }

    pub fn btn_settings(self) -> &'static str {
        self.pick("Settings", "设置")
    }

    pub fn menu_rename_table(self) -> &'static str {
        self.pick("Table settings…", "表设置…")
    }

    pub fn menu_delete_table(self) -> &'static str {
        self.pick("Delete table", "删除表")
    }

    // --- Toolbar & View bar ---

    pub fn filter_placeholder(self) -> &'static str {
        self.pick("Filter", "筛选")
    }

    pub fn fields_label(self, hidden_count: usize) -> String {
        if hidden_count == 0 {
            self.pick("Fields", "字段").to_string()
        } else {
            match self {
                Self::En => format!("Fields · {hidden_count}"),
                Self::ZhCn => format!("字段 · 隐 {hidden_count}"),
            }
        }
    }

    pub fn show_all_columns(self) -> &'static str {
        self.pick("Show all columns", "显示全部列")
    }

    pub fn expand_all(self) -> &'static str {
        self.pick("Expand all", "全部展开")
    }

    pub fn collapse_all(self) -> &'static str {
        self.pick("Collapse all", "全部折叠")
    }

    pub fn btn_new_row(self) -> &'static str {
        self.pick("Row", "新建行")
    }

    pub fn menu_new_sibling_row(self) -> &'static str {
        self.pick("New row", "新建同级行")
    }

    pub fn menu_new_child_row(self) -> &'static str {
        self.pick("New child row", "新建子行")
    }

    pub fn read_only_badge(self) -> &'static str {
        self.pick("Read-only", "只读")
    }

    pub fn btn_add_view(self) -> &'static str {
        self.pick("View", "视图")
    }

    pub fn view_default_name(self) -> &'static str {
        self.pick("Default", "默认")
    }

    pub fn menu_rename_view(self) -> &'static str {
        self.pick("Rename view…", "重命名视图…")
    }

    pub fn menu_switch_flat(self) -> &'static str {
        self.pick("Switch to flat grid", "切换为平铺表格")
    }

    pub fn menu_switch_tree(self) -> &'static str {
        self.pick("Switch to tree grid", "切换为树状表格")
    }

    pub fn menu_delete_view(self) -> &'static str {
        self.pick("Delete view", "删除视图")
    }

    pub fn menu_duplicate_view(self) -> &'static str {
        self.pick("Duplicate view", "复制视图")
    }

    pub fn view_copy_suffix(self) -> &'static str {
        self.pick("Copy", "副本")
    }

    pub fn palette_act_duplicate_view(self) -> &'static str {
        self.pick("Duplicate Current View", "复制当前视图")
    }

    pub fn banner_view_duplicated(self, name: &str) -> String {
        match self {
            Locale::En => format!("Duplicated view \"{name}\""),
            Locale::ZhCn => format!("已复制视图「{name}」"),
        }
    }

    pub fn banner_view_duplicate_failed(self, err: &str) -> String {
        match self {
            Locale::En => format!("Failed to duplicate view: {err}"),
            Locale::ZhCn => format!("复制视图失败：{err}"),
        }
    }

    pub fn banner_view_reorder_failed(self, err: &str) -> String {
        match self {
            Locale::En => format!("Failed to reorder views: {err}"),
            Locale::ZhCn => format!("调整视图顺序失败：{err}"),
        }
    }

    pub fn menu_lock_view(self) -> &'static str {
        self.pick("Lock view", "锁定视图")
    }

    pub fn menu_unlock_view(self) -> &'static str {
        self.pick("Unlock view", "解锁视图")
    }

    pub fn menu_toggle_lock_view(self) -> &'static str {
        self.pick("Lock / Unlock View", "锁定 / 解锁视图")
    }

    pub fn btn_lock_view(self) -> &'static str {
        self.pick("Lock", "锁定")
    }

    pub fn btn_view_locked(self) -> &'static str {
        self.pick("Locked", "已锁定")
    }

    pub fn tooltip_view_locked(self) -> &'static str {
        self.pick(
            "View is locked. Unlock to edit view settings.",
            "视图已锁定，请先解锁",
        )
    }

    pub fn tooltip_lock_view(self) -> &'static str {
        self.pick("Lock view settings", "锁定视图配置")
    }

    pub fn tooltip_unlock_view(self) -> &'static str {
        self.pick(
            "View is locked. Click to unlock.",
            "视图已锁定，点击解锁",
        )
    }

    pub fn banner_view_locked_sort_drag(self) -> &'static str {
        self.pick(
            "View is locked. Unlock to drag rows and clear active sorting.",
            "视图已锁定，请先解锁后再拖拽调整手动顺序",
        )
    }

    pub fn banner_view_locked_jump_filter(self) -> &'static str {
        self.pick(
            "View is locked. Unlock before clearing filters to reveal this row.",
            "视图已锁定，请先解锁后再清除筛选定位该行",
        )
    }

    pub fn palette_act_lock_view(self) -> &'static str {
        self.pick("Lock View", "锁定视图")
    }

    pub fn palette_act_unlock_view(self) -> &'static str {
        self.pick("Unlock View", "解锁视图")
    }

    pub fn palette_disabled_view_locked(self) -> &'static str {
        self.pick("View locked", "视图已锁定")
    }

    pub fn row_count_compact(self, visible: usize, total: usize) -> String {
        if visible == total {
            format_usize(total)
        } else {
            format!("{} / {}", format_usize(visible), format_usize(total))
        }
    }

    // --- Table header column menu ---

    pub fn col_menu_edit(self) -> &'static str {
        self.pick("Edit column…", "编辑列…")
    }

    pub fn col_menu_sort_asc(self) -> &'static str {
        self.pick("Sort ascending", "升序排列")
    }

    pub fn col_menu_sort_desc(self) -> &'static str {
        self.pick("Sort descending", "降序排列")
    }

    pub fn col_menu_clear_sort(self) -> &'static str {
        self.pick("Clear sort", "清除排序")
    }

    pub fn col_menu_hide(self) -> &'static str {
        self.pick("Hide in this view", "在此视图隐藏")
    }

    pub fn col_menu_freeze_first_column(self) -> &'static str {
        self.pick("Freeze first column", "冻结首列")
    }

    pub fn col_menu_unfreeze_first_column(self) -> &'static str {
        self.pick("Unfreeze first column", "取消冻结首列")
    }

    pub fn col_menu_reset_width(self) -> &'static str {
        self.pick("Reset column width", "重置列宽")
    }

    pub fn menu_reset_all_column_widths(self) -> &'static str {
        self.pick("Reset all column widths", "重置全部列宽")
    }

    pub fn menu_reset_column_order(self) -> &'static str {
        self.pick("Reset column order", "重置列顺序")
    }

    pub fn col_menu_delete(self) -> &'static str {
        self.pick("Delete column", "删除列")
    }

    // --- Panels ---

    pub fn panel_grid_tab(self) -> &'static str {
        self.pick("Table", "表格")
    }

    pub fn panel_detail_title(self, row_id: Option<i64>) -> String {
        match (self, row_id) {
            (Self::En, Some(id)) => format!("Detail · #{id}"),
            (Self::ZhCn, Some(id)) => format!("详情 · #{id}"),
            (Self::En, None) => "Detail".to_string(),
            (Self::ZhCn, None) => "详情".to_string(),
        }
    }

    pub fn panel_detail_tab(self) -> &'static str {
        self.pick("Detail", "详情")
    }

    pub fn panel_formulas_title(self) -> &'static str {
        self.pick("Summary & Formulas", "汇总与公式")
    }

    pub fn panel_formulas_tab(self) -> &'static str {
        self.pick("Formulas", "公式")
    }

    pub fn no_row_selected(self) -> &'static str {
        self.pick("No row selected", "未选中行")
    }

    pub fn no_row_selected_hint(self) -> &'static str {
        self.pick("Select a row to inspect or edit fields", "选择任意一行查看或编辑字段")
    }

    pub fn row_removed(self) -> &'static str {
        self.pick("Row removed", "该行已删除")
    }

    pub fn detail_parent_label(self, parent: Option<&str>) -> String {
        let p = parent.unwrap_or_else(|| self.root_label());
        match self {
            Self::En => format!("Parent · {p}"),
            Self::ZhCn => format!("父节点 · {p}"),
        }
    }

    pub fn detail_children_label(self, count: usize) -> String {
        match self {
            Self::En => format!("Children · {}", format_usize(count)),
            Self::ZhCn => format!("子行 · {}", format_usize(count)),
        }
    }

    pub fn root_label(self) -> &'static str {
        self.pick("Root", "根节点")
    }

    pub fn root_top_level(self) -> &'static str {
        self.pick("Root (top level)", "根节点（顶层）")
    }

    pub fn move_parent(self) -> &'static str {
        self.pick("Move parent", "更改父节点")
    }

    pub fn select_new_parent(self) -> &'static str {
        self.pick("Select parent (descendants excluded)", "选择新父节点（已排除子节点）")
    }

    pub fn btn_close(self) -> &'static str {
        self.pick("Close", "关闭")
    }

    pub fn btn_cancel(self) -> &'static str {
        self.pick("Cancel", "取消")
    }

    pub fn btn_save(self) -> &'static str {
        self.pick("Save", "保存")
    }

    pub fn btn_delete(self) -> &'static str {
        self.pick("Delete", "删除")
    }

    pub fn btn_clear(self) -> &'static str {
        self.pick("Clear", "清空")
    }

    pub fn btn_add_child(self) -> &'static str {
        self.pick("Child", "子行")
    }

    pub fn empty_value(self) -> &'static str {
        self.pick("Empty", "空")
    }

    pub fn checkbox_checked(self) -> &'static str {
        self.pick("Checked", "已勾选")
    }

    pub fn checkbox_unchecked(self) -> &'static str {
        self.pick("Unchecked", "未勾选")
    }

    pub fn no_target_rows(self) -> &'static str {
        self.pick("No linked rows available", "关联表暂无可选记录")
    }

    pub fn loading_table_fallback(self) -> &'static str {
        self.pick("Loading table…", "正在加载数据表…")
    }

    // --- Summary & Formulas ---

    pub fn metric_visible_total(self) -> &'static str {
        self.pick("Visible / Total", "可见 / 总计")
    }

    pub fn metric_top_roots(self) -> &'static str {
        self.pick("Top roots", "顶层节点")
    }

    pub fn formula_studio_heading(self) -> &'static str {
        self.pick("QuickJS formulas", "QuickJS 公式")
    }

    pub fn formula_col_id(self) -> &'static str {
        self.pick("Column ID", "列标识")
    }

    pub fn formula_title(self) -> &'static str {
        self.pick("Title", "标题")
    }

    pub fn formula_unit(self) -> &'static str {
        self.pick("Unit", "单位")
    }

    pub fn formula_expr_label(self) -> &'static str {
        self.pick("Expression (50ms · 32MB sandbox)", "表达式（50ms · 32MB 沙箱）")
    }

    pub fn formula_id_placeholder(self) -> &'static str {
        self.pick("margin_pct", "margin_pct")
    }

    pub fn formula_title_placeholder(self) -> &'static str {
        self.pick("Margin", "毛利率")
    }

    pub fn formula_unit_placeholder(self) -> &'static str {
        self.pick("%, ¥, $", "%, ¥, $")
    }

    pub fn formula_expr_placeholder(self) -> &'static str {
        self.pick(
            "round((row.qty || 0) * (row.unit_price || 0), 2)",
            "round((row.qty || 0) * (row.unit_price || 0), 2)",
        )
    }

    pub fn btn_dry_run(self) -> &'static str {
        self.pick("Test", "试算")
    }

    pub fn btn_save_formula(self) -> &'static str {
        self.pick("Save formula", "保存公式")
    }

    pub fn formula_ro_hint(self) -> &'static str {
        self.pick("Read-only (test still works)", "只读模式（仍可试算）")
    }

    pub fn formula_avg_prefix(self) -> &'static str {
        self.pick("Avg", "均值")
    }

    pub fn formula_err_suffix(self) -> &'static str {
        self.pick("err", "错误")
    }

    pub fn formula_dry_run_ok(self) -> &'static str {
        self.pick("Preview", "试算结果")
    }

    pub fn formula_saved_msg(self, name: &str) -> String {
        match self {
            Self::En => format!("Saved formula `{name}`"),
            Self::ZhCn => format!("已保存公式 `{name}`"),
        }
    }

    pub fn formula_removed_msg(self, name: &str) -> String {
        match self {
            Self::En => format!("Removed formula `{name}`"),
            Self::ZhCn => format!("已删除公式 `{name}`"),
        }
    }

    // --- Banners ---

    pub fn btn_reparent_children(self) -> &'static str {
        self.pick("Reparent children", "提升子行")
    }

    pub fn btn_delete_subtree(self) -> &'static str {
        self.pick("Delete subtree", "删除子树")
    }

    pub fn btn_reload_table(self) -> &'static str {
        self.pick("Reload", "重新加载")
    }

    pub fn btn_confirm_delete_table(self) -> &'static str {
        self.pick("Delete table", "确认删除表")
    }

    pub fn btn_retry_connect(self) -> &'static str {
        self.pick("Retry", "重试连接")
    }

    pub fn btn_configure_pg(self) -> &'static str {
        self.pick("Configure", "配置连接")
    }

    pub fn btn_connect_pg(self) -> &'static str {
        self.pick("Connect PostgreSQL", "连接 PostgreSQL")
    }

    pub fn btn_dismiss(self) -> &'static str {
        self.pick("Dismiss", "忽略")
    }

    // --- Sheets: Create Table ---

    pub fn sheet_create_table_title(self) -> &'static str {
        self.pick("New table", "新建表")
    }

    pub fn field_display_name(self) -> &'static str {
        self.pick("Name", "名称")
    }

    pub fn field_table_id(self) -> &'static str {
        self.pick("Table ID (optional)", "表标识（可选）")
    }

    pub fn field_tree_hierarchy(self) -> &'static str {
        self.pick("Tree hierarchy", "启用树层级")
    }

    pub fn toggle_advanced_open(self) -> &'static str {
        self.pick("Hide advanced options", "收起高级选项")
    }

    pub fn toggle_advanced_closed(self) -> &'static str {
        self.pick("Advanced options (ID & initial columns)", "高级选项（表标识与初始列）")
    }

    pub fn initial_columns_heading(self) -> &'static str {
        self.pick("Initial columns (first column is primary)", "初始列（首列为主列）")
    }

    pub fn btn_add_field(self) -> &'static str {
        self.pick("Add field", "添加列")
    }

    pub fn btn_create_table(self) -> &'static str {
        self.pick("Create table", "创建表")
    }

    pub fn field_reference_target(self) -> &'static str {
        self.pick("Target table", "关联目标表")
    }

    pub fn field_stepper(self) -> &'static str {
        self.pick("Show − / + stepper", "显示 − / + 步进按钮")
    }

    // --- Sheets: Rename / Table Settings ---

    pub fn sheet_table_settings_title(self, table_name: &str) -> String {
        match self {
            Self::En => format!("Table settings · {table_name}"),
            Self::ZhCn => format!("表设置 · {table_name}"),
        }
    }

    // --- Sheets: Quick Add Column / Edit Column ---

    pub fn sheet_add_column_title(self) -> &'static str {
        self.pick("Add column", "新增列")
    }

    pub fn field_column_name(self) -> &'static str {
        self.pick("Column name", "列名")
    }

    pub fn field_column_type(self) -> &'static str {
        self.pick("Type", "类型")
    }

    pub fn field_choices_csv(self) -> &'static str {
        self.pick("Options (comma-separated)", "选项（逗号分隔）")
    }

    pub fn field_unit_optional(self) -> &'static str {
        self.pick("Unit (optional)", "单位（可选）")
    }

    pub fn sheet_edit_column_title(self, col_name: &str) -> String {
        match self {
            Self::En => format!("Edit column · {col_name}"),
            Self::ZhCn => format!("编辑列 · {col_name}"),
        }
    }

    pub fn btn_confirm_delete(self) -> &'static str {
        self.pick("Confirm delete", "确认删除")
    }

    pub fn btn_deleting(self) -> &'static str {
        self.pick("Deleting...", "删除中...")
    }

    pub fn err_drop_column_read_only(self) -> &'static str {
        self.pick(
            "Cannot delete column while connecting to PostgreSQL (read-only mode).",
            "正在连接 PostgreSQL（只读模式），暂无法删除列。",
        )
    }

    pub fn err_drop_last_column(self, col_name: &str) -> String {
        match self {
            Self::En => format!("Cannot delete `{col_name}`: a table must keep at least one column."),
            Self::ZhCn => format!("无法删除列「{col_name}」：数据表至少需要保留一列。"),
        }
    }

    pub fn err_drop_column_failed(self, col_name: &str, detail: &str) -> String {
        match self {
            Self::En => format!("Failed to delete column `{col_name}`: {detail}"),
            Self::ZhCn => format!("删除列「{col_name}」失败：{detail}"),
        }
    }

    pub fn err_worker_stopped(self) -> &'static str {
        self.pick("Background worker stopped.", "后台任务已中断。")
    }

    // --- Sheets: View Form ---

    pub fn sheet_new_view_title(self) -> &'static str {
        self.pick("New view", "新建视图")
    }

    pub fn sheet_rename_view_title(self) -> &'static str {
        self.pick("Rename view", "重命名视图")
    }

    pub fn field_view_name(self) -> &'static str {
        self.pick("View name", "视图名称")
    }

    pub fn field_view_type(self) -> &'static str {
        self.pick("View type", "视图类型")
    }

    pub fn view_type_tree(self) -> &'static str {
        self.pick("Tree grid", "树状表格")
    }

    pub fn view_type_flat(self) -> &'static str {
        self.pick("Flat grid", "平铺表格")
    }

    pub fn view_default_name_for_type(self, view_type: ViewType) -> &'static str {
        match view_type {
            ViewType::TreeGrid => self.pick("Tree view", "树状视图"),
            ViewType::Grid => self.pick("Grid view", "平铺视图"),
            ViewType::Kanban => self.pick("Kanban view", "看板视图"),
            ViewType::Gantt => self.pick("Gantt view", "甘特图"),
        }
    }

    pub fn view_type_desc(self, view_type: ViewType) -> &'static str {
        match view_type {
            ViewType::TreeGrid => self.pick(
                "Hierarchical rows with nesting",
                "支持父子层级折叠与拖拽排序",
            ),
            ViewType::Grid => self.pick(
                "Flat table for all records",
                "平铺展示全部记录，适合快速浏览",
            ),
            ViewType::Kanban => self.pick(
                "Group cards by status column",
                "按单选列分组为泳道卡片看板",
            ),
            ViewType::Gantt => self.pick(
                "Visual timeline by date range",
                "按起止日期在时间轴上展示排期",
            ),
        }
    }

    pub fn view_type_tree_disabled_hint(self) -> &'static str {
        self.pick("Tree mode is disabled on this table", "当前表未开启树状层级")
    }

    pub fn view_config_section_title(self) -> &'static str {
        self.pick("Initial settings", "初始配置")
    }

    pub fn view_form_keyboard_hint(self) -> &'static str {
        self.pick("Enter to confirm · Esc to cancel", "Enter 确认 · Esc 取消")
    }

    pub fn err_view_name_required(self) -> &'static str {
        self.pick("Enter a view name.", "请输入视图名称。")
    }

    pub fn err_view_name_exists(self, name: &str) -> String {
        match self {
            Self::En => format!("A view named `{name}` already exists."),
            Self::ZhCn => format!("已存在名为「{name}」的视图。"),
        }
    }

    pub fn btn_create_view(self) -> &'static str {
        self.pick("Create view", "创建视图")
    }

    // --- Sheets: Settings ---

    pub fn sheet_settings_title(self) -> &'static str {
        self.pick("Settings", "设置")
    }

    pub fn settings_language_heading(self) -> &'static str {
        self.pick("Language", "语言")
    }

    pub fn lang_follow_system(self) -> &'static str {
        self.pick("Follow system", "跟随系统")
    }

    pub fn settings_pg_heading(self) -> &'static str {
        self.pick("PostgreSQL connection", "PostgreSQL 连接")
    }

    pub fn settings_pg_hint(self, path: &str) -> String {
        match self {
            Self::En => format!("Saved with 0600 permissions to {path}"),
            Self::ZhCn => format!("以 0600 权限保存到 {path}，连接时自动执行迁移"),
        }
    }

    pub fn settings_env_override_note(self) -> &'static str {
        self.pick(
            "DATABASE_URL is set in this shell — saving connects now and updates config.toml for future launches",
            "当前终端设置了 DATABASE_URL，保存后会立即切换本次连接并写入 config.toml",
        )
    }

    pub fn btn_test_connect(self) -> &'static str {
        self.pick("Test & Connect", "测试并连接")
    }

    pub fn settings_workspace_heading(self) -> &'static str {
        self.pick("Workspace & cache", "工作区与缓存")
    }

    pub fn btn_reset_layout(self) -> &'static str {
        self.pick("Reset layout", "重置布局")
    }

    pub fn btn_refresh_tables(self) -> &'static str {
        self.pick("Refresh", "刷新数据")
    }

    pub fn btn_clear_cache(self) -> &'static str {
        self.pick("Clear cache", "清除本地缓存")
    }

    pub fn settings_dev_tools(self) -> &'static str {
        self.pick("Developer tools", "开发者工具")
    }

    pub fn btn_seed_samples(self) -> &'static str {
        self.pick("Seed sample tables", "写入示例表")
    }

    pub fn btn_seed_10k(self) -> &'static str {
        self.pick("Seed 10k stress table", "生成 10,000 行压测表")
    }

    // --- Dedicated Settings page ---

    pub fn settings_back_to_workspace(self) -> &'static str {
        self.pick("Back to workspace", "返回工作区")
    }

    pub fn settings_nav_general(self) -> &'static str {
        self.pick("General", "常规")
    }

    pub fn settings_nav_database(self) -> &'static str {
        self.pick("Database", "数据库连接")
    }

    pub fn settings_nav_workspace(self) -> &'static str {
        self.pick("Workspace & cache", "工作区与缓存")
    }

    pub fn settings_nav_developer(self) -> &'static str {
        self.pick("Developer", "开发者工具")
    }

    pub fn settings_general_subtitle(self) -> &'static str {
        self.pick(
            "Language preferences and keyboard shortcuts",
            "界面语言偏好与常用快捷键参考",
        )
    }

    pub fn settings_language_desc(self) -> &'static str {
        self.pick(
            "Display language for menus, panels, and labels (applied immediately)",
            "控制菜单、面板与提示的显示语言，切换后即时生效",
        )
    }

    pub fn settings_shortcuts_heading(self) -> &'static str {
        self.pick("Keyboard shortcuts", "快捷键")
    }

    pub fn settings_shortcuts_desc(self) -> &'static str {
        self.pick(
            "Works when focus is inside the grid and not editing a text field",
            "焦点位于表格且未在编辑文本时生效",
        )
    }

    pub fn shortcut_new_row(self) -> &'static str {
        self.pick("New sibling row", "新建同级行")
    }

    pub fn shortcut_new_child(self) -> &'static str {
        self.pick("New child row", "新建子行")
    }

    pub fn shortcut_edit_cell(self) -> &'static str {
        self.pick("Edit selected cell", "编辑当前单元格")
    }

    pub fn shortcut_toggle_expand(self) -> &'static str {
        self.pick("Expand / collapse node", "展开 / 折叠节点")
    }

    pub fn shortcut_undo_redo(self) -> &'static str {
        self.pick("Undo / Redo", "撤销 / 重做")
    }

    pub fn shortcut_indent_outdent(self) -> &'static str {
        self.pick("Indent / Outdent row", "增加 / 减少缩进")
    }

    pub fn shortcut_move_row(self) -> &'static str {
        self.pick("Move row up / down", "上移 / 下移行")
    }

    pub fn shortcut_delete_row(self) -> &'static str {
        self.pick("Delete selected row", "删除当前行")
    }

    pub fn shortcut_open_settings(self) -> &'static str {
        self.pick("Toggle Settings", "打开 / 关闭设置")
    }

    pub fn shortcut_toggle_left_sidebar(self) -> &'static str {
        self.pick("Toggle left sidebar", "显示 / 收起左侧边栏")
    }

    pub fn shortcut_toggle_right_dock(self) -> &'static str {
        self.pick("Toggle right dock", "显示 / 收起右侧栏")
    }

    pub fn settings_database_subtitle(self) -> &'static str {
        self.pick(
            "Connect to a PostgreSQL database for persistent storage and real-time sync",
            "连接 PostgreSQL 数据库以持久化数据并开启多端实时同步",
        )
    }

    pub fn settings_pg_uri_label(self) -> &'static str {
        self.pick("Connection URI", "连接地址（URI）")
    }

    pub fn settings_pg_status_connected(self, live: bool) -> &'static str {
        if live {
            self.pick("Connected · PostgreSQL (Live sync)", "已连接 · PostgreSQL（实时同步）")
        } else {
            self.pick("Connected · PostgreSQL", "已连接 · PostgreSQL")
        }
    }

    pub fn settings_sqlite_status_connected(self, filename: &str) -> String {
        match self {
            Self::En => format!("Connected · Local SQLite ({filename})"),
            Self::ZhCn => format!("已连接 · 本地 SQLite（{filename}）"),
        }
    }

    pub fn status_sqlite_local(self) -> &'static str {
        self.pick("Local SQLite", "本地 SQLite")
    }

    pub fn settings_db_mode_label(self) -> &'static str {
        self.pick("Storage Backend", "存储后端")
    }

    pub fn settings_db_mode_sqlite(self) -> &'static str {
        self.pick("Local SQLite", "本地 SQLite")
    }

    pub fn settings_db_mode_postgres(self) -> &'static str {
        self.pick("PostgreSQL", "PostgreSQL")
    }

    pub fn settings_sqlite_path_label(self) -> &'static str {
        self.pick("Local Database File Path", "本地数据库文件路径")
    }

    pub fn settings_sqlite_reset_default(self) -> &'static str {
        self.pick("Use Default Path", "恢复默认路径")
    }

    pub fn settings_sqlite_hint(self, cfg_path: &str) -> String {
        match self {
            Self::En => format!(
                "Zero-config single-file SQLite (WAL mode). Supports ~/... paths; saved as sqlite://... to {cfg_path} (shared with teabloom-mcp)."
            ),
            Self::ZhCn => format!(
                "零配置单文件本地 SQLite（WAL 模式），支持 ~/... 路径；将以 sqlite://... 写入 {cfg_path}（与 teabloom-mcp 共用）。"
            ),
        }
    }

    pub fn settings_pg_status_offline(self) -> &'static str {
        self.pick("Offline · Showing cached data (Read-only)", "离线状态 · 展示本地缓存（只读）")
    }

    pub fn settings_pg_status_connecting(self) -> &'static str {
        self.pick("Connecting to PostgreSQL…", "正在连接 PostgreSQL…")
    }

    pub fn settings_pg_status_demo(self) -> &'static str {
        self.pick("Local Demo mode · In-memory only", "本地演示模式 · 仅内存数据")
    }

    pub fn settings_conn_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Connection failed: {err}"),
            Self::ZhCn => format!("连接失败：{err}"),
        }
    }

    pub fn settings_conn_save_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Connected, but failed to save config.toml: {err}"),
            Self::ZhCn => format!("连接成功，但写入 config.toml 失败：{err}"),
        }
    }

    pub fn settings_conn_worker_stopped(self) -> &'static str {
        self.pick(
            "Background connection check stopped.",
            "后台连接检测任务已中止。",
        )
    }

    pub fn settings_workspace_subtitle(self) -> &'static str {
        self.pick(
            "Manage panel layout, remote revalidation, and local SWR disk cache",
            "管理三栏面板布局、远程数据刷新与本地离线缓存",
        )
    }

    pub fn settings_reset_layout_title(self) -> &'static str {
        self.pick("Panel layout", "面板布局")
    }

    pub fn settings_reset_layout_desc(self) -> &'static str {
        self.pick(
            "Restore the default 3-panel split (Grid, Details, Formulas)",
            "恢复默认的表格、详情与公式三栏布局",
        )
    }

    pub fn settings_refresh_title(self) -> &'static str {
        self.pick("Remote data", "远程数据同步")
    }

    pub fn settings_refresh_desc(self) -> &'static str {
        self.pick(
            "Force reload table list and active table snapshot from PostgreSQL",
            "从 PostgreSQL 强制重新拉取数据表列表与当前表快照",
        )
    }

    pub fn settings_clear_cache_title(self) -> &'static str {
        self.pick("Local disk cache", "本地磁盘缓存")
    }

    pub fn settings_clear_cache_desc(self, cached_count: usize) -> String {
        match self {
            Self::En => format!(
                "Clear cached snapshots for this workspace ({cached_count} tables currently cached)"
            ),
            Self::ZhCn => format!("清除当前工作区的本地缓存快照（当前已缓存 {cached_count} 张表）"),
        }
    }

    pub fn settings_cache_cleared_disk(self) -> &'static str {
        self.pick(
            "Cleared local disk cache for current workspace.",
            "已清除当前工作区的本地磁盘缓存。",
        )
    }

    pub fn settings_cache_cleared_mem(self) -> &'static str {
        self.pick("Cleared in-memory table cache.", "已清除内存中的数据表缓存。")
    }

    pub fn settings_cache_clear_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Failed to clear disk cache: {err}"),
            Self::ZhCn => format!("清除本地磁盘缓存失败：{err}"),
        }
    }

    pub fn settings_refresh_triggered(self) -> &'static str {
        self.pick("Refreshing table data…", "正在刷新数据表…")
    }

    pub fn settings_refresh_done(self) -> &'static str {
        self.pick("Table data refreshed.", "数据表已刷新。")
    }

    pub fn settings_refresh_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Refresh failed: {err}"),
            Self::ZhCn => format!("刷新失败：{err}"),
        }
    }

    pub fn settings_seed_samples_verified(self) -> &'static str {
        self.pick(
            "Sample tables verified and formulas ready.",
            "示例数据表已就绪，公式已校验。",
        )
    }

    pub fn settings_seed_samples_created(self, created: &str) -> String {
        match self {
            Self::En => format!("Seeded sample tables: {created}"),
            Self::ZhCn => format!("已写入示例表：{created}"),
        }
    }

    pub fn settings_seed_10k_loaded(self) -> &'static str {
        self.pick(
            "Loaded existing 10k stress table (`inventory_bench_10k`).",
            "已加载现有的 10,000 行压测表（inventory_bench_10k）。",
        )
    }

    pub fn settings_seed_10k_created(self, rows: usize) -> String {
        let count = format_usize(rows);
        match self {
            Self::En => format!("Seeded and loaded {count} rows into `inventory_bench_10k`."),
            Self::ZhCn => format!("已生成并加载 {count} 行数据到 inventory_bench_10k。"),
        }
    }

    pub fn settings_seed_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Seed failed: {err}"),
            Self::ZhCn => format!("写入失败：{err}"),
        }
    }

    pub fn settings_developer_subtitle(self) -> &'static str {
        self.pick(
            "Seed test datasets into the connected PostgreSQL database",
            "向当前连接的 PostgreSQL 数据库写入示例或压测数据表",
        )
    }

    pub fn settings_dev_requires_pg(self) -> &'static str {
        self.pick(
            "Connect to a PostgreSQL database first to enable database seeding tools.",
            "请先连接 PostgreSQL 数据库后再使用开发者数据写入工具。",
        )
    }

    pub fn settings_go_to_database(self) -> &'static str {
        self.pick("Go to Database", "前往数据库连接")
    }

    pub fn settings_seed_samples_desc(self) -> &'static str {
        self.pick(
            "Create sample Todos, Inventory, and Suppliers tables if missing",
            "写入待办事项、仓储与供应商示例数据表",
        )
    }

    pub fn settings_seed_10k_desc(self) -> &'static str {
        self.pick(
            "Generate a 10,000-row hierarchical stress table to test scrolling and formulas",
            "生成 10,000 行树形压测表，用于验证虚拟滚动与公式性能",
        )
    }

    // --- Settings -> MCP ---

    pub fn settings_nav_mcp(self) -> &'static str {
        self.pick("MCP & AI", "MCP 与 AI")
    }

    pub fn settings_mcp_subtitle(self) -> &'static str {
        self.pick(
            "Connect Delta, Claude Code, or Cursor to this Teabloom workspace via MCP",
            "通过 MCP 将 Delta、Claude Code 或 Cursor 接入当前 Teabloom 工作区",
        )
    }

    pub fn settings_mcp_binary_heading(self) -> &'static str {
        self.pick("MCP Server Binary", "MCP 服务程序")
    }

    pub fn settings_mcp_checking(self) -> &'static str {
        self.pick("Checking `teabloom-mcp` binary...", "正在检测 `teabloom-mcp` 可执行文件…")
    }

    pub fn settings_mcp_found(self, version: &str) -> String {
        match self {
            Self::En => format!("Ready · {version}"),
            Self::ZhCn => format!("已就绪 · {version}"),
        }
    }

    pub fn settings_mcp_not_found(self) -> &'static str {
        self.pick(
            "`teabloom-mcp` not found alongside app or in PATH",
            "未在应用同级目录或 PATH 中找到 `teabloom-mcp`",
        )
    }

    pub fn settings_mcp_build_hint(self) -> &'static str {
        self.pick(
            "Build it with `cargo build --release -p teabloom-mcp` or use the bundled Teabloom.app.",
            "请运行 `cargo build --release -p teabloom-mcp` 编译，或使用打包后的 Teabloom.app。",
        )
    }

    pub fn settings_mcp_recheck(self) -> &'static str {
        self.pick("Re-check", "重新检测")
    }

    pub fn settings_mcp_client_heading(self) -> &'static str {
        self.pick("Client Configuration Snippet", "客户端配置片段")
    }

    pub fn settings_mcp_transport_stdio(self) -> &'static str {
        self.pick("stdio (Recommended)", "stdio（推荐）")
    }

    pub fn settings_mcp_transport_http(self) -> &'static str {
        self.pick("Streamable HTTP", "Streamable HTTP")
    }

    pub fn settings_mcp_copy(self) -> &'static str {
        self.pick("Copy Snippet", "复制配置")
    }

    pub fn settings_mcp_copied(self) -> &'static str {
        self.pick("Copied configuration snippet to clipboard.", "已将配置片段复制到剪贴板。")
    }

    pub fn settings_mcp_security_note(self) -> &'static str {
        self.pick(
            "No database passwords or tokens are embedded. In stdio mode, `teabloom-mcp` automatically loads `~/.config/teabloom/config.toml`.",
            "配置片段不包含任何数据库密码或密钥。stdio 模式下 `teabloom-mcp` 会自动读取 `~/.config/teabloom/config.toml`。",
        )
    }

    pub fn settings_mcp_http_cmd_label(self) -> &'static str {
        self.pick("Start HTTP server locally:", "本地启动 HTTP 服务命令：")
    }

    pub fn settings_mcp_cli_hint_label(self) -> &'static str {
        self.pick("Or add via Claude Code CLI:", "或通过 Claude Code CLI 一键添加：")
    }

    pub fn settings_mcp_copy_cmd(self) -> &'static str {
        self.pick("Copy Command", "复制命令")
    }

    // --- DetailCard -> Row History & Rollback ---

    pub fn detail_tab_fields(self) -> &'static str {
        self.pick("Fields", "字段")
    }

    pub fn detail_tab_history(self) -> &'static str {
        self.pick("History", "变更历史")
    }

    pub fn history_loading(self) -> &'static str {
        self.pick("Loading change history...", "正在加载变更历史…")
    }

    pub fn history_requires_pg(self) -> &'static str {
        self.pick(
            "Row change history is recorded in PostgreSQL and is unavailable in Demo mode.",
            "行级变更历史由 PostgreSQL 触发器记录，演示模式下不可用。",
        )
    }

    pub fn history_empty(self) -> &'static str {
        self.pick("No recorded changes for this row yet.", "该行暂无变更记录。")
    }

    pub fn history_rollback_btn(self) -> &'static str {
        self.pick("Restore before this", "回滚到此变更前")
    }

    pub fn history_rollback_running(self) -> &'static str {
        self.pick("Restoring...", "正在回滚…")
    }

    pub fn history_more_fields(self, count: usize) -> String {
        match self {
            Self::En => format!("+{count} more"),
            Self::ZhCn => format!("另有 {count} 个字段"),
        }
    }

    pub fn history_actor_label(self, source: teabloom_core::ActorSource) -> &'static str {
        match source {
            teabloom_core::ActorSource::Desktop => self.pick("Desktop", "桌面端"),
            teabloom_core::ActorSource::Mcp => "MCP",
            teabloom_core::ActorSource::Rollback => self.pick("Rollback", "回滚"),
            teabloom_core::ActorSource::External => self.pick("External SQL", "外部 SQL"),
        }
    }

    pub fn history_op_label(self, op: &str) -> &'static str {
        match op {
            "insert" => self.pick("Created", "新增"),
            "update" => self.pick("Updated", "更新"),
            "delete" => self.pick("Deleted", "删除"),
            "rollback" => self.pick("Rolled back", "已回滚"),
            "trigger_warning" => self.pick("Trigger warning", "触发公式告警"),
            _ => self.pick("Changed", "变更"),
        }
    }

    pub fn history_rollback_success(
        self,
        row_id: i64,
        skipped_count: usize,
        parent_reset: bool,
    ) -> String {
        match self {
            Self::En => {
                let mut msg = format!("Rolled back row #{row_id}.");
                if skipped_count > 0 {
                    msg.push_str(&format!(" Skipped {skipped_count} removed column(s)."));
                }
                if parent_reset {
                    msg.push_str(" Former parent no longer exists; moved to top level.");
                }
                msg
            }
            Self::ZhCn => {
                let mut msg = format!("已回滚行 #{row_id}。");
                if skipped_count > 0 {
                    msg.push_str(&format!("已跳过 {skipped_count} 个已删除列。"));
                }
                if parent_reset {
                    msg.push_str("原父节点已不存在，已自动移至顶层。");
                }
                msg
            }
        }
    }

    pub fn history_rollback_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Rollback failed: {err}"),
            Self::ZhCn => format!("回滚失败：{err}"),
        }
    }

    // --- Status bar ---

    pub fn status_ready(self) -> &'static str {
        self.pick("Ready", "就绪")
    }

    pub fn status_select_cell(self) -> &'static str {
        self.pick("Select a cell to edit", "选择单元格开始编辑")
    }

    pub fn status_row_selected(self, row_id: i64) -> String {
        match self {
            Self::En => format!("Row #{row_id}"),
            Self::ZhCn => format!("行 #{row_id}"),
        }
    }

    pub fn status_cell_info(
        self,
        row_num: usize,
        col_name: &str,
        row_id: i64,
        ver: i64,
        depth: u16,
    ) -> String {
        match self {
            Self::En => format!("R{row_num} · {col_name} · #{row_id} v{ver} · L{depth}"),
            Self::ZhCn => format!("第 {row_num} 行 · {col_name} · #{row_id} v{ver} · {depth} 级"),
        }
    }

    pub fn status_pg_connected(self, live: bool, cached_count: usize) -> String {
        let sync = if live {
            self.pick("Live", "实时同步")
        } else {
            self.pick("Polling", "未订阅实时")
        };
        match self {
            Self::En => format!("PostgreSQL · {sync} · {cached_count} cached"),
            Self::ZhCn => format!("PostgreSQL · {sync} · 已缓存 {cached_count} 张表"),
        }
    }

    pub fn status_pg_revalidating(self) -> &'static str {
        self.pick("PostgreSQL · Syncing cache…", "PostgreSQL · 正在同步缓存…")
    }

    pub fn status_pg_offline(self) -> &'static str {
        self.pick("Offline cache · Read-only", "离线缓存 · 只读")
    }

    pub fn status_demo_hint(self) -> &'static str {
        self.pick(
            "Demo mode · Configure PostgreSQL in Settings",
            "演示模式 · 可在设置中连接 PostgreSQL",
        )
    }

    pub fn status_toggle_left_sidebar(self) -> &'static str {
        self.pick("Toggle left sidebar", "切换左侧边栏")
    }

    pub fn status_toggle_detail_panel(self) -> &'static str {
        self.pick("Toggle Row Detail panel", "切换行详情面板")
    }

    pub fn status_toggle_summary_panel(self) -> &'static str {
        self.pick("Toggle Summary panel", "切换公式与统计面板")
    }

    pub fn status_toggle_right_dock(self) -> &'static str {
        self.pick("Toggle right dock", "切换右侧栏")
    }

    // --- Sheet placeholders ---

    pub fn ph_table_name(self) -> &'static str {
        self.pick("e.g. Tasks", "例如：待办事项")
    }

    pub fn ph_table_id(self) -> &'static str {
        self.pick("auto_generated", "自动生成")
    }

    pub fn ph_col_title(self) -> &'static str {
        self.pick("Column name", "列名")
    }

    pub fn ph_col_id(self) -> &'static str {
        self.pick("column_id", "列标识")
    }

    pub fn ph_choices(self) -> &'static str {
        self.pick("Todo, In Progress, Done", "待办, 进行中, 已完成")
    }

    pub fn ph_view_name(self) -> &'static str {
        self.pick("e.g. Flat list", "例如：平铺列表")
    }

    // --- Loading phases ---

    pub fn phase_connecting(self) -> &'static str {
        self.pick("Connecting…", "连接中…")
    }

    pub fn phase_syncing(self) -> &'static str {
        self.pick("Syncing…", "同步中…")
    }

    pub fn phase_loading_table(self, name: &str) -> String {
        match self {
            Self::En => format!("Loading {name}…"),
            Self::ZhCn => format!("加载 {name}…"),
        }
    }

    pub fn phase_refreshing_table(self, name: &str) -> String {
        match self {
            Self::En => format!("Refreshing {name}…"),
            Self::ZhCn => format!("刷新 {name}…"),
        }
    }

    pub fn phase_seeding(self) -> &'static str {
        self.pick("Seeding…", "写入中…")
    }

    pub fn connecting_placeholder_title(self) -> &'static str {
        self.pick("Connecting to PostgreSQL", "正在连接 PostgreSQL")
    }

    pub fn connecting_server_placeholder_title(self) -> &'static str {
        self.pick("Connecting to server…", "正在连接服务…")
    }

    pub fn empty_tables_title(self) -> &'static str {
        self.pick("No tables yet", "暂无数据表")
    }

    pub fn empty_tables_desc(self) -> &'static str {
        self.pick(
            "Connected to your workspace. Create your first table or start from a template.",
            "已连接到工作区，新建首张数据表或从模板快速开始。",
        )
    }

    pub fn empty_tables_btn_new(self) -> &'static str {
        self.pick("New Table", "新建数据表")
    }

    pub fn empty_tables_btn_templates(self) -> &'static str {
        self.pick("Browse Templates", "从模板创建")
    }

    pub fn banner_table_created(self, name: &str) -> String {
        match self {
            Self::En => format!("Created table `{name}`."),
            Self::ZhCn => format!("已创建数据表 `{name}`。"),
        }
    }

    pub fn banner_table_deleted(self, name: &str) -> String {
        match self {
            Self::En => format!("Deleted table `{name}`."),
            Self::ZhCn => format!("已删除数据表 `{name}`。"),
        }
    }

    // --- System & connection banners ---

    pub fn banner_demo_mode(self, err: &str) -> String {
        match self {
            Self::En => format!("Demo mode (in-memory, QuickJS formulas active). {err}"),
            Self::ZhCn => format!("演示模式（内存数据，QuickJS 公式已启用）。{err}"),
        }
    }

    pub fn banner_offline_read_only_edit(self) -> &'static str {
        self.pick(
            "Offline read-only mode (cached data). Click Retry to edit.",
            "当前为离线缓存只读模式，点击“重试”恢复连接后再编辑。",
        )
    }

    pub fn banner_syncing_read_only_edit(self) -> &'static str {
        self.pick(
            "Connecting to PostgreSQL — cached data is read-only until live sync completes.",
            "正在连接 PostgreSQL — 实时同步完成前缓存数据为只读。",
        )
    }

    pub fn banner_layout_restored(self) -> &'static str {
        self.pick("Restored default layout.", "已恢复默认面板布局。")
    }

    pub fn banner_pg_unreachable_cached(self, err: &str) -> String {
        match self {
            Self::En => format!("PostgreSQL unreachable ({err}). Showing cached data in read-only mode."),
            Self::ZhCn => format!("无法连接 PostgreSQL（{err}），当前以只读模式展示本地缓存。"),
        }
    }

    pub fn banner_pg_failed_demo(self, err: &str) -> String {
        match self {
            Self::En => format!("PostgreSQL connection failed ({err}). Running in local Demo mode."),
            Self::ZhCn => format!("PostgreSQL 连接失败（{err}），已切换至本地演示模式。"),
        }
    }

    pub fn banner_pg_worker_stopped_cached(self) -> &'static str {
        self.pick(
            "Background PostgreSQL worker stopped. Showing cached data in read-only mode.",
            "后台 PostgreSQL 连接任务已停止，当前以只读模式展示本地缓存。",
        )
    }

    pub fn banner_pg_worker_stopped_demo(self) -> &'static str {
        self.pick(
            "Background PostgreSQL worker stopped unexpectedly. Running in local Demo mode.",
            "后台 PostgreSQL 连接任务意外停止，已切换至本地演示模式。",
        )
    }

    pub fn phase_loading_short(self) -> &'static str {
        self.pick("Loading…", "加载中…")
    }

    pub fn phase_refreshing_short(self) -> &'static str {
        self.pick("Refreshing…", "刷新中…")
    }

    // --- Multi-select, batch operations, context menu & shortcuts ---

    pub fn menu_select_all(self) -> &'static str {
        self.pick("Select All Rows", "全选可见行")
    }

    pub fn multi_selected_count(self, n: usize) -> String {
        match self {
            Self::En => format!("{n} selected"),
            Self::ZhCn => format!("已选 {n} 行"),
        }
    }

    pub fn btn_select_all_visible(self, n: usize) -> String {
        match self {
            Self::En => format!("Select All ({n})"),
            Self::ZhCn => format!("全选 ({n})"),
        }
    }

    pub fn btn_clear_selection(self) -> &'static str {
        self.pick("Clear", "取消选择")
    }

    pub fn btn_copy(self) -> &'static str {
        self.pick("Copy", "复制")
    }

    pub fn btn_duplicate(self) -> &'static str {
        self.pick("Duplicate", "复制行")
    }

    pub fn batch_edit_label(self) -> &'static str {
        self.pick("Batch Edit", "批量修改")
    }

    pub fn batch_edit_column_label(self) -> &'static str {
        self.pick("Field:", "字段：")
    }

    pub fn batch_edit_value_label(self) -> &'static str {
        self.pick("Value:", "新值：")
    }

    pub fn batch_edit_clear_value(self) -> &'static str {
        self.pick("Clear (NULL)", "置空 (NULL)")
    }

    pub fn batch_edit_will_clear(self) -> &'static str {
        self.pick("Will clear field to NULL", "将清空该字段为 NULL")
    }

    pub fn batch_edit_apply(self, n: usize) -> String {
        match self {
            Self::En => format!("Apply to {n} rows"),
            Self::ZhCn => format!("应用到 {n} 行"),
        }
    }

    pub fn status_multi_selected(self, n: usize) -> String {
        match self {
            Self::En => format!("{n} rows selected · Esc to clear · ⌘C copy · ⌘D duplicate · ⌘⌫ delete"),
            Self::ZhCn => format!("已选中 {n} 行 · Esc 取消 · ⌘C 复制 · ⌘D 复制行 · ⌘⌫ 删除"),
        }
    }

    pub fn banner_copied_cell(self) -> &'static str {
        self.pick("Copied cell to clipboard.", "已复制单元格内容。")
    }

    pub fn banner_copied_rows(self, n: usize) -> String {
        match self {
            Self::En => {
                if n == 1 {
                    "Copied 1 row to clipboard (TSV).".to_string()
                } else {
                    format!("Copied {n} rows to clipboard (TSV).")
                }
            }
            Self::ZhCn => format!("已复制 {n} 行到剪贴板（TSV）。"),
        }
    }

    pub fn banner_batch_updated(self, n: usize) -> String {
        match self {
            Self::En => format!("Updated {n} row(s)."),
            Self::ZhCn => format!("已批量更新 {n} 行。"),
        }
    }

    pub fn banner_batch_deleted(self, n: usize) -> String {
        match self {
            Self::En => format!("Deleted {n} row(s)."),
            Self::ZhCn => format!("已批量删除 {n} 行。"),
        }
    }

    pub fn banner_duplicated_rows(self, n: usize) -> String {
        match self {
            Self::En => format!("Duplicated {n} row(s)."),
            Self::ZhCn => format!("已复制生成 {n} 行。"),
        }
    }

    pub fn banner_batch_delete_has_children(self, selected: usize, children: usize) -> String {
        match self {
            Self::En => format!(
                "{selected} selected row(s) have {children} unselected child row(s). Choose how to delete:"
            ),
            Self::ZhCn => format!(
                "选中的 {selected} 行下有 {children} 行未选中的子项，请选择删除方式："
            ),
        }
    }

    pub fn ctx_copy_row(self) -> &'static str {
        self.pick("Copy Row (TSV)", "复制该行 (TSV)")
    }

    pub fn ctx_copy_rows(self, n: usize) -> String {
        match self {
            Self::En => format!("Copy {n} Rows (TSV)"),
            Self::ZhCn => format!("复制 {n} 行 (TSV)"),
        }
    }

    pub fn ctx_duplicate_row(self) -> &'static str {
        self.pick("Duplicate Row", "复制该行")
    }

    pub fn ctx_duplicate_rows(self, n: usize) -> String {
        match self {
            Self::En => format!("Duplicate {n} Rows"),
            Self::ZhCn => format!("复制生成 {n} 行"),
        }
    }

    pub fn ctx_indent(self) -> &'static str {
        self.pick("Indent", "缩进为子项")
    }

    pub fn ctx_outdent(self) -> &'static str {
        self.pick("Outdent", "提升层级")
    }

    pub fn ctx_delete_row(self) -> &'static str {
        self.pick("Delete Row", "删除该行")
    }

    pub fn ctx_delete_rows(self, n: usize) -> String {
        match self {
            Self::En => format!("Delete {n} Rows"),
            Self::ZhCn => format!("删除选中的 {n} 行"),
        }
    }

    pub fn shortcut_select_rows_click(self) -> &'static str {
        self.pick("Multi-select / range select rows", "多选 / 连续范围选择行")
    }

    pub fn shortcut_select_range_keys(self) -> &'static str {
        self.pick("Extend row selection up / down", "向上 / 向下扩展行选择")
    }

    pub fn shortcut_toggle_row_select(self) -> &'static str {
        self.pick("Toggle current row selection", "切换当前行选中状态")
    }

    pub fn shortcut_select_all(self) -> &'static str {
        self.pick("Select all visible rows", "全选当前可见行")
    }

    pub fn shortcut_clear_selection(self) -> &'static str {
        self.pick("Cancel edit / clear selection", "取消编辑 / 清除多选")
    }

    pub fn shortcut_copy_selection(self) -> &'static str {
        self.pick("Copy cell or selected rows (TSV)", "复制单元格或选中行 (TSV)")
    }

    pub fn shortcut_paste_selection(self) -> &'static str {
        self.pick(
            "Paste TSV / Excel data into grid",
            "粘贴 TSV / Excel 数据进表格",
        )
    }

    pub fn btn_paste(self) -> &'static str {
        self.pick("Paste", "粘贴")
    }

    pub fn ctx_paste(self) -> &'static str {
        self.pick("Paste", "粘贴")
    }

    pub fn ctx_paste_as_new_rows(self) -> &'static str {
        self.pick("Paste as New Rows", "粘贴为新行")
    }

    pub fn banner_paste_empty(self) -> &'static str {
        self.pick("Clipboard is empty.", "剪贴板为空。")
    }

    pub fn banner_paste_too_large(self) -> &'static str {
        self.pick(
            "Clipboard exceeds 10 MiB limit. Use Import CSV / JSON or MCP for large datasets.",
            "剪贴板内容超过 10 MiB 上限，大批量数据请改用「导入 CSV / JSON」或 MCP。",
        )
    }

    pub fn banner_paste_too_many_rows(self, max_rows: usize) -> String {
        match self {
            Self::En => format!(
                "Clipboard exceeds {max_rows} rows limit. Use Import CSV / JSON or MCP for larger batches."
            ),
            Self::ZhCn => format!(
                "剪贴板行数超过 {max_rows} 行上限，请改用「导入 CSV / JSON」或 MCP。"
            ),
        }
    }

    pub fn banner_paste_too_many_cells(self, max_cells: usize) -> String {
        match self {
            Self::En => format!(
                "Clipboard exceeds {max_cells} target cells limit. Use Import CSV / JSON or MCP."
            ),
            Self::ZhCn => format!(
                "剪贴板目标单元格总数超过 {max_cells} 格上限，请改用「导入 CSV / JSON」或 MCP。"
            ),
        }
    }

    pub fn banner_paste_all_readonly(self) -> &'static str {
        self.pick(
            "Paste blocked: all target columns are read-only formula columns.",
            "粘贴已拦截：目标区域全部为只读公式列。",
        )
    }

    pub fn banner_paste_syntax_error(self, line: usize, detail: &str) -> String {
        match self {
            Self::En => format!("TSV paste syntax error at line {line}: {detail}"),
            Self::ZhCn => format!("TSV 粘贴语法错误（第 {line} 行）：{detail}"),
        }
    }

    pub fn banner_paste_validation_failed(self, total: usize, preview: &str) -> String {
        match self {
            Self::En => format!("Paste blocked ({total} validation error(s)): {preview}"),
            Self::ZhCn => format!("粘贴校验失败（共 {total} 处错误，已全量拦截）：{preview}"),
        }
    }

    pub fn banner_paste_pending_writes(self) -> &'static str {
        self.pick(
            "Some target cells are still saving. Please retry paste in a moment.",
            "目标行存在正在保存的单元格，请稍后重试粘贴。",
        )
    }

    pub fn banner_paste_version_conflict(self) -> &'static str {
        self.pick(
            "Paste rolled back due to concurrent row update. Table refreshed.",
            "检测到并发修改冲突，本次粘贴已全量回滚并刷新数据表。",
        )
    }

    pub fn banner_paste_failed(self, detail: &str) -> String {
        match self {
            Self::En => format!("Paste failed: {detail}"),
            Self::ZhCn => format!("粘贴失败：{detail}"),
        }
    }

    pub fn banner_pasted_summary(
        self,
        updated: usize,
        inserted: usize,
        skipped_header: bool,
        skipped_formula_cells: usize,
        ignored_overflow_columns: usize,
    ) -> String {
        let mut parts: Vec<String> = Vec::new();
        match self {
            Self::En => {
                if updated > 0 && inserted > 0 {
                    parts.push(format!("Pasted: updated {updated} row(s), appended {inserted} row(s)"));
                } else if updated > 0 {
                    parts.push(format!("Pasted: updated {updated} row(s)"));
                } else {
                    parts.push(format!("Pasted: appended {inserted} row(s)"));
                }
                if skipped_header {
                    parts.push("header row skipped".to_string());
                }
                if skipped_formula_cells > 0 {
                    parts.push(format!(
                        "{skipped_formula_cells} read-only formula cell(s) skipped"
                    ));
                }
                if ignored_overflow_columns > 0 {
                    parts.push(format!(
                        "ignored {ignored_overflow_columns} overflow column(s) on the right"
                    ));
                }
                parts.join(" · ")
            }
            Self::ZhCn => {
                if updated > 0 && inserted > 0 {
                    parts.push(format!("已粘贴：更新 {updated} 行、追加 {inserted} 行"));
                } else if updated > 0 {
                    parts.push(format!("已粘贴：更新 {updated} 行"));
                } else {
                    parts.push(format!("已粘贴：追加 {inserted} 行"));
                }
                if skipped_header {
                    parts.push("已自动跳过首行表头".to_string());
                }
                if skipped_formula_cells > 0 {
                    parts.push(format!("已跳过 {skipped_formula_cells} 个只读公式格"));
                }
                if ignored_overflow_columns > 0 {
                    parts.push(format!("已忽略右侧超出范围的 {ignored_overflow_columns} 列"));
                }
                parts.join(" · ")
            }
        }
    }

    pub fn shortcut_duplicate_rows(self) -> &'static str {
        self.pick("Duplicate selected row(s)", "复制当前或选中行")
    }

    pub fn shortcut_focus_filter(self) -> &'static str {
        self.pick("Focus search / filter box", "聚焦搜索筛选框")
    }

    pub fn shortcut_refresh_table(self) -> &'static str {
        self.pick("Refresh current table", "刷新当前数据表")
    }

    pub fn shortcut_expand_collapse_all(self) -> &'static str {
        self.pick("Expand / collapse all tree nodes", "展开 / 折叠全部树节点")
    }

    // --- Searchable Select, Option/Conditional Styles, Defaults, Quick-Add Row & Row Numbers ---

    pub fn menu_row_numbers(self) -> &'static str {
        self.pick("Row Numbers (#)", "显示行号 (#)")
    }

    pub fn menu_freeze_first_column(self) -> &'static str {
        self.pick("Freeze First Column", "冻结首列")
    }

    pub fn ph_default_value(self) -> &'static str {
        self.pick("Default value (optional)", "默认值（可选）")
    }

    pub fn field_default_value(self) -> &'static str {
        self.pick("Default value", "默认值")
    }

    pub fn default_mode_fixed(self) -> &'static str {
        self.pick("Fixed", "固定值")
    }

    pub fn default_mode_formula(self) -> &'static str {
        self.pick("Formula", "公式")
    }

    pub fn ph_default_formula(self, col_type: teabloom_core::ColType) -> &'static str {
        match col_type {
            teabloom_core::ColType::Date => {
                self.pick(
                    "e.g. today() or addDays(today(), 7)",
                    "例如 today() 或 addDays(today(), 7)",
                )
            }
            teabloom_core::ColType::Number | teabloom_core::ColType::Integer => {
                self.pick("e.g. year() or 100", "例如 year() 或 100")
            }
            teabloom_core::ColType::Boolean => {
                self.pick("e.g. weekday() <= 5", "例如 weekday() <= 5")
            }
            teabloom_core::ColType::SingleSelect => {
                self.pick("e.g. weekday() >= 6 ? 'Rest' : 'Todo'", "例如 weekday() >= 6 ? '休息' : '待办'")
            }
            teabloom_core::ColType::MultiSelect => {
                self.pick("e.g. ['TagA', 'TagB']", "例如 ['标签A', '标签B']")
            }
            teabloom_core::ColType::Url => {
                self.pick(
                    "e.g. 'https://example.com/' + formatDate(today())",
                    "例如 'https://example.com/' + formatDate(today())",
                )
            }
            _ => self.pick(
                "e.g. 'Task-' + formatDate(today(), 'YYYYMMDD')",
                "例如 '任务-' + formatDate(today(), 'YYYYMMDD')",
            ),
        }
    }

    pub fn preset_date_today(self) -> &'static str {
        self.pick("Today", "今天")
    }

    pub fn preset_date_tomorrow(self) -> &'static str {
        self.pick("Tomorrow", "明天")
    }

    pub fn preset_date_plus_7d(self) -> &'static str {
        self.pick("+7 Days", "7天后")
    }

    pub fn preset_date_start_of_month(self) -> &'static str {
        self.pick("Start of Month", "本月初")
    }

    pub fn default_formula_preview(self, value: &str) -> String {
        match self {
            Self::En => format!("Preview: {value}"),
            Self::ZhCn => format!("预览：{value}"),
        }
    }

    pub fn field_trigger_formula(self) -> &'static str {
        self.pick("Trigger formula", "触发公式")
    }

    pub fn trigger_watch_columns_label(self) -> &'static str {
        self.pick("Watch columns", "监听列")
    }

    pub fn trigger_on_create_label(self) -> &'static str {
        self.pick("Also trigger on new rows", "新建行时也触发")
    }

    pub fn ph_trigger_formula(self) -> &'static str {
        self.pick(
            "e.g. row.status === 'Done' ? (value ?? today()) : value",
            "例如 row.status === 'Done' ? (value ?? today()) : value",
        )
    }

    pub fn preset_trigger_done_keep(self) -> &'static str {
        self.pick("Done → today (keep)", "完成填今天（保留原值）")
    }

    pub fn preset_trigger_done_clear(self) -> &'static str {
        self.pick("Done → today / clear", "完成填今天 / 否则清空")
    }

    pub fn trigger_formula_preview(self, value: &str) -> String {
        match self {
            Self::En => format!("Preview: {value}"),
            Self::ZhCn => format!("试算：{value}"),
        }
    }

    pub fn trigger_preview_sample_row(self, row_num: usize, pairs: &str) -> String {
        match self {
            Self::En => {
                if pairs.is_empty() {
                    format!("Based on sample row #{row_num}")
                } else {
                    format!("Based on sample row #{row_num}: {pairs}")
                }
            }
            Self::ZhCn => {
                if pairs.is_empty() {
                    format!("基于样本行 #{row_num}")
                } else {
                    format!("基于样本行 #{row_num}：{pairs}")
                }
            }
        }
    }

    pub fn trigger_preview_sample_empty(self) -> &'static str {
        self.pick(
            "Based on empty sample row (no rows yet)",
            "基于空样本行（表暂无数据）",
        )
    }

    pub fn trigger_preview_keep_empty(self) -> &'static str {
        self.pick("Keep existing (empty)", "保留原值（空）")
    }

    pub fn trigger_preview_keep_value(self, value: &str) -> String {
        match self {
            Self::En => format!("Keep existing ({value})"),
            Self::ZhCn => format!("保留原值（{value}）"),
        }
    }

    pub fn trigger_preview_clear(self) -> &'static str {
        self.pick("null (clear)", "null（清空）")
    }

    pub fn trigger_help_toggle(self, open: bool) -> &'static str {
        if open {
            self.pick("Functions ▴", "函数速查 ▴")
        } else {
            self.pick("Functions ▾", "函数速查 ▾")
        }
    }

    pub fn trigger_help_context(self) -> &'static str {
        self.pick(
            "Vars: row.<col> (new), old.<col> (prev), value (self) · undefined = keep, null = clear",
            "变量：row.<列>（改后）、old.<列>（改前）、value（本列旧值）· undefined 保留原值，null 清空",
        )
    }

    pub fn trigger_help_category(self, category: teabloom_core::FormulaHelperCategory) -> &'static str {
        match category {
            teabloom_core::FormulaHelperCategory::Date => self.pick("Date", "日期"),
            teabloom_core::FormulaHelperCategory::Text => self.pick("Text", "文本"),
            teabloom_core::FormulaHelperCategory::Math => self.pick("Math", "数值"),
        }
    }

    pub fn trigger_unknown_col_suggest(self, root: &str, wrong: &str, right: &str) -> String {
        match self {
            Self::En => format!("Unknown `{root}.{wrong}` — did you mean `{root}.{right}`?"),
            Self::ZhCn => format!("未找到列 `{root}.{wrong}`，是否应为 `{root}.{right}`？"),
        }
    }

    pub fn trigger_unknown_col_hint(self, root: &str, wrong: &str) -> String {
        match self {
            Self::En => format!("Unknown column `{root}.{wrong}` (evaluates to undefined)"),
            Self::ZhCn => format!("未找到物理列 `{root}.{wrong}`（将返回 undefined）"),
        }
    }

    pub fn trigger_fix_btn(self) -> &'static str {
        self.pick("Fix", "修正")
    }

    pub fn preset_trigger_choice_today_keep(self, col_display: &str, choice: &str) -> String {
        match self {
            Self::En => format!("{col_display} = {choice} → today (keep)"),
            Self::ZhCn => format!("{col_display}为「{choice}」填今天（保留）"),
        }
    }

    pub fn preset_trigger_choice_today_clear(self, col_display: &str, choice: &str) -> String {
        match self {
            Self::En => format!("{col_display} = {choice} → today / clear"),
            Self::ZhCn => format!("{col_display}为「{choice}」填今天 / 清空"),
        }
    }

    pub fn preset_trigger_flag_today_keep(self, col_display: &str) -> String {
        match self {
            Self::En => format!("{col_display} → today (keep)"),
            Self::ZhCn => format!("{col_display}勾选填今天（保留）"),
        }
    }

    pub fn preset_trigger_flag_today_clear(self, col_display: &str) -> String {
        match self {
            Self::En => format!("{col_display} → today / clear"),
            Self::ZhCn => format!("{col_display}勾选填今天 / 清空"),
        }
    }

    pub fn preset_trigger_date_plus_7d(self, col_display: &str) -> String {
        match self {
            Self::En => format!("{col_display} + 7d"),
            Self::ZhCn => format!("{col_display} + 7天"),
        }
    }

    pub fn preset_trigger_choice_bool(self, col_display: &str, choice: &str) -> String {
        match self {
            Self::En => format!("{col_display} = {choice} → true"),
            Self::ZhCn => format!("{col_display}为「{choice}」则勾选"),
        }
    }

    pub fn preset_trigger_date_filled_bool(self, col_display: &str) -> String {
        match self {
            Self::En => format!("{col_display} filled → true"),
            Self::ZhCn => format!("{col_display}非空则勾选"),
        }
    }

    pub fn preset_trigger_days_between(self, start_display: &str, end_display: &str) -> String {
        match self {
            Self::En => format!("Days({start_display} → {end_display})"),
            Self::ZhCn => format!("间隔天数({start_display}→{end_display})"),
        }
    }

    pub fn preset_trigger_choice_score(self, col_display: &str, choice: &str) -> String {
        match self {
            Self::En => format!("{col_display} = {choice} → 100"),
            Self::ZhCn => format!("{col_display}为「{choice}」设 100"),
        }
    }

    pub fn preset_trigger_trim_text(self, col_display: &str) -> String {
        match self {
            Self::En => format!("Trim {col_display}"),
            Self::ZhCn => format!("清洗 {col_display} 空格"),
        }
    }

    pub fn preset_trigger_status_log(self, col_display: &str) -> String {
        match self {
            Self::En => format!("{col_display} + today()"),
            Self::ZhCn => format!("{col_display} 变更记日期"),
        }
    }

    pub fn preset_trigger_flag_select(
        self,
        col_display: &str,
        choice: &str,
    ) -> String {
        match self {
            Self::En => format!("{col_display} → {choice}"),
            Self::ZhCn => format!("{col_display}勾选设为「{choice}」"),
        }
    }

    pub fn preset_trigger_date_select(
        self,
        col_display: &str,
        choice: &str,
    ) -> String {
        match self {
            Self::En => format!("{col_display} filled → {choice}"),
            Self::ZhCn => format!("{col_display}非空设为「{choice}」"),
        }
    }

    pub fn trigger_no_watchable_cols(self) -> &'static str {
        self.pick("No other physical columns", "无其他可监听物理列")
    }

    pub fn ph_search_or_create_option(self) -> &'static str {
        self.pick("Search or create option…", "搜索或输入新选项…")
    }

    pub fn select_no_options_hint(self) -> &'static str {
        self.pick("Type to create a new option", "输入文字直接创建新选项")
    }

    pub fn select_create_option(self, label: &str) -> String {
        match self {
            Self::En => format!("Create \"{label}\""),
            Self::ZhCn => format!("创建选项「{label}」"),
        }
    }

    pub fn btn_done(self) -> &'static str {
        self.pick("Done", "完成")
    }

    pub fn ph_add_option(self) -> &'static str {
        self.pick("Add option…", "新增选项…")
    }

    pub fn ph_style_rule_value(self) -> &'static str {
        self.pick("Match value…", "匹配值…")
    }

    pub fn col_menu_styles(self) -> &'static str {
        self.pick("Conditional Styles…", "条件样式…")
    }

    pub fn col_tab_general(self) -> &'static str {
        self.pick("General", "基本")
    }

    pub fn col_tab_options(self, n: usize) -> String {
        match self {
            Self::En => format!("Options ({n})"),
            Self::ZhCn => format!("选项 ({n})"),
        }
    }

    pub fn col_tab_styles(self, n: usize) -> String {
        match self {
            Self::En => format!("Styles ({n})"),
            Self::ZhCn => format!("条件样式 ({n})"),
        }
    }

    pub fn option_style_heading(self, name: &str) -> String {
        match self {
            Self::En => format!("Style for \"{name}\""),
            Self::ZhCn => format!("选项「{name}」样式"),
        }
    }

    pub fn option_order_hint(self) -> &'static str {
        self.pick(
            "Option order controls sort, group, and Kanban lane order.",
            "选项顺序即排序、分组与看板泳道顺序。",
        )
    }

    pub fn tooltip_move_up(self) -> &'static str {
        self.pick("Move up", "上移")
    }

    pub fn tooltip_move_down(self) -> &'static str {
        self.pick("Move down", "下移")
    }

    pub fn style_bg_label(self) -> &'static str {
        self.pick("Background", "背景色")
    }

    pub fn style_text_label(self) -> &'static str {
        self.pick("Text color", "字体颜色")
    }

    pub fn style_rules_empty(self) -> &'static str {
        self.pick("No conditional styles yet.", "暂无条件样式规则。")
    }

    pub fn style_target_cell(self) -> &'static str {
        self.pick("Cell", "单元格")
    }

    pub fn style_target_row(self) -> &'static str {
        self.pick("Row", "整行")
    }

    pub fn style_add_rule(self) -> &'static str {
        self.pick("Add Rule", "添加规则")
    }

    pub fn style_op_label(self, op: teabloom_core::StyleConditionOp) -> &'static str {
        use teabloom_core::StyleConditionOp;
        match op {
            StyleConditionOp::Equals => "=",
            StyleConditionOp::NotEquals => "≠",
            StyleConditionOp::Contains => self.pick("Contains", "包含"),
            StyleConditionOp::Gt => ">",
            StyleConditionOp::Gte => "≥",
            StyleConditionOp::Lt => "<",
            StyleConditionOp::Lte => "≤",
            StyleConditionOp::IsTrue => self.pick("Is True", "为真"),
            StyleConditionOp::IsFalse => self.pick("Is False", "为假"),
            StyleConditionOp::IsEmpty => self.pick("Empty", "为空"),
            StyleConditionOp::IsNotEmpty => self.pick("Not Empty", "非空"),
        }
    }

    pub fn quick_add_row_placeholder(self) -> &'static str {
        self.pick("+ New row…", "+ 新增行…")
    }

    pub fn ph_quick_add_row(self) -> &'static str {
        self.pick("Type value & press Enter…", "输入后按 Enter 新增…")
    }

    pub fn btn_adding(self) -> &'static str {
        self.pick("Adding…", "添加中…")
    }

    pub fn btn_add_column(self) -> &'static str {
        self.pick("Add Column", "添加列")
    }

    pub fn btn_saving(self) -> &'static str {
        self.pick("Saving…", "保存中…")
    }

    // --- Row / Column / Cell Context Menus ---

    pub fn ctx_hide_row_numbers(self) -> &'static str {
        self.pick("Hide Row Numbers", "隐藏行号列")
    }

    pub fn ctx_edit_cell(self) -> &'static str {
        self.pick("Edit Cell", "编辑单元格")
    }

    pub fn ctx_copy_cell(self) -> &'static str {
        self.pick("Copy Cell", "复制单元格")
    }

    pub fn ctx_clear_cell(self) -> &'static str {
        self.pick("Clear Cell", "清空单元格")
    }

    pub fn ctx_filter_by_value(self, val: &str) -> String {
        let clipped: String = val.chars().take(24).collect();
        let suffix = if val.chars().count() > 24 { "…" } else { "" };
        match self {
            Self::En => format!("Filter by \"{clipped}{suffix}\""),
            Self::ZhCn => format!("按「{clipped}{suffix}」筛选"),
        }
    }

    pub fn ctx_style_column(self, col_title: &str) -> String {
        match self {
            Self::En => format!("Conditional Styles ({col_title})…"),
            Self::ZhCn => format!("设置「{col_title}」条件样式…"),
        }
    }

    pub fn ctx_move_up(self) -> &'static str {
        self.pick("Move Up", "上移")
    }

    pub fn ctx_move_down(self) -> &'static str {
        self.pick("Move Down", "下移")
    }

    pub fn ctx_expand_node(self) -> &'static str {
        self.pick("Expand Children", "展开子项")
    }

    pub fn ctx_collapse_node(self) -> &'static str {
        self.pick("Collapse Children", "折叠子项")
    }

    pub fn ctx_select_row(self) -> &'static str {
        self.pick("Select Row", "选中该行")
    }

    pub fn ctx_deselect_row(self) -> &'static str {
        self.pick("Deselect Row", "取消选中该行")
    }

    // --- Excel-style Fill Handle ---

    pub fn banner_filled_rows(self, n: usize) -> String {
        match self {
            Self::En => format!("Filled {n} row(s)."),
            Self::ZhCn => format!("已快速填充 {n} 行。"),
        }
    }

    pub fn ctx_fill_down(self) -> &'static str {
        self.pick("Fill Down to Bottom", "向下填充至底部")
    }

    pub fn ctx_fill_selected_rows(self, n: usize) -> String {
        match self {
            Self::En => format!("Fill {n} Selected Rows"),
            Self::ZhCn => format!("填充到选中的 {n} 行"),
        }
    }

    // --- Appearance / Dark Mode ---

    pub fn menu_toggle_dark_mode(self) -> &'static str {
        self.pick("Toggle Dark Mode", "切换深色 / 浅色模式")
    }

    pub fn settings_appearance_heading(self) -> &'static str {
        self.pick("Appearance", "外观主题")
    }

    pub fn settings_appearance_desc(self) -> &'static str {
        self.pick(
            "Switch between Light, Dark, or follow your macOS system appearance.",
            "选择浅色、深色，或自动跟随系统外观切换。",
        )
    }

    pub fn theme_follow_system(self) -> &'static str {
        self.pick("System", "跟随系统")
    }

    pub fn theme_light(self) -> &'static str {
        self.pick("Light", "浅色")
    }

    pub fn theme_dark(self) -> &'static str {
        self.pick("Dark", "深色")
    }

    // --- CSV / JSON Import & Export ---

    pub fn menu_import_export(self) -> &'static str {
        self.pick("Import / Export", "导入 / 导出")
    }

    pub fn menu_export_data(self) -> &'static str {
        self.pick("Export CSV / JSON…", "导出 CSV / JSON…")
    }

    pub fn menu_import_data(self) -> &'static str {
        self.pick("Import CSV / JSON…", "导入 CSV / JSON…")
    }

    pub fn sheet_export_title(self, table_display: &str) -> String {
        match self {
            Self::En => format!("Export “{table_display}”"),
            Self::ZhCn => format!("导出「{table_display}」"),
        }
    }

    pub fn export_format_label(self) -> &'static str {
        self.pick("Format", "文件格式")
    }

    pub fn export_format_csv(self) -> &'static str {
        self.pick("CSV (.csv · UTF-8 BOM)", "CSV (.csv · UTF-8 BOM)")
    }

    pub fn export_format_json(self) -> &'static str {
        self.pick("JSON (.json)", "JSON (.json)")
    }

    pub fn export_scope_label(self) -> &'static str {
        self.pick("Rows", "导出范围")
    }

    pub fn export_scope_current_view(self, n: usize) -> String {
        let count = format_usize(n);
        match self {
            Self::En => format!("Current view ({count} rows)"),
            Self::ZhCn => format!("当前视图结果（{count} 行）"),
        }
    }

    pub fn export_scope_all_rows(self, n: usize) -> String {
        let count = format_usize(n);
        match self {
            Self::En => format!("All rows ({count} rows)"),
            Self::ZhCn => format!("整表全部行（{count} 行）"),
        }
    }

    pub fn export_options_label(self) -> &'static str {
        self.pick("Options", "导出选项")
    }

    pub fn export_include_formulas(self) -> &'static str {
        self.pick("Include evaluated formula columns", "包含公式列计算值")
    }

    pub fn export_include_hierarchy(self) -> &'static str {
        self.pick(
            "Include hierarchy columns (id, parent_id)",
            "包含层级列（id, parent_id）",
        )
    }

    pub fn export_exclude_hidden_cols(self) -> &'static str {
        self.pick("Exclude hidden columns", "排除隐藏列")
    }

    pub fn btn_export_file(self) -> &'static str {
        self.pick("Export…", "导出…")
    }

    pub fn btn_exporting(self) -> &'static str {
        self.pick("Exporting…", "正在导出…")
    }

    pub fn banner_exported_rows(self, n: usize, filename: &str) -> String {
        let count = format_usize(n);
        match self {
            Self::En => format!("Exported {count} row(s) to {filename}."),
            Self::ZhCn => format!("已导出 {count} 行到 {filename}。"),
        }
    }

    pub fn banner_export_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Export failed: {err}"),
            Self::ZhCn => format!("导出失败：{err}"),
        }
    }

    pub fn import_picker_prompt(self) -> &'static str {
        self.pick(
            "Choose a CSV or JSON file to import",
            "选择要导入的 CSV 或 JSON 文件",
        )
    }

    pub fn import_unsupported_extension(self) -> &'static str {
        self.pick(
            "Unsupported file type. Choose a .csv or .json file.",
            "不支持的文件类型，请选择 .csv 或 .json 文件。",
        )
    }

    pub fn sheet_import_title(self, table_display: &str) -> String {
        match self {
            Self::En => format!("Import into “{table_display}”"),
            Self::ZhCn => format!("导入数据到「{table_display}」"),
        }
    }

    pub fn import_source_summary(self, file: &str, fmt: &str, rows: usize) -> String {
        let count = format_usize(rows);
        match self {
            Self::En => format!("{file} · {fmt} · {count} row(s)"),
            Self::ZhCn => format!("{file} · {fmt} · 共 {count} 行"),
        }
    }

    pub fn import_choose_another_file(self) -> &'static str {
        self.pick("Choose another file…", "重新选择文件…")
    }

    pub fn import_restore_hierarchy(self) -> &'static str {
        self.pick(
            "Restore tree hierarchy by source id / parent_id",
            "按源 ID / 父 ID 还原树形层级",
        )
    }

    pub fn import_mapping_heading(self) -> &'static str {
        self.pick("Column Mapping", "列映射配置")
    }

    pub fn import_source_col(self) -> &'static str {
        self.pick("Source Column", "源列名")
    }

    pub fn import_sample_value(self) -> &'static str {
        self.pick("Sample", "首行样本")
    }

    pub fn import_target_col(self) -> &'static str {
        self.pick("Target Column", "目标列")
    }

    pub fn import_target_ignore(self) -> &'static str {
        self.pick("Ignore", "忽略")
    }

    pub fn import_target_source_id(self) -> &'static str {
        self.pick("Source ID (id)", "源 ID (id)")
    }

    pub fn import_target_source_parent_id(self) -> &'static str {
        self.pick("Source Parent ID (parent_id)", "源父 ID (parent_id)")
    }

    pub fn import_preview_heading(self, shown: usize, total: usize) -> String {
        let total_s = format_usize(total);
        match self {
            Self::En => format!("Preview (first {shown} of {total_s} rows)"),
            Self::ZhCn => format!("数据预览（前 {shown} 行 / 共 {total_s} 行）"),
        }
    }

    pub fn import_preview_line_col(self) -> &'static str {
        self.pick("Line", "行号")
    }

    pub fn import_validation_ready(self, n: usize) -> String {
        let count = format_usize(n);
        match self {
            Self::En => {
                format!("Validation passed. Ready to import {count} row(s) atomically.")
            }
            Self::ZhCn => {
                format!("预校验通过，准备在单事务中原子导入 {count} 行。")
            }
        }
    }

    pub fn import_validation_blocked(self, err_count: usize) -> String {
        let count = format_usize(err_count);
        match self {
            Self::En => format!(
                "Import blocked: {count} error(s) detected. Fix the file or column mapping to continue."
            ),
            Self::ZhCn => format!(
                "已阻断导入：共发现 {count} 处错误，请修正源文件或列映射后重试。"
            ),
        }
    }

    pub fn import_errors_more(self, remaining: usize) -> String {
        let rem = format_usize(remaining);
        match self {
            Self::En => format!("… and {rem} more error(s) omitted."),
            Self::ZhCn => format!("……其余 {rem} 条错误已省略。"),
        }
    }

    pub fn btn_import_rows(self, n: usize) -> String {
        let count = format_usize(n);
        match self {
            Self::En => format!("Import {count} row(s)"),
            Self::ZhCn => format!("导入 {count} 行"),
        }
    }

    pub fn btn_importing(self) -> &'static str {
        self.pick("Importing…", "正在导入…")
    }

    pub fn banner_imported_rows(self, n: usize) -> String {
        let count = format_usize(n);
        match self {
            Self::En => format!("Imported {count} row(s)."),
            Self::ZhCn => format!("已导入 {count} 行。"),
        }
    }

    pub fn banner_import_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Import failed: {err}"),
            Self::ZhCn => format!("导入失败：{err}"),
        }
    }

    pub fn format_import_error(self, err: &ImportRowError) -> String {
        let line_prefix = match (self, err.source_line) {
            (Self::En, Some(line)) => format!("Line {line} · "),
            (Self::ZhCn, Some(line)) => format!("第 {line} 行 · "),
            (_, None) => String::new(),
        };
        let col_prefix = match &err.column {
            Some(c) => format!("{c} · "),
            None => String::new(),
        };
        let raw_part = match (&err.raw_value, self) {
            (Some(raw), Self::En) if !raw.is_empty() => format!("`{raw}` — "),
            (Some(raw), Self::ZhCn) if !raw.is_empty() => format!("「{raw}」— "),
            _ => String::new(),
        };
        let body = match err.kind {
            ImportErrorKind::FileTooLarge => self
                .pick(
                    "File exceeds the 10 MiB import limit.",
                    "文件大小超过 10 MiB 导入上限。",
                )
                .to_string(),
            ImportErrorKind::RowLimitExceeded => self
                .pick(
                    "File exceeds the 5,000-row import limit.",
                    "文件行数超过 5,000 行导入上限。",
                )
                .to_string(),
            ImportErrorKind::CellLimitExceeded => self
                .pick(
                    "Paste exceeds the 50,000-cell limit.",
                    "粘贴单元格总数超过 50,000 格上限。",
                )
                .to_string(),
            ImportErrorKind::InvalidUtf8 => self
                .pick(
                    "File is not valid UTF-8. Re-save it as UTF-8 and retry.",
                    "文件不是有效的 UTF-8 编码，请转存为 UTF-8 后重试。",
                )
                .to_string(),
            ImportErrorKind::EmptyFile => self
                .pick(
                    "File contains no data rows to import.",
                    "文件为空或不包含任何数据行。",
                )
                .to_string(),
            ImportErrorKind::DuplicateTargetMapping => match self {
                Self::En => format!("Duplicate mapping to the same target ({}).", err.message),
                Self::ZhCn => format!("多个源列重复映射到同一目标列（{}）。", err.message),
            },
            ImportErrorKind::ReadOnlyOrReservedTarget => match self {
                Self::En => format!("Target column is read-only or reserved ({}).", err.message),
                Self::ZhCn => format!("目标列为公式列或系统保留列，不可写入（{}）。", err.message),
            },
            ImportErrorKind::AllTargetColumnsReadOnly => self
                .pick(
                    "All target columns are read-only formula columns.",
                    "目标区域全部为只读公式列。",
                )
                .to_string(),
            ImportErrorKind::NoMappedColumns => self
                .pick(
                    "Map at least one source column to a writable table column.",
                    "请至少将一个源列映射到可写物理列。",
                )
                .to_string(),
            ImportErrorKind::MissingHierarchyColumn => self
                .pick(
                    "Hierarchy restore requires mapping both Source ID (id) and Source Parent ID (parent_id).",
                    "开启层级还原时，必须同时映射「源 ID (id)」与「源父 ID (parent_id)」。",
                )
                .to_string(),
            ImportErrorKind::DuplicateSourceId => match self {
                Self::En => format!("Duplicate source ID: {}", err.message),
                Self::ZhCn => format!("源 ID 重复：{}", err.message),
            },
            ImportErrorKind::DanglingParentId => match self {
                Self::En => format!("Parent ID not found in file: {}", err.message),
                Self::ZhCn => format!("父 ID 在当前文件中不存在（悬空引用）：{}", err.message),
            },
            ImportErrorKind::HierarchyCycle => match self {
                Self::En => format!("Hierarchy cycle detected: {}", err.message),
                Self::ZhCn => format!("检测到父子层级循环引用：{}", err.message),
            },
            ImportErrorKind::InvalidSourceId => match self {
                Self::En => format!("Invalid source ID: {}", err.message),
                Self::ZhCn => format!("无效的源 ID：{}", err.message),
            },
            ImportErrorKind::ParseSyntax => match self {
                Self::En => format!("Syntax error: {}", err.message),
                Self::ZhCn => format!("文件格式语法错误：{}", err.message),
            },
            ImportErrorKind::InvalidCellValue => match (&err.expected, self) {
                (Some(exp), Self::En) => format!("{} (expected: {exp})", err.message),
                (Some(exp), Self::ZhCn) => format!("{}（期望：{exp}）", err.message),
                (None, _) => err.message.clone(),
            },
        };
        format!("{line_prefix}{col_prefix}{raw_part}{body}")
    }

    // --- Software Updates ---

    pub fn settings_update_heading(self) -> &'static str {
        self.pick("Software Update", "应用更新")
    }

    pub fn settings_update_desc(self) -> &'static str {
        self.pick(
            "Check GitHub Releases, verify SHA-256 checksums, and apply macOS updates in place.",
            "从 GitHub Releases 检查更新、执行 SHA-256 强校验并完成 macOS 应用原地替换。",
        )
    }

    pub fn settings_update_current_version(self, ver: &str) -> String {
        match self {
            Self::En => format!("Current version: v{ver}"),
            Self::ZhCn => format!("当前版本：v{ver}"),
        }
    }

    pub fn settings_update_last_checked(self, when: &str) -> String {
        match self {
            Self::En => format!("Last checked: {when}"),
            Self::ZhCn => format!("上次检查：{when}"),
        }
    }

    pub fn settings_update_never_checked(self) -> &'static str {
        self.pick("Never checked", "尚未检查")
    }

    pub fn settings_update_channel_label(self) -> &'static str {
        self.pick("Update channel", "更新频道")
    }

    pub fn settings_update_channel_desc(self) -> &'static str {
        self.pick(
            "Stable tracks tagged releases; Nightly includes latest prerelease builds from main.",
            "Stable 跟踪正式版本标签；Nightly 包含 main 分支最新每日预览构建。",
        )
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn update_channel_name(self, channel: UpdateChannel) -> &'static str {
        match channel {
            UpdateChannel::Stable => self.pick("Stable", "Stable 正式版"),
            UpdateChannel::Nightly => self.pick("Nightly", "Nightly 预览版"),
        }
    }

    pub fn settings_update_auto_check_label(self) -> &'static str {
        self.pick("Check automatically on launch", "启动时自动静默检查")
    }

    pub fn settings_update_auto_check_desc(self) -> &'static str {
        self.pick(
            "Checks once every 24 hours (~5s after startup). Never downloads automatically.",
            "启动约 5 秒后静默检查（24 小时内最多一次，失败不打扰，绝不自动下载）。",
        )
    }

    pub fn settings_update_toggle_on(self) -> &'static str {
        self.pick("On", "开启")
    }

    pub fn settings_update_toggle_off(self) -> &'static str {
        self.pick("Off", "关闭")
    }

    pub fn btn_check_updates(self) -> &'static str {
        self.pick("Check for Updates", "检查更新")
    }

    pub fn btn_download_update(self) -> &'static str {
        self.pick("Download Update", "下载更新")
    }

    pub fn btn_cancel_download(self) -> &'static str {
        self.pick("Cancel", "取消下载")
    }

    pub fn btn_restart_to_update(self) -> &'static str {
        self.pick("Restart & Update", "重启并更新")
    }

    pub fn btn_open_github_releases(self) -> &'static str {
        self.pick("View on GitHub", "在 GitHub 查看")
    }

    pub fn btn_retry_update(self) -> &'static str {
        self.pick("Retry", "重试")
    }

    pub fn update_status_checking(self) -> &'static str {
        self.pick("Checking for updates…", "正在检查更新…")
    }

    pub fn update_status_up_to_date(self, ver: &str) -> String {
        match self {
            Self::En => format!("Teabloom v{ver} is up to date."),
            Self::ZhCn => format!("当前已是最新版本（v{ver}）。"),
        }
    }

    pub fn update_status_available(self, ver: &str) -> String {
        match self {
            Self::En => format!("New version v{ver} is available."),
            Self::ZhCn => format!("发现新版本 v{ver}。"),
        }
    }

    pub fn update_status_downloading(
        self,
        received: &str,
        total: Option<&str>,
        percent: Option<u8>,
    ) -> String {
        match (self, total, percent) {
            (Self::En, Some(t), Some(pct)) => format!("Downloading… {pct}% ({received} / {t})"),
            (Self::ZhCn, Some(t), Some(pct)) => format!("正在下载… {pct}%（{received} / {t}）"),
            (Self::En, Some(t), None) => format!("Downloading… ({received} / {t})"),
            (Self::ZhCn, Some(t), None) => format!("正在下载…（{received} / {t}）"),
            (Self::En, None, _) => format!("Downloading… ({received})"),
            (Self::ZhCn, None, _) => format!("正在下载…（{received}）"),
        }
    }

    pub fn update_status_verifying(self) -> &'static str {
        self.pick(
            "Verifying SHA-256 checksum & app bundle…",
            "正在校验 SHA-256 与安装包完整性…",
        )
    }

    pub fn update_status_ready_to_restart(self, ver: &str) -> String {
        match self {
            Self::En => format!("v{ver} verified and ready. Restart Teabloom to apply."),
            Self::ZhCn => format!("v{ver} 校验通过已就绪，点击「重启并更新」完成替换。"),
        }
    }

    pub fn update_status_installing(self, ver: &str) -> String {
        match self {
            Self::En => format!("Flushing pending writes and applying v{ver}…"),
            Self::ZhCn => format!("正在同步待保存数据并应用 v{ver}…"),
        }
    }

    pub fn update_status_pending_writes_wait(self) -> &'static str {
        self.pick(
            "Pending database edits are still saving. Please try restarting again in a moment.",
            "仍有数据修改正在写入数据库，请稍等片刻后再点击重启更新。",
        )
    }

    pub fn update_badge_available(self, ver: &str) -> String {
        match self {
            Self::En => format!("↑ v{ver}"),
            Self::ZhCn => format!("↑ v{ver}"),
        }
    }

    pub fn update_badge_ready(self) -> &'static str {
        self.pick("Restart to update", "重启更新")
    }

    pub fn update_badge_downloading(self, pct: Option<u8>) -> String {
        match (self, pct) {
            (Self::En, Some(p)) => format!("Downloading {p}%"),
            (Self::ZhCn, Some(p)) => format!("下载中 {p}%"),
            (Self::En, None) => "Downloading…".to_string(),
            (Self::ZhCn, None) => "下载中…".to_string(),
        }
    }

    pub fn update_badge_tooltip(self) -> &'static str {
        self.pick("Open Software Update settings", "打开应用更新设置")
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn update_capability_hint(self, cap: &RuntimeInstallCapability) -> Option<String> {
        match cap {
            RuntimeInstallCapability::Supported { .. } => None,
            RuntimeInstallCapability::UnsupportedPlatform { os, arch } => Some(match self {
                Self::En => format!(
                    "In-place self-update is only available for macOS arm64 .app bundles (current: {os}/{arch}). Download manually from GitHub Releases."
                ),
                Self::ZhCn => format!(
                    "原地自更新仅支持 macOS arm64 .app 安装包（当前运行环境：{os}/{arch}），请前往 GitHub Releases 手动下载。"
                ),
            }),
            RuntimeInstallCapability::NotAppBundle { .. } => Some(
                self.pick(
                    "Running outside a Teabloom.app bundle (development/standalone binary). In-place replacement is disabled; use GitHub Releases to download.",
                    "当前未以 Teabloom.app 应用包形态运行（开发态或裸二进制），已禁用原地覆盖；可前往 GitHub Releases 查看下载。",
                )
                .to_string(),
            ),
            RuntimeInstallCapability::AppTranslocation { .. } => Some(
                self.pick(
                    "Teabloom.app is running from a macOS App Translocation sandbox. Move Teabloom.app to /Applications or ~/Applications to enable in-place updates.",
                    "检测到 Teabloom.app 正运行在 macOS App Translocation 只读隔离路径中，请先将其移至 /Applications 或 ~/Applications 后再执行应用内更新。",
                )
                .to_string(),
            ),
            RuntimeInstallCapability::ReadOnlyVolume { .. } => Some(
                self.pick(
                    "Teabloom.app is located on a read-only volume (/Volumes/...). Move it to /Applications or ~/Applications to update in place.",
                    "检测到 Teabloom.app 位于只读挂载卷（/Volumes/...），请先移至 /Applications 或 ~/Applications 后再执行原地更新。",
                )
                .to_string(),
            ),
            RuntimeInstallCapability::NotWritable { .. } => Some(
                self.pick(
                    "Current Teabloom.app directory is not writable. Move Teabloom.app to a writable folder (e.g. /Applications or ~/Applications) or download manually from GitHub Releases.",
                    "当前 Teabloom.app 所在目录无写权限，请将应用移至有写权限的目录（如 /Applications 或 ~/Applications），或前往 GitHub Releases 手动更新。",
                )
                .to_string(),
            ),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn format_update_error(self, kind: UpdateErrorKind, status_code: Option<u16>) -> String {
        match kind {
            UpdateErrorKind::OfflineOrDns => self
                .pick(
                    "Unable to reach GitHub. Check your network connection and retry.",
                    "无法连接 GitHub，请检查网络连接后重试。",
                )
                .to_string(),
            UpdateErrorKind::Timeout => self
                .pick(
                    "The update request timed out. Please retry or download manually from GitHub.",
                    "检查或下载更新超时，请重试或前往 GitHub Releases 手动下载。",
                )
                .to_string(),
            UpdateErrorKind::RateLimited => self
                .pick(
                    "GitHub temporarily rate-limited or denied the request (HTTP 403/429). Please retry later or open GitHub Releases.",
                    "GitHub 暂时限制了访问请求（HTTP 403/429），请稍后重试或直接打开 GitHub Releases。",
                )
                .to_string(),
            UpdateErrorKind::HttpStatus => match (self, status_code) {
                (Self::En, Some(404)) => {
                    "No published release manifest was found for this channel yet (HTTP 404)."
                        .to_string()
                }
                (Self::ZhCn, Some(404)) => {
                    "当前更新频道尚未找到已发布的版本清单（HTTP 404）。".to_string()
                }
                (Self::En, Some(code)) => format!("GitHub returned an unexpected status (HTTP {code})."),
                (Self::ZhCn, Some(code)) => format!("服务器返回异常状态码（HTTP {code}）。"),
                (Self::En, None) => "GitHub returned an unexpected HTTP error.".to_string(),
                (Self::ZhCn, None) => "请求更新服务时发生 HTTP 错误。".to_string(),
            },
            UpdateErrorKind::UntrustedUrl => self
                .pick(
                    "Blocked an untrusted update URL outside the official GitHub HTTPS allowlist.",
                    "已拦截非官方 GitHub HTTPS 白名单域名的更新地址，更新已中止。",
                )
                .to_string(),
            UpdateErrorKind::InvalidManifest => self
                .pick(
                    "The release manifest is invalid or incompatible with this version of Teabloom.",
                    "发布清单格式无效或与当前客户端不兼容，请前往 GitHub Releases 查看。",
                )
                .to_string(),
            UpdateErrorKind::ChecksumMismatch => self
                .pick(
                    "Package integrity check (SHA-256) failed. Corrupted files were deleted and update was aborted.",
                    "安装包完整性校验（SHA-256）失败，已自动清理临时文件并中止更新。",
                )
                .to_string(),
            UpdateErrorKind::ArchiveExtractionFailed => self
                .pick(
                    "Failed to extract the downloaded macOS archive. Existing app was not modified.",
                    "解压更新包失败，已中止更新且未改动现有应用。",
                )
                .to_string(),
            UpdateErrorKind::InvalidAppBundle => self
                .pick(
                    "Downloaded Teabloom.app bundle is incomplete (missing binary or mismatched version). Update aborted.",
                    "下载的 Teabloom.app 结构不完整（缺少可执行文件或版本不匹配），已中止更新。",
                )
                .to_string(),
            UpdateErrorKind::Cancelled => self
                .pick("Update download was cancelled.", "已取消更新下载。")
                .to_string(),
            UpdateErrorKind::PermissionDenied => self
                .pick(
                    "No write permission for the current Teabloom.app directory. Move Teabloom.app to /Applications or ~/Applications and retry.",
                    "当前 Teabloom.app 目录无写权限，请将其移至 /Applications 或 ~/Applications 后重试。",
                )
                .to_string(),
            UpdateErrorKind::InstallLaunchFailed => self
                .pick(
                    "Failed to launch the update swap helper. Existing app was left untouched.",
                    "启动替换助手失败，现有应用保持不变，请重试或手动下载。",
                )
                .to_string(),
            UpdateErrorKind::Io => self
                .pick(
                    "Local filesystem error while preparing the update. Please check disk space and permissions.",
                    "准备更新时发生本地文件读写错误，请检查磁盘空间与目录权限。",
                )
                .to_string(),
        }
    }

    // -----------------------------------------------------------------------
    // Global Command Palette (Cmd/Ctrl+K)
    // -----------------------------------------------------------------------

    pub fn menu_command_palette(self) -> &'static str {
        self.pick("Command Palette…", "命令面板…")
    }

    pub fn shortcut_command_palette(self) -> &'static str {
        self.pick("Open Command Palette", "打开全局命令面板")
    }

    pub fn status_command_palette_tooltip(self) -> &'static str {
        self.pick("Open Command Palette", "打开全局命令面板")
    }

    pub fn palette_placeholder(self) -> &'static str {
        self.pick(
            "Type a command, table, view, or #ID to search rows…",
            "输入命令、表名、视图或 #ID 搜索当前表行…",
        )
    }

    pub fn palette_group_actions(self) -> &'static str {
        self.pick("Actions", "工作区动作")
    }

    pub fn palette_group_tables(self) -> &'static str {
        self.pick("Tables", "切换表")
    }

    pub fn palette_group_views(self) -> &'static str {
        self.pick("Views", "当前表视图")
    }

    pub fn palette_group_rows(self) -> &'static str {
        self.pick("Rows in Current Table", "当前表行")
    }

    pub fn palette_empty_title(self) -> &'static str {
        self.pick(
            "No matching commands, tables, views, or rows",
            "未找到匹配的命令、表、视图或行",
        )
    }

    pub fn palette_empty_hint(self) -> &'static str {
        self.pick(
            "Try a different keyword or #row_id",
            "请尝试其他关键词或输入 #行号 检索",
        )
    }

    pub fn palette_footer_hint_empty(self) -> &'static str {
        self.pick(
            "Type keywords or #ID to search rows in the current table",
            "输入关键词或 #ID 搜索当前表行",
        )
    }

    pub fn palette_footer_nav_hint(self) -> &'static str {
        self.pick(
            "↑↓ Navigate · Enter Run · Esc Close",
            "↑↓ 选择 · Enter 执行 · Esc 关闭",
        )
    }

    pub fn palette_searching_rows(self) -> &'static str {
        self.pick("Searching rows…", "正在搜索行…")
    }

    pub fn palette_current_badge(self) -> &'static str {
        self.pick("Current", "当前")
    }

    pub fn palette_row_filtered_badge(self) -> &'static str {
        self.pick("Filtered", "已筛选隐藏")
    }

    pub fn palette_disabled_read_only(self) -> &'static str {
        self.pick("Read-only", "只读不可用")
    }

    pub fn palette_disabled_loading(self) -> &'static str {
        self.pick("Loading", "加载中")
    }

    pub fn palette_disabled_no_table(self) -> &'static str {
        self.pick("No table", "无激活表")
    }

    pub fn palette_disabled_not_tree(self) -> &'static str {
        self.pick("Tree only", "仅树视图")
    }

    pub fn palette_disabled_unavailable(self) -> &'static str {
        self.pick("Unavailable", "不可用")
    }

    pub fn palette_cleared_filter_banner(self, row_id: i64) -> String {
        match self {
            Locale::En => format!("Cleared active filter to jump to row #{row_id}."),
            Locale::ZhCn => format!("已自动清空当前视图筛选并跳转至行 #{row_id}。"),
        }
    }

    pub fn palette_act_new_table(self) -> &'static str {
        self.pick("New Table…", "新建表…")
    }

    pub fn palette_act_new_view(self) -> &'static str {
        self.pick("New View…", "新建视图…")
    }

    pub fn palette_act_import(self) -> &'static str {
        self.pick("Import CSV / JSON…", "导入 CSV / JSON…")
    }

    pub fn palette_act_export(self) -> &'static str {
        self.pick("Export CSV / JSON…", "导出 CSV / JSON…")
    }

    pub fn palette_act_refresh(self) -> &'static str {
        self.pick("Refresh Current Table", "刷新当前表")
    }

    pub fn palette_act_toggle_dark_mode(self) -> &'static str {
        self.pick("Toggle Dark / Light Theme", "切换深色 / 浅色主题")
    }

    pub fn palette_act_theme_system(self) -> &'static str {
        self.pick("Theme: Follow System", "主题：跟随系统")
    }

    pub fn palette_act_theme_light(self) -> &'static str {
        self.pick("Theme: Light", "主题：浅色")
    }

    pub fn palette_act_theme_dark(self) -> &'static str {
        self.pick("Theme: Dark", "主题：深色")
    }

    pub fn palette_act_locale_en(self) -> &'static str {
        self.pick("Language: English", "语言：English")
    }

    pub fn palette_act_locale_zh(self) -> &'static str {
        self.pick("Language: 简体中文", "语言：简体中文")
    }

    pub fn palette_act_locale_system(self) -> &'static str {
        self.pick("Language: Follow System", "语言：跟随系统")
    }

    pub fn palette_act_expand_all(self) -> &'static str {
        self.pick("Expand All Rows", "展开全部行")
    }

    pub fn palette_act_collapse_all(self) -> &'static str {
        self.pick("Collapse All Rows", "折叠全部行")
    }

    pub fn palette_act_toggle_left_sidebar(self) -> &'static str {
        self.pick("Toggle Left Sidebar", "切换左侧边栏")
    }

    pub fn palette_act_toggle_right_dock(self) -> &'static str {
        self.pick("Toggle Right Panel", "切换右侧面板")
    }

    pub fn palette_act_toggle_row_numbers(self) -> &'static str {
        self.pick("Toggle Row Numbers (#)", "切换行号列（#）")
    }

    pub fn palette_act_toggle_freeze_first_column(self) -> &'static str {
        self.pick("Toggle Freeze First Column", "切换冻结首列")
    }

    pub fn palette_act_focus_filter(self) -> &'static str {
        self.pick("Focus Toolbar Filter", "聚焦工具栏过滤框")
    }

    pub fn palette_act_open_settings(self) -> &'static str {
        self.pick("Open Settings", "打开设置")
    }

    pub fn palette_act_check_updates(self) -> &'static str {
        self.pick("Check for Updates…", "检查更新…")
    }

    pub fn palette_act_undo(self) -> &'static str {
        self.pick("Undo", "撤销")
    }

    pub fn palette_act_redo(self) -> &'static str {
        self.pick("Redo", "重做")
    }

    // -----------------------------------------------------------------------
    // Kanban View (P1-3a)
    // -----------------------------------------------------------------------

    pub fn view_type_kanban(self) -> &'static str {
        self.pick("Kanban", "看板")
    }

    pub fn kanban_ungrouped_lane(self) -> &'static str {
        self.pick("Ungrouped", "未分组")
    }

    pub fn kanban_orphan_badge(self) -> &'static str {
        self.pick("Unlisted", "旧选项")
    }

    pub fn kanban_group_by_label(self) -> &'static str {
        self.pick("Group by column", "分组单选列")
    }

    pub fn kanban_no_select_columns(self) -> &'static str {
        self.pick(
            "Add a Single Select column to this table before creating a Kanban view.",
            "当前表暂无单选列，请先添加一个单选列后再创建看板视图。",
        )
    }

    pub fn kanban_settings_btn(self) -> &'static str {
        self.pick("Board", "看板设置")
    }

    pub fn kanban_card_fields_section(self) -> &'static str {
        self.pick("Card fields", "卡片字段")
    }

    pub fn kanban_card_fields_default(self) -> &'static str {
        self.pick("Reset to default fields", "恢复默认字段")
    }

    pub fn kanban_hide_empty_lanes(self) -> &'static str {
        self.pick("Hide empty lanes", "隐藏空泳道")
    }

    pub fn kanban_show_empty_lanes(self) -> &'static str {
        self.pick("Show empty lanes", "显示空泳道")
    }

    pub fn kanban_empty_lane(self) -> &'static str {
        self.pick("No cards", "暂无卡片")
    }

    pub fn kanban_add_card(self) -> &'static str {
        self.pick("New", "新建")
    }

    pub fn kanban_add_card_placeholder(self) -> &'static str {
        self.pick("Card title… (Enter to add)", "输入卡片标题…（回车新建）")
    }

    pub fn kanban_all_lanes_hidden_title(self) -> &'static str {
        self.pick("All lanes are hidden", "所有泳道均为空且已隐藏")
    }

    pub fn kanban_all_lanes_hidden_desc(self) -> &'static str {
        self.pick(
            "No cards match the current view, or empty lanes are hidden.",
            "当前筛选下没有匹配的卡片，或空泳道已开启隐藏。",
        )
    }

    pub fn kanban_clear_filter(self) -> &'static str {
        self.pick("Clear search", "清除搜索")
    }

    pub fn kanban_missing_group_title(self) -> &'static str {
        self.pick("Grouping column unavailable", "看板分组列不可用")
    }

    pub fn kanban_missing_group_desc(self, configured: &str) -> String {
        match self {
            Locale::En => {
                if configured.trim().is_empty() {
                    "This Kanban view has no Single Select grouping column configured.".to_string()
                } else {
                    format!(
                        "Column `{configured}` was deleted or is no longer a Single Select column."
                    )
                }
            }
            Locale::ZhCn => {
                if configured.trim().is_empty() {
                    "当前看板视图尚未配置单选分组列。".to_string()
                } else {
                    format!("原分组列 `{configured}` 已被删除或已不再是单选列。")
                }
            }
        }
    }

    pub fn kanban_pick_group_prompt(self) -> &'static str {
        self.pick("Choose a Single Select column:", "请选择一个单选列以恢复看板：")
    }

    pub fn kanban_switch_default_view(self) -> &'static str {
        self.pick("Switch to Default View", "切回默认视图")
    }

    pub fn kanban_drop_hint(self) -> &'static str {
        self.pick("Drop card here", "松开以移入此泳道")
    }

    pub fn menu_switch_kanban(self) -> &'static str {
        self.pick("Switch to Kanban", "切换为看板视图")
    }

    pub fn kanban_ctx_open_detail(self) -> &'static str {
        self.pick("Open / Edit Details", "打开 / 编辑详情")
    }

    pub fn kanban_ctx_move_to_lane(self) -> &'static str {
        self.pick("Move to Lane", "移动到泳道")
    }

    pub fn kanban_ctx_copy_title(self) -> &'static str {
        self.pick("Copy Title", "复制标题")
    }

    pub fn kanban_ctx_copy_row_tsv(self) -> &'static str {
        self.pick("Copy Row (TSV)", "复制行 (TSV)")
    }

    pub fn kanban_ctx_duplicate_card(self) -> &'static str {
        self.pick("Duplicate Card", "创建副本")
    }

    pub fn kanban_ctx_delete_card(self) -> &'static str {
        self.pick("Delete Card", "删除卡片")
    }

    pub fn kanban_ctx_new_card_in_lane(self) -> &'static str {
        self.pick("New Card in Lane", "在此泳道新建卡片")
    }

    pub fn kanban_ctx_collapse_lane(self) -> &'static str {
        self.pick("Collapse Lane", "折叠此泳道")
    }

    pub fn kanban_ctx_expand_lane(self) -> &'static str {
        self.pick("Expand Lane", "展开此泳道")
    }

    pub fn kanban_ctx_expand_all_lanes(self) -> &'static str {
        self.pick("Expand All Lanes", "展开全部泳道")
    }

    pub fn kanban_ctx_refresh(self) -> &'static str {
        self.pick("Refresh Data", "刷新数据")
    }

    // -----------------------------------------------------------------------
    // Gantt View (P1-3b)
    // -----------------------------------------------------------------------

    pub fn view_type_gantt(self) -> &'static str {
        self.pick("Gantt", "甘特图")
    }

    pub fn menu_switch_gantt(self) -> &'static str {
        self.pick("Switch to Gantt", "切换为甘特图")
    }

    pub fn gantt_no_date_columns(self) -> &'static str {
        self.pick(
            "Add at least one Date column to create a Gantt view.",
            "请先添加至少一个「日期」列，再创建甘特图视图。",
        )
    }

    pub fn gantt_start_col_label(self) -> &'static str {
        self.pick("Start:", "开始列：")
    }

    pub fn gantt_end_col_label(self) -> &'static str {
        self.pick("End:", "结束列：")
    }

    pub fn gantt_end_col_none(self) -> &'static str {
        self.pick("None (Single Date)", "无（单日期模式）")
    }

    pub fn gantt_color_col_label(self) -> &'static str {
        self.pick("Color:", "着色列：")
    }

    pub fn gantt_color_col_none(self) -> &'static str {
        self.pick("Default", "默认配色")
    }

    pub fn gantt_scale_day(self) -> &'static str {
        self.pick("Day", "日")
    }

    pub fn gantt_scale_week(self) -> &'static str {
        self.pick("Week", "周")
    }

    pub fn gantt_scale_month(self) -> &'static str {
        self.pick("Month", "月")
    }

    pub fn gantt_today_btn(self) -> &'static str {
        self.pick("Today", "回到今天")
    }

    pub fn gantt_settings_btn(self) -> &'static str {
        self.pick("Gantt", "甘特配置")
    }

    pub fn gantt_missing_start_title(self) -> &'static str {
        self.pick("Start Date Column Unavailable", "开始日期列不可用")
    }

    pub fn gantt_missing_start_desc(self, configured: &str) -> String {
        if configured.is_empty() {
            self.pick(
                "No Date column is configured for this Gantt view.",
                "当前甘特图尚未配置开始日期列。",
            )
            .to_string()
        } else {
            match self {
                Locale::En => format!(
                    "Column \"{configured}\" was deleted or is no longer a Date column."
                ),
                Locale::ZhCn => format!("列「{configured}」已被删除或不再是日期列。"),
            }
        }
    }

    pub fn gantt_pick_start_prompt(self) -> &'static str {
        self.pick(
            "Select a Date column to restore this Gantt view:",
            "请选择一个日期列以恢复甘特图视图：",
        )
    }

    pub fn gantt_duration_days(self, days: i64) -> String {
        match self {
            Locale::En => {
                if days == 1 {
                    "1 day".to_string()
                } else {
                    format!("{days} days")
                }
            }
            Locale::ZhCn => format!("{days} 天"),
        }
    }

    pub fn gantt_milestone_tag(self) -> &'static str {
        self.pick("Milestone", "里程碑")
    }

    pub fn gantt_summary_tag(self) -> &'static str {
        self.pick("Parent rollup (read-only)", "父项汇总（只读）")
    }

    pub fn gantt_inverted_warn(self) -> &'static str {
        self.pick(
            "Start date is after end date (drag to normalize)",
            "开始日期晚于结束日期（拖拽可自动修正）",
        )
    }

    pub fn gantt_task_col_header(self) -> &'static str {
        self.pick("Task", "任务")
    }

    pub fn gantt_empty_rows(self) -> &'static str {
        self.pick("No rows match the current filter.", "当前筛选条件下暂无数据行。")
    }

    pub fn gantt_week_short(self, week_num: u32) -> String {
        match self {
            Locale::En => format!("W{week_num:02}"),
            Locale::ZhCn => format!("W{week_num:02}"),
        }
    }

    pub fn gantt_month_label(self, year: i32, month: u32) -> String {
        match self {
            Locale::En => {
                let m = match month {
                    1 => "Jan",
                    2 => "Feb",
                    3 => "Mar",
                    4 => "Apr",
                    5 => "May",
                    6 => "Jun",
                    7 => "Jul",
                    8 => "Aug",
                    9 => "Sep",
                    10 => "Oct",
                    11 => "Nov",
                    12 => "Dec",
                    _ => "",
                };
                format!("{m} {year}")
            }
            Locale::ZhCn => format!("{year}年{month}月"),
        }
    }

    pub fn gantt_month_short(self, month: u32) -> &'static str {
        match self {
            Locale::En => match month {
                1 => "Jan",
                2 => "Feb",
                3 => "Mar",
                4 => "Apr",
                5 => "May",
                6 => "Jun",
                7 => "Jul",
                8 => "Aug",
                9 => "Sep",
                10 => "Oct",
                11 => "Nov",
                12 => "Dec",
                _ => "",
            },
            Locale::ZhCn => match month {
                1 => "1月",
                2 => "2月",
                3 => "3月",
                4 => "4月",
                5 => "5月",
                6 => "6月",
                7 => "7月",
                8 => "8月",
                9 => "9月",
                10 => "10月",
                11 => "11月",
                12 => "12月",
                _ => "",
            },
        }
    }

    // -----------------------------------------------------------------------
    // Structured Field Filters & Group By (P1-1)
    // -----------------------------------------------------------------------

    pub fn btn_filter(self, active_count: usize) -> String {
        if active_count == 0 {
            self.pick("Filter", "筛选").to_string()
        } else {
            match self {
                Locale::En => format!("Filter ({active_count})"),
                Locale::ZhCn => format!("筛选 ({active_count})"),
            }
        }
    }

    pub fn btn_group_by(self, active_col_title: Option<&str>) -> String {
        match active_col_title {
            None => self.pick("Group", "分组").to_string(),
            Some(title) => match self {
                Locale::En => format!("Group: {title}"),
                Locale::ZhCn => format!("分组: {title}"),
            },
        }
    }

    pub fn btn_sort(self, count: usize) -> String {
        if count == 0 {
            self.pick("Sort", "排序").to_string()
        } else {
            match self {
                Self::En => format!("Sort ({count})"),
                Self::ZhCn => format!("排序 ({count})"),
            }
        }
    }

    pub fn sort_panel_title(self) -> &'static str {
        self.pick("Sort", "排序规则")
    }

    pub fn sort_empty_hint(self) -> &'static str {
        self.pick(
            "No sort rules applied. Click \"Add sort\" or right-click a column header to sort.",
            "暂无排序规则。点击「添加排序」或右键点击列头进行排序。",
        )
    }

    pub fn sort_add_rule(self) -> &'static str {
        self.pick("Add sort", "添加排序")
    }

    pub fn sort_clear_all(self) -> &'static str {
        self.pick("Clear sort", "清空排序")
    }

    pub fn sort_dir_asc(self) -> &'static str {
        self.pick("Ascending", "升序")
    }

    pub fn sort_dir_desc(self) -> &'static str {
        self.pick("Descending", "降序")
    }

    pub fn sort_max_reached(self, max: usize) -> String {
        match self {
            Self::En => format!("Up to {max} sort rules"),
            Self::ZhCn => format!("最多支持 {max} 条排序规则"),
        }
    }

    pub fn col_menu_filter_by(self) -> &'static str {
        self.pick("Filter by this column…", "按此列筛选…")
    }

    pub fn filter_panel_title(self) -> &'static str {
        self.pick("Structured Filters", "字段条件筛选")
    }

    pub fn filter_match_prefix(self) -> &'static str {
        self.pick("Match", "满足")
    }

    pub fn filter_combinator_label(self, c: FilterCombinator) -> &'static str {
        match c {
            FilterCombinator::And => self.pick("All (AND)", "全部条件 (AND)"),
            FilterCombinator::Or => self.pick("Any (OR)", "任一条件 (OR)"),
        }
    }

    pub fn filter_op_label(self, op: FilterOp) -> &'static str {
        match op {
            FilterOp::Eq => self.pick("equals (=)", "等于 (=)"),
            FilterOp::Ne => self.pick("not equals (≠)", "不等于 (≠)"),
            FilterOp::Contains => self.pick("contains", "包含"),
            FilterOp::Gt => self.pick("greater than (>)", "大于 (>)"),
            FilterOp::Gte => self.pick("at least (≥)", "大于等于 (≥)"),
            FilterOp::Lt => self.pick("less than (<)", "小于 (<)"),
            FilterOp::Lte => self.pick("at most (≤)", "小于等于 (≤)"),
            FilterOp::Between => self.pick("between", "介于区间"),
            FilterOp::IsTrue => self.pick("is true", "为真"),
            FilterOp::IsFalse => self.pick("is false", "为假"),
            FilterOp::IsEmpty => self.pick("is empty", "为空"),
            FilterOp::IsNotEmpty => self.pick("is not empty", "非空"),
        }
    }

    pub fn filter_add_rule(self) -> &'static str {
        self.pick("Add rule", "添加条件")
    }

    pub fn filter_clear_all(self) -> &'static str {
        self.pick("Clear all", "清空")
    }

    pub fn filter_empty_hint(self) -> &'static str {
        self.pick(
            "No field filter rules yet. Click \"Add rule\" to filter rows by any column.",
            "暂无字段筛选规则。点击「添加条件」按任意列筛选数据行。",
        )
    }

    pub fn filter_value_placeholder(self, col_type: ColType) -> &'static str {
        match col_type {
            ColType::Date => self.pick("YYYY-MM-DD", "YYYY-MM-DD"),
            ColType::CreatedAt | ColType::UpdatedAt => {
                self.pick("YYYY-MM-DD or YYYY-MM-DD HH:mm", "YYYY-MM-DD 或 YYYY-MM-DD HH:mm")
            }
            ColType::Url => self.pick("https://example.com", "https://example.com"),
            ColType::Integer | ColType::Number => self.pick("Number…", "输入数值…"),
            _ => self.pick("Value…", "输入值…"),
        }
    }

    pub fn filter_range_start_placeholder(self, col_type: ColType) -> &'static str {
        match col_type {
            ColType::Date => self.pick("Start YYYY-MM-DD", "起始 YYYY-MM-DD"),
            ColType::CreatedAt | ColType::UpdatedAt => {
                self.pick("Start YYYY-MM-DD HH:mm", "起始 YYYY-MM-DD HH:mm")
            }
            _ => self.pick("Min", "最小值"),
        }
    }

    pub fn filter_range_end_placeholder(self, col_type: ColType) -> &'static str {
        match col_type {
            ColType::Date => self.pick("End YYYY-MM-DD", "截止 YYYY-MM-DD"),
            ColType::CreatedAt | ColType::UpdatedAt => {
                self.pick("End YYYY-MM-DD HH:mm", "截止 YYYY-MM-DD HH:mm")
            }
            _ => self.pick("Max", "最大值"),
        }
    }

    pub fn filter_select_option_placeholder(self) -> &'static str {
        self.pick("Select option…", "选择选项…")
    }

    pub fn filter_select_ref_placeholder(self) -> &'static str {
        self.pick("Select linked row…", "选择关联记录…")
    }

    pub fn filter_invalid_format_hint(self) -> &'static str {
        self.pick("Invalid format (skipped)", "格式无效（已跳过）")
    }

    pub fn filter_incomplete_hint(self) -> &'static str {
        self.pick("Incomplete (skipped)", "未填写（已跳过）")
    }

    pub fn filter_formula_section_title(self) -> &'static str {
        self.pick("Formula Filter", "公式筛选")
    }

    pub fn filter_formula_and_hint(self) -> &'static str {
        self.pick(
            "Combined with field filters (AND)",
            "与字段条件按 AND 叠加",
        )
    }

    pub fn filter_formula_placeholder(self) -> &'static str {
        "isSame(row.start_date, today(), 'month')"
    }

    pub fn filter_formula_apply(self) -> &'static str {
        self.pick("Apply", "应用")
    }

    pub fn filter_formula_clear(self) -> &'static str {
        self.pick("Clear", "清空")
    }

    pub fn filter_formula_shortcut_hint(self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            self.pick("⌘↵ to apply", "⌘↵ 应用")
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.pick("Ctrl+↵ to apply", "Ctrl+↵ 应用")
        }
    }

    pub fn filter_formula_evaluating(self) -> &'static str {
        self.pick("Evaluating…", "求值中…")
    }

    pub fn filter_formula_matched_summary(self, matched: usize, total: usize) -> String {
        match self {
            Self::En => format!("Matched {matched} / {total} rows"),
            Self::ZhCn => format!("命中 {matched} / {total} 行"),
        }
    }

    pub fn filter_formula_partial_error_warning(
        self,
        error_count: usize,
        row_id: i64,
        msg: &str,
    ) -> String {
        match self {
            Self::En => {
                format!("{error_count} row(s) errored (unmatched) — first #{row_id}: {msg}")
            }
            Self::ZhCn => {
                format!("{error_count} 行求值异常（已判不命中）— 首条报错 #{row_id}: {msg}")
            }
        }
    }

    pub fn filter_formula_partial_error_warning_no_sample(self, error_count: usize) -> String {
        match self {
            Self::En => format!("{error_count} row(s) errored (unmatched)"),
            Self::ZhCn => format!("{error_count} 行求值异常（已判不命中）"),
        }
    }

    pub fn filter_formula_all_rows_errored(
        self,
        error_count: usize,
        row_id: i64,
        msg: &str,
    ) -> String {
        match self {
            Self::En => format!(
                "Formula failed on all {error_count} row(s) — e.g. #{row_id}: {msg} (table unchanged)"
            ),
            Self::ZhCn => format!(
                "全部 {error_count} 行求值报错 — 首条 #{row_id}: {msg}（表格保持未筛空）"
            ),
        }
    }

    pub fn filter_formula_syntax_error(self, msg: &str) -> String {
        match self {
            Self::En => format!("Formula error: {msg} (table unchanged)"),
            Self::ZhCn => format!("公式错误：{msg}（表格保持未筛空）"),
        }
    }

    pub fn filter_formula_wasm_unsupported(self) -> &'static str {
        self.pick(
            "Formula filter requires a connected server and is not supported in local Web mode.",
            "本地 Web 无服务端模式不支持公式筛选，请连接服务端后使用。",
        )
    }

    pub fn filter_formula_offline_error(self) -> &'static str {
        self.pick(
            "Cannot evaluate formula filter while offline (table unchanged).",
            "当前处于离线状态，无法计算公式筛选（表格保持未筛空）。",
        )
    }

    pub fn group_panel_title(self) -> &'static str {
        self.pick("Group By & Subtotals", "分组与每组小计")
    }

    pub fn group_by_column_label(self) -> &'static str {
        self.pick("Group by single-select column", "按单选列分组")
    }

    pub fn group_none(self) -> &'static str {
        self.pick("None (Ungrouped)", "不分组")
    }

    pub fn group_clear(self) -> &'static str {
        self.pick("Clear grouping", "取消分组")
    }

    pub fn group_no_single_select_hint(self) -> &'static str {
        self.pick(
            "This table has no Single Select column yet. Add a Single Select column to enable grouping.",
            "当前表暂无单选列，请先添加单选列后再开启分组。",
        )
    }

    pub fn group_subtotals_label(self) -> &'static str {
        self.pick("Column subtotals (shown on group header row)", "各列小计（展示在分组头行）")
    }

    pub fn group_agg_label(self, op: GroupAggOp) -> &'static str {
        match op {
            GroupAggOp::None => self.pick("None", "无"),
            GroupAggOp::CountNonEmpty => self.pick("Count", "计数"),
            GroupAggOp::Sum => self.pick("Sum (Σ)", "求和 (Σ)"),
            GroupAggOp::Avg => self.pick("Avg", "均值"),
        }
    }

    pub fn group_agg_prefix_count(self) -> &'static str {
        self.pick("Cnt", "计数")
    }

    pub fn group_agg_prefix_avg(self) -> &'static str {
        self.pick("Avg", "均值")
    }

    pub fn group_uncategorized(self) -> &'static str {
        self.pick("Uncategorized", "未分类")
    }

    pub fn banner_group_mode_hierarchy_disabled(self) -> &'static str {
        self.pick(
            "Tree hierarchy editing is disabled while Group By is active. Clear grouping to restore tree indentation.",
            "分组模式下不可调整树层级，取消分组后即刻恢复原树形视图。",
        )
    }

    pub fn tooltip_add_child_item(self) -> &'static str {
        self.pick("Add child item", "添加子项")
    }

    pub fn banner_switched_to_manual_order(self) -> &'static str {
        self.pick("Switched to manual order", "已切换为手动排序")
    }

    pub fn ctx_show_row_numbers(self) -> &'static str {
        self.pick("Show row numbers", "显示行号")
    }

    pub fn row_drag_badge_set_as_child(self) -> &'static str {
        self.pick("Set as child", "设为子项")
    }

    pub fn row_drag_badge_top_level(self) -> &'static str {
        self.pick("Top level", "提为顶层")
    }

    pub fn row_drag_badge_blocked_cycle(self) -> &'static str {
        self.pick("Cannot drop into self or child", "不可移入自身或子项")
    }

    pub fn row_drag_badge_blocked_cross_group(self) -> &'static str {
        self.pick("Cannot drag across groups", "不可跨分组拖拽")
    }

    pub fn row_drag_badge_blocked_sort(self) -> &'static str {
        self.pick("Clear sort to reorder", "清除排序后可调序")
    }

    pub fn banner_sort_active_reorder_blocked(self) -> &'static str {
        self.pick(
            "Sorting is active. Clear sort to reorder rows manually.",
            "当前已启用排序，清除排序后可手动调序",
        )
    }

    pub fn row_drag_ghost_multi_rows(self, count: usize) -> String {
        match self {
            Locale::En => format!("{count} rows"),
            Locale::ZhCn => format!("{count} 行"),
        }
    }

    pub fn banner_child_created_hidden_by_filter(self) -> &'static str {
        self.pick(
            "Child item created (hidden by current filter)",
            "已创建子项（受当前筛选条件隐藏）",
        )
    }

    // -----------------------------------------------------------------------
    // Date Picker
    // -----------------------------------------------------------------------

    pub fn date_picker_weekdays(self) -> [&'static str; 7] {
        match self {
            Locale::En => ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"],
            Locale::ZhCn => ["一", "二", "三", "四", "五", "六", "日"],
        }
    }

    pub fn date_picker_month_short(self, month: u32) -> &'static str {
        match (self, month) {
            (Locale::En, 1) => "Jan",
            (Locale::En, 2) => "Feb",
            (Locale::En, 3) => "Mar",
            (Locale::En, 4) => "Apr",
            (Locale::En, 5) => "May",
            (Locale::En, 6) => "Jun",
            (Locale::En, 7) => "Jul",
            (Locale::En, 8) => "Aug",
            (Locale::En, 9) => "Sep",
            (Locale::En, 10) => "Oct",
            (Locale::En, 11) => "Nov",
            (Locale::En, _) => "Dec",
            (Locale::ZhCn, 1) => "1月",
            (Locale::ZhCn, 2) => "2月",
            (Locale::ZhCn, 3) => "3月",
            (Locale::ZhCn, 4) => "4月",
            (Locale::ZhCn, 5) => "5月",
            (Locale::ZhCn, 6) => "6月",
            (Locale::ZhCn, 7) => "7月",
            (Locale::ZhCn, 8) => "8月",
            (Locale::ZhCn, 9) => "9月",
            (Locale::ZhCn, 10) => "10月",
            (Locale::ZhCn, 11) => "11月",
            (Locale::ZhCn, _) => "12月",
        }
    }

    pub fn date_picker_month_year(self, year: i32, month: u32) -> String {
        match self {
            Locale::En => format!("{} {year}", self.date_picker_month_short(month)),
            Locale::ZhCn => format!("{year} 年 {month} 月"),
        }
    }

    pub fn date_picker_year_label(self, year: i32) -> String {
        match self {
            Locale::En => format!("{year}"),
            Locale::ZhCn => format!("{year} 年"),
        }
    }

    pub fn date_picker_today(self) -> &'static str {
        self.pick("Today", "今天")
    }

    pub fn date_picker_clear(self) -> &'static str {
        self.pick("Clear", "清空")
    }

    pub fn date_picker_open_tooltip(self) -> &'static str {
        self.pick("Pick date", "选择日期")
    }

    pub fn date_picker_prev_year(self) -> &'static str {
        self.pick("Previous year", "上一年")
    }

    pub fn date_picker_prev_month(self) -> &'static str {
        self.pick("Previous month", "上个月")
    }

    pub fn date_picker_next_month(self) -> &'static str {
        self.pick("Next month", "下个月")
    }

    pub fn date_picker_next_year(self) -> &'static str {
        self.pick("Next year", "下一年")
    }

    // -----------------------------------------------------------------------
    // Built-in Dock Widgets (Chart / Markdown Notes / Inventory Alert)
    // -----------------------------------------------------------------------

    pub fn panel_chart_title(self) -> &'static str {
        self.pick("Chart", "图表")
    }

    pub fn status_toggle_chart_panel(self) -> &'static str {
        self.pick("Toggle Chart Widget", "切换图表小组件")
    }

    pub fn palette_act_toggle_chart_panel(self) -> &'static str {
        self.pick("Toggle Chart Widget", "切换图表小组件")
    }

    pub fn chart_group_by(self) -> &'static str {
        self.pick("Group", "分组")
    }

    pub fn chart_metric_count(self) -> &'static str {
        self.pick("Count", "计数")
    }

    pub fn chart_metric_sum(self) -> &'static str {
        self.pick("Sum", "求和")
    }

    pub fn chart_metric_avg(self) -> &'static str {
        self.pick("Avg", "均值")
    }

    pub fn chart_value_col(self) -> &'static str {
        self.pick("Value", "数值列")
    }

    pub fn chart_orientation_horizontal(self) -> &'static str {
        self.pick("Horizontal bar chart", "水平条形图")
    }

    pub fn chart_orientation_vertical(self) -> &'static str {
        self.pick("Vertical column chart", "垂直柱状图")
    }

    pub fn chart_uncategorized(self) -> &'static str {
        self.pick("Uncategorized", "未分类")
    }

    pub fn chart_other(self) -> &'static str {
        self.pick("Other", "其他")
    }

    pub fn chart_empty_hint(self) -> &'static str {
        self.pick(
            "No visible data rows to chart. Adjust filters or add rows.",
            "当前视图暂无可统计的可见数据行，请调整筛选条件或新增行。",
        )
    }

    pub fn chart_no_group_col(self) -> &'static str {
        self.pick(
            "This table has no groupable column.",
            "当前表没有可用于分组的列。",
        )
    }

    pub fn chart_rows_summary(self, rows: usize, skipped: usize) -> String {
        if skipped > 0 {
            match self {
                Locale::En => format!("{rows} visible rows · {skipped} null/#ERR skipped"),
                Locale::ZhCn => format!("共 {rows} 条可见行 · 已忽略 {skipped} 条空值/#ERR"),
            }
        } else {
            match self {
                Locale::En => format!("{rows} visible rows"),
                Locale::ZhCn => format!("共 {rows} 条可见行"),
            }
        }
    }

    // -----------------------------------------------------------------------
    // P2-3: Welcome Screen, Starter Templates & Interactive Onboarding
    // -----------------------------------------------------------------------

    pub fn menu_welcome_templates(self) -> &'static str {
        self.pick("Welcome & Templates…", "欢迎页与模板库…")
    }

    pub fn menu_quick_start_guide(self) -> &'static str {
        self.pick("Quick Start Guide…", "上手引导…")
    }

    pub fn palette_act_open_welcome(self) -> &'static str {
        self.pick("Open Welcome & Templates", "打开欢迎页与模板库")
    }

    pub fn palette_act_start_onboarding(self) -> &'static str {
        self.pick("Start Quick Start Guide", "开始上手引导")
    }

    pub fn sidebar_btn_templates(self) -> &'static str {
        self.pick("Templates", "模板库")
    }

    pub fn welcome_title(self) -> &'static str {
        self.pick("Welcome to Teabloom", "欢迎使用 Teabloom")
    }

    pub fn welcome_subtitle(self) -> &'static str {
        self.pick(
            "Tree-structured database workspace with QuickJS formulas, Kanban, and Gantt views.",
            "融合树形数据库、QuickJS 公式、看板与甘特图的桌面工作区。",
        )
    }

    pub fn welcome_section_launch(self) -> &'static str {
        self.pick("Choose How to Start", "选择启动方式")
    }

    pub fn welcome_section_templates(self) -> &'static str {
        self.pick("Starter Templates", "开箱即用模板库")
    }

    pub fn welcome_templates_subtitle(self) -> &'static str {
        self.pick(
            "Create a ready-to-use table with sample hierarchy, QuickJS formulas, and recommended views.",
            "一键创建带树形示例数据、QuickJS 公式列与推荐视图的新表。",
        )
    }

    pub fn welcome_slot_pg_title(self) -> &'static str {
        self.pick("Connect PostgreSQL", "连接 PostgreSQL")
    }

    pub fn welcome_slot_pg_desc(self) -> &'static str {
        self.pick(
            "Connect to your PostgreSQL database with real-time sync, audit history, and MCP support.",
            "连接自有 PostgreSQL 数据库，开启实时同步、行级审计与 MCP 协作。",
        )
    }

    pub fn welcome_slot_pg_cta(self) -> &'static str {
        self.pick("Configure Database", "配置数据库连接")
    }

    pub fn welcome_slot_pg_connected_badge(self) -> &'static str {
        self.pick("Connected", "已连接")
    }

    pub fn welcome_slot_sqlite_title(self) -> &'static str {
        self.pick("Local File (SQLite)", "本地单机文件（SQLite）")
    }

    pub fn welcome_slot_sqlite_desc(self) -> &'static str {
        self.pick(
            "Zero-config single-file local workspace without running a database server.",
            "无需部署数据库服务，单文件开箱即用的纯本地工作区。",
        )
    }

    pub fn welcome_slot_coming_soon(self) -> &'static str {
        self.pick("Coming Soon", "即将推出")
    }

    pub fn welcome_slot_sqlite_cta(self) -> &'static str {
        self.pick("Use Local SQLite", "一键启用本地库")
    }

    pub fn welcome_slot_sqlite_active_cta(self) -> &'static str {
        self.pick("Continue with SQLite", "继续使用本地库")
    }

    pub fn welcome_slot_sqlite_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Failed to initialize local SQLite database: {err}"),
            Self::ZhCn => format!("初始化本地 SQLite 数据库失败：{err}"),
        }
    }

    pub fn welcome_slot_demo_title(self) -> &'static str {
        self.pick("Explore Demo Mode", "体验演示模式")
    }

    pub fn welcome_slot_demo_desc(self) -> &'static str {
        self.pick(
            "Try TreeGrid, QuickJS rollups, Kanban, and Gantt immediately in memory — no setup needed.",
            "无需配置数据库，立即在内存中体验树形表格、QuickJS 汇总公式与多视图。",
        )
    }

    pub fn welcome_slot_demo_cta(self) -> &'static str {
        self.pick("Start Demo & Guide", "进入演示并开始引导")
    }

    pub fn welcome_slot_demo_continue_cta(self) -> &'static str {
        self.pick("Continue Workspace", "进入当前工作区")
    }

    pub fn welcome_btn_use_template(self) -> &'static str {
        self.pick("Use Template", "使用此模板")
    }

    pub fn welcome_btn_creating_template(self) -> &'static str {
        self.pick("Creating…", "创建中…")
    }

    pub fn welcome_offline_templates_hint(self) -> &'static str {
        self.pick(
            "Offline read-only mode: reconnect PostgreSQL before creating a template table.",
            "当前为离线只读模式：请先重新连接 PostgreSQL 后再从模板创建新表。",
        )
    }

    pub fn welcome_footer_hint(self) -> &'static str {
        self.pick(
            "Reopen anytime via Teabloom menu, Command Palette, or Settings → General.",
            "可随时从应用菜单、命令面板或「设置 → 通用」重新打开欢迎页与引导。",
        )
    }

    pub fn welcome_btn_skip_close(self) -> &'static str {
        self.pick("Close", "关闭")
    }

    pub fn template_created_banner(self, display_name: &str, physical_name: &str) -> String {
        match self {
            Locale::En => format!("Created table \"{display_name}\" ({physical_name}) from template."),
            Locale::ZhCn => format!("已从模板创建表「{display_name}」（{physical_name}）。"),
        }
    }

    pub fn template_create_failed_banner(self, err: &str) -> String {
        match self {
            Locale::En => format!("Failed to create table from template: {err}"),
            Locale::ZhCn => format!("从模板创建表失败：{err}"),
        }
    }

    pub fn template_meta_counts(self, rows: usize, views: usize) -> String {
        match self {
            Locale::En => format!("{rows} sample rows · {views} views"),
            Locale::ZhCn => format!("{rows} 条示例行 · {views} 个视图"),
        }
    }

    // 4-step Interactive Onboarding Card
    pub fn onboarding_badge(self) -> &'static str {
        self.pick("Quick Start", "上手引导")
    }

    pub fn onboarding_step_counter(self, current: usize, total: usize) -> String {
        match self {
            Locale::En => format!("Step {current} of {total}"),
            Locale::ZhCn => format!("第 {current} / {total} 步"),
        }
    }

    pub fn onboarding_step1_title(self) -> &'static str {
        self.pick("1. Connection & Workspace", "1. 连接与工作区模式")
    }

    pub fn onboarding_step1_body_pg(self) -> &'static str {
        self.pick(
            "Connected to PostgreSQL! All edits sync in real time with full row audit history. You can check status or switch DB anytime in Settings → Database.",
            "已连接 PostgreSQL！所有修改均实时同步并记录行级审计历史。随时可在「设置 → 数据库」查看状态或切换连接。",
        )
    }

    pub fn onboarding_step1_body_demo(self) -> &'static str {
        self.pick(
            "You are in in-memory Demo Mode — feel free to edit, drag, and experiment safely. Connect PostgreSQL anytime in Settings → Database to persist your data.",
            "当前为内存演示模式，你可以放心编辑、拖拽和尝试公式。随时可在「设置 → 数据库」连接 PostgreSQL 持久化数据。",
        )
    }

    pub fn onboarding_step1_action_settings(self) -> &'static str {
        self.pick("Database Settings", "数据库设置")
    }

    pub fn onboarding_step2_title(self) -> &'static str {
        self.pick("2. TreeGrid Hierarchy & Drag", "2. 树形缩进与行拖拽")
    }

    pub fn onboarding_step2_body(self, is_macos: bool) -> &'static str {
        if is_macos {
            self.pick(
                "Press ⌘] / ⌘[ to indent or outdent rows, hover a row and click + to add a child, or drag the row number handle to reorder and nest items.",
                "按 ⌘] / ⌘[ 快速缩进或反缩进行，悬停数据行点击 + 快速添加子项，或拖动左侧行号抓手自由调整排序与父子归属。",
            )
        } else {
            self.pick(
                "Press Ctrl+] / Ctrl+[ to indent or outdent rows, hover a row and click + to add a child, or drag the row number handle to reorder and nest items.",
                "按 Ctrl+] / Ctrl+[ 快速缩进或反缩进行，悬停数据行点击 + 快速添加子项，或拖动左侧行号抓手自由调整排序与父子归属。",
            )
        }
    }

    pub fn onboarding_step3_title(self) -> &'static str {
        self.pick("3. QuickJS Formula Rollups", "3. QuickJS 公式列汇总")
    }

    pub fn onboarding_step3_body(self) -> &'static str {
        self.pick(
            "Formula columns evaluate sandboxed JavaScript with `row`, `children`, `parent`, and `descendants`. Toggle a child checkbox or number to watch parent rollups update live.",
            "公式列在安全沙箱中运行 JavaScript，原生提供 `row`、`children`、`parent` 与 `descendants`。试着勾选子项或修改数量，观察父级进度/货值实时汇总。",
        )
    }

    pub fn onboarding_step4_title(self) -> &'static str {
        self.pick("4. Multi-View & Command Palette", "4. 多视图与命令面板")
    }

    pub fn onboarding_step4_body(self, is_macos: bool) -> &'static str {
        if is_macos {
            self.pick(
                "Switch between TreeGrid, Flat Grid, Kanban, and Gantt from the view bar above. Press ⌘K anytime to jump across tables, views, rows, and actions.",
                "在顶部视图栏一键切换树形表、平铺表、看板与甘特图；随时按 ⌘K 呼出全局命令面板，极速跳转表、视图、数据行与所有功能。",
            )
        } else {
            self.pick(
                "Switch between TreeGrid, Flat Grid, Kanban, and Gantt from the view bar above. Press Ctrl+K anytime to jump across tables, views, rows, and actions.",
                "在顶部视图栏一键切换树形表、平铺表、看板与甘特图；随时按 Ctrl+K 呼出全局命令面板，极速跳转表、视图、数据行与所有功能。",
            )
        }
    }

    pub fn onboarding_btn_prev(self) -> &'static str {
        self.pick("Previous", "上一步")
    }

    pub fn onboarding_btn_next(self) -> &'static str {
        self.pick("Next", "下一步")
    }

    pub fn onboarding_btn_skip(self) -> &'static str {
        self.pick("Skip", "跳过")
    }

    pub fn onboarding_btn_done(self) -> &'static str {
        self.pick("Done", "完成引导")
    }

    pub fn settings_onboarding_heading(self) -> &'static str {
        self.pick("Welcome & Onboarding", "欢迎页与上手引导")
    }

    pub fn settings_onboarding_desc(self) -> &'static str {
        self.pick(
            "Reopen the Welcome & Starter Templates screen or replay the 4-step interactive Quick Start Guide.",
            "随时重新打开欢迎页与开箱模板库，或重播 4 步交互式上手引导。",
        )
    }

    pub fn settings_btn_open_welcome(self) -> &'static str {
        self.pick("Open Welcome & Templates", "打开欢迎页与模板库")
    }

    pub fn settings_btn_replay_guide(self) -> &'static str {
        self.pick("Replay Quick Start Guide", "重播上手引导")
    }

    // --- Object Storage (S3) & Attachments ---

    pub fn settings_nav_storage(self) -> &'static str {
        self.pick("Object Storage (S3)", "对象存储（S3）")
    }

    pub fn settings_storage_subtitle(self) -> &'static str {
        self.pick(
            "Configure optional S3-compatible object storage (AWS S3, Cloudflare R2, MinIO, RustFS, OSS) for image and file attachments.",
            "按需配置 S3 兼容对象存储（AWS S3、Cloudflare R2、MinIO、RustFS、阿里云 OSS），用于图片与文件附件上传和预览。",
        )
    }

    pub fn settings_storage_env_notice(self) -> &'static str {
        self.pick(
            "Managed by TEABLOOM_S3_* environment variables (read-only here). Unset those variables to edit via config.toml.",
            "当前由 TEABLOOM_S3_* 环境变量接管（此处仅只读展示）。如需改用 config.toml 配置，请先取消对应环境变量。",
        )
    }

    pub fn settings_storage_endpoint(self) -> &'static str {
        self.pick("Endpoint URL", "服务端点（Endpoint）")
    }

    pub fn settings_storage_region(self) -> &'static str {
        self.pick("Region", "区域（Region）")
    }

    pub fn settings_storage_bucket(self) -> &'static str {
        self.pick("Bucket", "存储桶（Bucket）")
    }

    pub fn settings_storage_prefix(self) -> &'static str {
        self.pick("Key Prefix (optional)", "路径前缀（可选）")
    }

    pub fn settings_storage_access_key(self) -> &'static str {
        self.pick("Access Key ID", "Access Key ID")
    }

    pub fn settings_storage_secret_key(self) -> &'static str {
        self.pick("Secret Access Key", "Secret Access Key")
    }

    pub fn settings_storage_path_style(self) -> &'static str {
        self.pick(
            "Use path-style URLs (recommended for MinIO / R2 / self-hosted S3)",
            "使用 Path-Style 路径风格（推荐 MinIO / R2 / 自建 S3 开启）",
        )
    }

    pub fn settings_storage_btn_save(self) -> &'static str {
        self.pick("Save Storage Config", "保存存储配置")
    }

    pub fn settings_storage_btn_test(self) -> &'static str {
        self.pick("Test Connection", "测试连接")
    }

    pub fn settings_storage_btn_testing(self) -> &'static str {
        self.pick("Testing…", "测试中…")
    }

    pub fn settings_storage_btn_clear(self) -> &'static str {
        self.pick("Clear Config", "清除配置")
    }

    pub fn settings_storage_saved(self) -> &'static str {
        self.pick(
            "Object storage configuration saved (0600).",
            "对象存储配置已安全保存（0600 权限）。",
        )
    }

    pub fn settings_storage_cleared(self) -> &'static str {
        self.pick(
            "Object storage configuration cleared.",
            "已清除对象存储配置。",
        )
    }

    pub fn settings_storage_test_ok(self) -> &'static str {
        self.pick(
            "Connection verified (HeadBucket succeeded).",
            "连接测试成功（HeadBucket 校验通过）。",
        )
    }

    pub fn settings_storage_security_hint(self) -> &'static str {
        self.pick(
            "Only https:// endpoints (and loopback http://localhost / 127.0.0.1) are allowed. Credentials are stored locally with 0600 permissions and never exported in MCP snippets.",
            "仅允许 https:// 端点及本地环回 http://localhost / 127.0.0.1；凭证以 0600 权限仅存本地，绝不写入 MCP 配置片段或日志。",
        )
    }

    pub fn attachment_upload_btn(self) -> &'static str {
        self.pick("Upload files…", "上传附件…")
    }

    pub fn attachment_uploading(self) -> &'static str {
        self.pick("Uploading…", "上传中…")
    }

    pub fn attachment_empty(self) -> &'static str {
        self.pick("No attachments", "暂无附件")
    }

    pub fn attachment_preview_btn(self) -> &'static str {
        self.pick("Preview", "预览")
    }

    pub fn attachment_download_btn(self) -> &'static str {
        self.pick("Download", "下载")
    }

    pub fn attachment_remove_btn(self) -> &'static str {
        self.pick("Remove", "移除")
    }

    pub fn attachment_open_settings_btn(self) -> &'static str {
        self.pick("Configure S3…", "去配置 S3…")
    }

    pub fn attachment_unconfigured_hint(self) -> &'static str {
        self.pick(
            "Configure S3 object storage in Settings to upload or download attachments.",
            "请先在「设置 → 对象存储（S3）」中完成配置后上传或下载附件。",
        )
    }

    pub fn attachment_demo_or_readonly_hint(self) -> &'static str {
        self.pick(
            "Uploads are disabled in Demo or offline read-only mode.",
            "演示模式或离线只读状态下已禁用附件上传。",
        )
    }

    pub fn attachment_svg_no_inline_hint(self) -> &'static str {
        self.pick(
            "SVG inline preview is disabled for security — download to inspect.",
            "出于安全策略禁止内联渲染 SVG，请下载后查看。",
        )
    }

    pub fn attachment_lightbox_close(self) -> &'static str {
        self.pick("Close (Esc)", "关闭 (Esc)")
    }

    pub fn attachment_uploaded_banner(self, count: usize) -> String {
        match self {
            Locale::En => format!("Uploaded {count} attachment(s)."),
            Locale::ZhCn => format!("已上传 {count} 个附件。"),
        }
    }

    pub fn attachment_downloaded_banner(self, filename: &str) -> String {
        match self {
            Locale::En => format!("Saved attachment `{filename}` (SHA-256 verified)."),
            Locale::ZhCn => format!("已安全保存附件「{filename}」（SHA-256 校验通过）。"),
        }
    }

    pub fn attachment_removed_banner(self, filename: &str) -> String {
        match self {
            Locale::En => format!("Removed attachment reference `{filename}` (Undo to restore)."),
            Locale::ZhCn => format!("已移除附件引用「{filename}」（可通过撤销恢复）。"),
        }
    }

    pub fn attachment_count_badge(self, count: usize) -> String {
        match self {
            Locale::En => format!("{count} files"),
            Locale::ZhCn => format!("{count} 个附件"),
        }
    }

    // ---- Multi-Workspace Profiles & Operator Audit Identity (P2-2a) ----

    pub fn settings_nav_workspaces(self) -> &'static str {
        self.pick("Workspaces", "工作区")
    }

    pub fn settings_workspaces_subtitle(self) -> &'static str {
        self.pick(
            "Manage multiple PostgreSQL workspace profiles, switch cleanly with isolated caches, and configure operator audit attribution.",
            "管理多个 PostgreSQL 工作区配置，独立缓存隔离切换，并配置行级审计操作人归因。",
        )
    }

    pub fn ws_switcher_demo_label(self) -> &'static str {
        self.pick("Demo Workspace", "演示工作区")
    }

    pub fn ws_switcher_env_badge(self) -> &'static str {
        self.pick("ENV Override", "环境变量覆盖中")
    }

    pub fn ws_switcher_env_notice(self) -> &'static str {
        self.pick(
            "DATABASE_URL env var is active. Select any saved workspace below to switch.",
            "当前由 DATABASE_URL 环境变量覆盖。点击下方任意已保存工作区即可切换。",
        )
    }

    pub fn ws_switcher_new(self) -> &'static str {
        self.pick("New Workspace...", "新建工作区…")
    }

    pub fn ws_switcher_manage(self) -> &'static str {
        self.pick("Manage Workspaces...", "管理工作区…")
    }

    pub fn ws_active_badge(self) -> &'static str {
        self.pick("Active", "当前活跃")
    }

    pub fn ws_kind_postgres(self) -> &'static str {
        self.pick("PostgreSQL", "PostgreSQL")
    }

    pub fn ws_actor_heading(self) -> &'static str {
        self.pick("Operator Identity (Audit Attribution)", "操作人身份（审计归因）")
    }

    pub fn ws_actor_desc(self) -> &'static str {
        self.pick(
            "Recorded in row audit history (Detail Card → History & MCP list_row_history). Leave blank to use default \"teabloom-app\". Individual workspaces can override this.",
            "写入行级变更审计历史（详情卡 → 历史与 MCP list_row_history）。留空默认使用 \"teabloom-app\"，也可在单个工作区中覆盖。",
        )
    }

    pub fn ws_actor_placeholder(self) -> &'static str {
        self.pick("e.g. Alice or Ops Lead (optional)", "例如：张三 或 运维负责人（可选）")
    }

    pub fn ws_actor_save_btn(self) -> &'static str {
        self.pick("Save Identity", "保存身份")
    }

    pub fn ws_actor_saved_notice(self, actor: Option<&str>) -> String {
        match actor {
            Some(name) => match self {
                Self::En => format!("Operator identity saved: {name} (desktop)."),
                Self::ZhCn => format!("操作人身份已保存：{name} (desktop)。"),
            },
            None => self
                .pick(
                    "Operator identity cleared (reverted to default \"teabloom-app\").",
                    "操作人身份已清空（恢复默认 \"teabloom-app\"）。",
                )
                .to_string(),
        }
    }

    pub fn ws_profiles_heading(self) -> &'static str {
        self.pick("Workspace Profiles", "工作区配置列表")
    }

    pub fn ws_profiles_empty(self) -> &'static str {
        self.pick(
            "No saved workspaces yet. Create one below to connect to PostgreSQL.",
            "尚无已保存的工作区配置，请在下方新建 PostgreSQL 工作区。",
        )
    }

    pub fn ws_btn_add_new(self) -> &'static str {
        self.pick("Add Workspace", "新建工作区")
    }

    pub fn ws_btn_switch(self) -> &'static str {
        self.pick("Switch", "切换")
    }

    pub fn ws_btn_edit(self) -> &'static str {
        self.pick("Edit", "编辑")
    }

    pub fn ws_btn_delete(self) -> &'static str {
        self.pick("Remove", "移除")
    }

    pub fn ws_delete_confirm_title(self, name: &str) -> String {
        match self {
            Self::En => format!("Remove workspace profile \"{name}\"?"),
            Self::ZhCn => format!("确认移除工作区配置「{name}」？"),
        }
    }

    pub fn ws_delete_confirm_note(self) -> &'static str {
        self.pick(
            "This only removes the local profile from config.toml. It will NOT drop or modify the remote PostgreSQL database.",
            "此操作仅移除本地 config.toml 中的配置项，绝不会删除或修改远程 PostgreSQL 数据库。",
        )
    }

    pub fn ws_delete_confirm_btn(self) -> &'static str {
        self.pick("Confirm Remove", "确认移除")
    }

    pub fn ws_form_create_title(self) -> &'static str {
        self.pick("New Workspace Profile", "新建工作区配置")
    }

    pub fn ws_form_edit_title(self, name: &str) -> String {
        match self {
            Self::En => format!("Edit Workspace: {name}"),
            Self::ZhCn => format!("编辑工作区：{name}"),
        }
    }

    pub fn ws_field_name(self) -> &'static str {
        self.pick("Workspace Name", "工作区名称")
    }

    pub fn ws_field_name_placeholder(self) -> &'static str {
        self.pick("e.g. Personal, Warehouse, Staging", "例如：个人、仓储、预发环境")
    }

    pub fn ws_field_url(self) -> &'static str {
        self.pick("PostgreSQL Connection URL", "PostgreSQL 连接串")
    }

    pub fn ws_field_actor(self) -> &'static str {
        self.pick("Workspace Operator Name (Optional)", "工作区操作人标识（可选）")
    }

    pub fn ws_field_actor_placeholder(self) -> &'static str {
        self.pick("Override global operator name for this workspace", "留空则继承全局操作人标识")
    }

    pub fn ws_btn_test_connection(self) -> &'static str {
        self.pick("Test Connection", "测试连接")
    }

    pub fn ws_btn_save(self) -> &'static str {
        self.pick("Save", "保存")
    }

    pub fn ws_btn_save_and_switch(self) -> &'static str {
        self.pick("Save & Switch", "保存并切换")
    }

    pub fn ws_test_ok(self) -> &'static str {
        self.pick("Connection succeeded!", "连接测试成功！")
    }

    pub fn ws_saved_notice(self, name: &str) -> String {
        match self {
            Self::En => format!("Workspace \"{name}\" saved."),
            Self::ZhCn => format!("工作区「{name}」已保存。"),
        }
    }

    pub fn ws_deleted_notice(self, name: &str) -> String {
        match self {
            Self::En => format!("Removed local workspace profile \"{name}\" (remote database untouched)."),
            Self::ZhCn => format!("已移除本地工作区配置「{name}」（远程数据库未受影响）。"),
        }
    }

    pub fn ws_switched_banner(self, name: &str) -> String {
        match self {
            Self::En => format!("Switched to workspace \"{name}\"."),
            Self::ZhCn => format!("已切换至工作区「{name}」。"),
        }
    }

    pub fn palette_cat_workspaces(self) -> &'static str {
        self.pick("Workspaces", "工作区")
    }

    pub fn palette_act_manage_workspaces(self) -> &'static str {
        self.pick("Manage Workspaces", "管理工作区")
    }

    pub fn palette_act_new_workspace(self) -> &'static str {
        self.pick("New Workspace", "新建工作区")
    }

    // -----------------------------------------------------------------------
    // gpui-shell Plugins (P2-5b)
    // -----------------------------------------------------------------------

    pub fn settings_nav_plugins(self) -> &'static str {
        self.pick("Plugins", "插件扩展")
    }

    pub fn settings_plugins_subtitle(self) -> &'static str {
        self.pick(
            "Sandboxed local QuickJS widgets powered by gpui-shell (read-only data API, disabled by default).",
            "基于 gpui-shell 的本地 QuickJS 沙箱小组件（仅只读数据接口，默认禁用需手动开启）。",
        )
    }

    pub fn settings_plugins_dir_label(self) -> &'static str {
        self.pick("Plugins directory", "插件目录")
    }

    pub fn settings_plugins_btn_open_dir(self) -> &'static str {
        self.pick("Open Folder", "打开目录")
    }

    pub fn settings_plugins_btn_rescan(self) -> &'static str {
        self.pick("Rescan", "重新扫描")
    }

    pub fn settings_plugins_sandbox_note(self) -> &'static str {
        self.pick(
            "Security Policy (1A): System filesystem, subprocess, network, clipboard, and remote Git dependencies are blocked. Plugins may only call Teabloom's read-only data API (and optional private storage).",
            "安全策略（1A）：禁止访问系统文件、子进程、网络、剪贴板与远程 Git 依赖。插件仅可调用 Teabloom 只读数据接口（及可选插件私有存储）。",
        )
    }

    pub fn settings_plugins_empty_title(self) -> &'static str {
        self.pick("No local plugins discovered", "未发现本地插件")
    }

    pub fn settings_plugins_empty_hint(self) -> &'static str {
        self.pick(
            "Copy a plugin folder containing gpui-shell.json and main.js into the plugins directory (for example plugins/examples/row-inspector), then click Rescan.",
            "将包含 gpui-shell.json 与 main.js 的插件目录放入插件目录（例如仓库自带的 plugins/examples/row-inspector），然后点击「重新扫描」。",
        )
    }

    pub fn settings_plugins_perm_readonly(self) -> &'static str {
        self.pick("Read-only Teabloom API", "仅 Teabloom 只读数据")
    }

    pub fn settings_plugins_perm_storage(self) -> &'static str {
        self.pick("Private Storage", "私有存储")
    }

    pub fn settings_plugins_status_enabled(self) -> &'static str {
        self.pick("Enabled", "已启用")
    }

    pub fn settings_plugins_status_disabled(self) -> &'static str {
        self.pick("Disabled", "已禁用")
    }

    pub fn settings_plugins_status_blocked(self) -> &'static str {
        self.pick("Blocked by Policy", "策略已拦截")
    }

    pub fn settings_plugins_status_invalid(self) -> &'static str {
        self.pick("Invalid Manifest", "清单无效")
    }

    pub fn settings_plugins_btn_enable(self) -> &'static str {
        self.pick("Enable", "启用")
    }

    pub fn settings_plugins_btn_disable(self) -> &'static str {
        self.pick("Disable", "禁用")
    }

    pub fn settings_plugins_btn_open_panel(self) -> &'static str {
        self.pick("Open Panel", "打开面板")
    }

    pub fn settings_plugins_btn_reload(self) -> &'static str {
        self.pick("Reload", "重载")
    }

    pub fn settings_plugins_blocked_detail(self, violations: &str) -> String {
        match self {
            Locale::En => format!("Disallowed capabilities or dependencies: {violations}"),
            Locale::ZhCn => format!("声明了不允许的系统权限或远程依赖：{violations}"),
        }
    }

    pub fn settings_plugins_rescanned(self, count: usize) -> String {
        match self {
            Locale::En => format!("Scanned plugins directory: {count} plugin(s) found."),
            Locale::ZhCn => format!("已重新扫描插件目录：共发现 {count} 个插件。"),
        }
    }

    pub fn settings_plugins_reloaded(self, name: &str) -> String {
        match self {
            Locale::En => format!("Reloaded plugin \"{name}\"."),
            Locale::ZhCn => format!("已重载插件「{name}」。"),
        }
    }

    pub fn settings_plugins_reload_failed(self, name: &str, err: &str) -> String {
        match self {
            Locale::En => format!("Failed to reload \"{name}\": {err}"),
            Locale::ZhCn => format!("重载插件「{name}」失败：{err}"),
        }
    }

    pub fn settings_plugins_dir_opened(self, path: &str) -> String {
        match self {
            Locale::En => format!("Opened plugins folder: {path}"),
            Locale::ZhCn => format!("已打开插件目录：{path}"),
        }
    }

    pub fn settings_plugins_dir_open_failed(self, err: &str) -> String {
        match self {
            Locale::En => format!("Could not open plugins folder: {err}"),
            Locale::ZhCn => format!("无法打开插件目录：{err}"),
        }
    }

    pub fn plugin_error_title(self, name: &str) -> String {
        match self {
            Locale::En => format!("Plugin \"{name}\" encountered an error"),
            Locale::ZhCn => format!("插件「{name}」运行出错"),
        }
    }

    pub fn plugin_error_hint(self) -> &'static str {
        self.pick(
            "Fault isolated: your table data and built-in panels are unaffected. Fix the script and reload.",
            "故障已隔离：主表格与内置面板不受影响。修复脚本后点击下方按钮重新加载。",
        )
    }

    pub fn plugin_btn_reload(self) -> &'static str {
        self.pick("Reload Plugin", "重新加载插件")
    }

    pub fn plugin_not_loaded(self) -> &'static str {
        self.pick("Plugin is not loaded.", "插件尚未加载。")
    }

    pub fn status_toggle_plugin_panel(self, name: &str) -> String {
        match self {
            Locale::En => format!("Toggle plugin panel: {name}"),
            Locale::ZhCn => format!("开关插件面板：{name}"),
        }
    }

    // -----------------------------------------------------------------------
    // In-App Changelog (P0)
    // -----------------------------------------------------------------------

    pub fn btn_view_changelog(self) -> &'static str {
        self.pick("View Changelog", "查看更新日志")
    }

    pub fn palette_act_open_changelog(self) -> &'static str {
        self.pick("View Changelog", "查看更新日志")
    }

    pub fn sidebar_version_changelog_tooltip(self) -> &'static str {
        self.pick("View Changelog", "查看更新日志")
    }

    pub fn changelog_title(self) -> &'static str {
        self.pick("Changelog", "更新日志")
    }

    pub fn changelog_unreleased(self) -> &'static str {
        self.pick("Unreleased", "未发布")
    }

    pub fn changelog_unreleased_badge(self) -> &'static str {
        self.pick("In Development", "开发中")
    }

    pub fn changelog_category_added(self) -> &'static str {
        self.pick("Added", "新增")
    }

    pub fn changelog_category_changed(self) -> &'static str {
        self.pick("Changed", "变更")
    }

    pub fn changelog_category_fixed(self) -> &'static str {
        self.pick("Fixed", "修复")
    }

    pub fn changelog_category_deprecated(self) -> &'static str {
        self.pick("Deprecated", "已弃用")
    }

    pub fn changelog_category_removed(self) -> &'static str {
        self.pick("Removed", "已移除")
    }

    pub fn changelog_category_security(self) -> &'static str {
        self.pick("Security", "安全")
    }

    pub fn changelog_category_other(self) -> &'static str {
        self.pick("Other", "其他")
    }

    pub fn changelog_github_releases(self) -> &'static str {
        self.pick("GitHub Releases", "GitHub Releases")
    }

    pub fn changelog_empty(self) -> &'static str {
        self.pick("No changelog entries found.", "暂无更新日志内容。")
    }

    // ---- Markdown Text Column & Focus Modal ----

    pub fn field_enable_markdown(self) -> &'static str {
        self.pick("Enable Markdown", "启用 Markdown 富文本")
    }

    pub fn field_enable_markdown_hint(self) -> &'static str {
        self.pick(
            "Live WYSIWYG editor in Detail Card & Focus Modal; cell shows clean preview.",
            "在详情卡与放大弹窗中启用所见即所得编辑，单元格展示单行干净预览。",
        )
    }

    pub fn markdown_expand_btn(self) -> &'static str {
        self.pick("Expand", "放大写作")
    }

    pub fn markdown_expand_tooltip(self) -> &'static str {
        self.pick("Open Markdown focus editor", "打开放大写作弹窗")
    }

    pub fn markdown_mode_wysiwyg(self) -> &'static str {
        self.pick("WYSIWYG", "所见即所得")
    }

    pub fn markdown_mode_source(self) -> &'static str {
        self.pick("Source", "纯源码")
    }

    pub fn markdown_status_saved(self) -> &'static str {
        self.pick("Saved", "已保存")
    }

    pub fn markdown_status_unsaved(self) -> &'static str {
        self.pick("Unsaved…", "编辑中…")
    }

    pub fn markdown_status_readonly(self) -> &'static str {
        self.pick("Read-only", "只读")
    }

    pub fn markdown_editor_placeholder(self) -> &'static str {
        self.pick(
            "Write Markdown… (# Heading, **bold**, - [ ] task)",
            "输入 Markdown…（# 标题、**粗体**、- [ ] 任务）",
        )
    }

    pub fn markdown_modal_esc_hint(self) -> &'static str {
        self.pick("Esc to save & close", "按 Esc 自动保存并关闭")
    }

    // ---- Web WASM Login, Clipboard & Remote Status ----

    pub fn banner_clipboard_unavailable(self) -> &'static str {
        self.pick(
            "Clipboard access requires HTTPS or localhost in the browser.",
            "浏览器剪贴板仅在 HTTPS 或 localhost 环境下可用。",
        )
    }

    pub fn banner_clipboard_denied(self) -> &'static str {
        self.pick(
            "Clipboard read permission was denied by the browser.",
            "浏览器拒绝了剪贴板读取权限，请在站点权限中允许后重试。",
        )
    }

    pub fn banner_clipboard_unsupported(self) -> &'static str {
        self.pick(
            "Clipboard does not contain readable plain text.",
            "剪贴板中不包含可读取的纯文本内容。",
        )
    }

    #[allow(dead_code)]
    pub fn web_login_title(self) -> &'static str {
        self.pick("Sign in to Teabloom", "登录 Teabloom")
    }

    #[allow(dead_code)]
    pub fn web_login_subtitle(self) -> &'static str {
        self.pick(
            "Enter your workspace password to connect to this Teabloom server.",
            "请输入管理员口令以连接当前 Teabloom 服务。",
        )
    }

    #[allow(dead_code)]
    pub fn web_login_password_placeholder(self) -> &'static str {
        self.pick("Password", "请输入口令")
    }

    #[allow(dead_code)]
    pub fn web_login_submit(self) -> &'static str {
        self.pick("Sign In", "登录")
    }

    #[allow(dead_code)]
    pub fn web_login_submitting(self) -> &'static str {
        self.pick("Signing in…", "正在登录…")
    }

    #[allow(dead_code)]
    pub fn web_login_error_invalid(self) -> &'static str {
        self.pick("Invalid password. Please try again.", "口令错误，请重试。")
    }

    #[allow(dead_code)]
    pub fn web_login_error_rate_limited(self) -> &'static str {
        self.pick(
            "Too many login attempts. Please wait a moment and retry.",
            "登录尝试过于频繁，请稍后再试。",
        )
    }

    #[allow(dead_code)]
    pub fn web_login_error_network(self, detail: &str) -> String {
        match self {
            Self::En => format!("Unable to reach Teabloom server: {detail}"),
            Self::ZhCn => format!("无法连接 Teabloom 服务：{detail}"),
        }
    }

    #[allow(dead_code)]
    pub fn web_logout_btn(self) -> &'static str {
        self.pick("Sign Out", "退出登录")
    }

    #[allow(dead_code)]
    pub fn status_web_remote(self) -> &'static str {
        self.pick("Teabloom Server", "Teabloom 服务")
    }

    #[allow(dead_code)]
    pub fn web_attachment_download_started(self, name: &str) -> String {
        match self {
            Self::En => format!("Download started for {name}"),
            Self::ZhCn => format!("已开始下载 {name}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_usize_inserts_thousands_separators() {
        assert_eq!(format_usize(0), "0");
        assert_eq!(format_usize(504), "504");
        assert_eq!(format_usize(1000), "1,000");
        assert_eq!(format_usize(10000), "10,000");
        assert_eq!(format_usize(1234567), "1,234,567");
    }

    #[test]
    fn locale_preference_parses_config_tags() {
        assert_eq!(
            LocalePreference::from_config_str(Some("zh-CN")),
            LocalePreference::ZhCn
        );
        assert_eq!(
            LocalePreference::from_config_str(Some("en")),
            LocalePreference::En
        );
        assert_eq!(
            LocalePreference::from_config_str(Some("system")),
            LocalePreference::System
        );
        assert_eq!(
            LocalePreference::from_config_str(None),
            LocalePreference::System
        );
    }

    #[test]
    fn import_error_formatting_is_localized_in_en_and_zh() {
        let kinds = [
            ImportErrorKind::FileTooLarge,
            ImportErrorKind::RowLimitExceeded,
            ImportErrorKind::CellLimitExceeded,
            ImportErrorKind::InvalidUtf8,
            ImportErrorKind::ParseSyntax,
            ImportErrorKind::EmptyFile,
            ImportErrorKind::DuplicateTargetMapping,
            ImportErrorKind::ReadOnlyOrReservedTarget,
            ImportErrorKind::AllTargetColumnsReadOnly,
            ImportErrorKind::NoMappedColumns,
            ImportErrorKind::MissingHierarchyColumn,
            ImportErrorKind::InvalidCellValue,
            ImportErrorKind::InvalidSourceId,
            ImportErrorKind::DuplicateSourceId,
            ImportErrorKind::DanglingParentId,
            ImportErrorKind::HierarchyCycle,
        ];
        for kind in kinds {
            let err = ImportRowError {
                kind,
                source_line: Some(7),
                column: Some("status".into()),
                raw_value: Some("BadVal".into()),
                expected: Some("Todo, Done".into()),
                message: "invalid value".into(),
            };
            let en = Locale::En.format_import_error(&err);
            let zh = Locale::ZhCn.format_import_error(&err);
            assert!(en.contains("Line 7"), "missing EN line prefix: {en}");
            assert!(zh.contains("第 7 行"), "missing ZH line prefix: {zh}");
            assert_ne!(en, zh, "EN and ZH should differ for {kind:?}");
        }
    }

    #[test]
    fn update_error_formatting_is_localized_in_en_and_zh() {
        let kinds = [
            UpdateErrorKind::OfflineOrDns,
            UpdateErrorKind::Timeout,
            UpdateErrorKind::RateLimited,
            UpdateErrorKind::HttpStatus,
            UpdateErrorKind::UntrustedUrl,
            UpdateErrorKind::InvalidManifest,
            UpdateErrorKind::ChecksumMismatch,
            UpdateErrorKind::ArchiveExtractionFailed,
            UpdateErrorKind::InvalidAppBundle,
            UpdateErrorKind::Cancelled,
            UpdateErrorKind::PermissionDenied,
            UpdateErrorKind::InstallLaunchFailed,
            UpdateErrorKind::Io,
        ];
        for kind in kinds {
            let en = Locale::En.format_update_error(kind, Some(404));
            let zh = Locale::ZhCn.format_update_error(kind, Some(404));
            assert!(!en.is_empty(), "empty EN message for {kind:?}");
            assert!(!zh.is_empty(), "empty ZH message for {kind:?}");
            assert_ne!(en, zh, "EN and ZH should differ for {kind:?}");
        }
    }

    #[test]
    fn filter_and_group_labels_are_localized_in_en_and_zh() {
        let ops = [
            FilterOp::Eq,
            FilterOp::Ne,
            FilterOp::Contains,
            FilterOp::Gt,
            FilterOp::Gte,
            FilterOp::Lt,
            FilterOp::Lte,
            FilterOp::Between,
            FilterOp::IsTrue,
            FilterOp::IsFalse,
            FilterOp::IsEmpty,
            FilterOp::IsNotEmpty,
        ];
        for op in ops {
            let en = Locale::En.filter_op_label(op);
            let zh = Locale::ZhCn.filter_op_label(op);
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
        for agg in [
            GroupAggOp::None,
            GroupAggOp::CountNonEmpty,
            GroupAggOp::Sum,
            GroupAggOp::Avg,
        ] {
            assert_ne!(Locale::En.group_agg_label(agg), Locale::ZhCn.group_agg_label(agg));
        }
        assert_ne!(
            Locale::En.tooltip_add_child_item(),
            Locale::ZhCn.tooltip_add_child_item()
        );
        assert_ne!(
            Locale::En.banner_switched_to_manual_order(),
            Locale::ZhCn.banner_switched_to_manual_order()
        );
        assert_ne!(
            Locale::En.ctx_show_row_numbers(),
            Locale::ZhCn.ctx_show_row_numbers()
        );
        assert_ne!(
            Locale::En.row_drag_badge_set_as_child(),
            Locale::ZhCn.row_drag_badge_set_as_child()
        );
        assert_ne!(
            Locale::En.row_drag_badge_top_level(),
            Locale::ZhCn.row_drag_badge_top_level()
        );
        assert_ne!(
            Locale::En.row_drag_badge_blocked_cycle(),
            Locale::ZhCn.row_drag_badge_blocked_cycle()
        );
        assert_ne!(
            Locale::En.row_drag_badge_blocked_cross_group(),
            Locale::ZhCn.row_drag_badge_blocked_cross_group()
        );
        assert_ne!(
            Locale::En.row_drag_badge_blocked_sort(),
            Locale::ZhCn.row_drag_badge_blocked_sort()
        );
        assert_ne!(
            Locale::En.banner_sort_active_reorder_blocked(),
            Locale::ZhCn.banner_sort_active_reorder_blocked()
        );
        assert_ne!(
            Locale::En.row_drag_ghost_multi_rows(3),
            Locale::ZhCn.row_drag_ghost_multi_rows(3)
        );
        assert_ne!(
            Locale::En.banner_child_created_hidden_by_filter(),
            Locale::ZhCn.banner_child_created_hidden_by_filter()
        );
        assert_ne!(
            Locale::En.date_picker_weekdays(),
            Locale::ZhCn.date_picker_weekdays()
        );
        assert_ne!(
            Locale::En.date_picker_today(),
            Locale::ZhCn.date_picker_today()
        );
        assert_ne!(
            Locale::En.date_picker_clear(),
            Locale::ZhCn.date_picker_clear()
        );
        assert_ne!(
            Locale::En.date_picker_month_year(2026, 2),
            Locale::ZhCn.date_picker_month_year(2026, 2)
        );
        assert_ne!(
            Locale::En.date_picker_year_label(2026),
            Locale::ZhCn.date_picker_year_label(2026)
        );
    }

    #[test]
    fn built_in_widget_labels_are_localized_in_en_and_zh() {
        let pairs: Vec<(&str, &str)> = vec![
            (Locale::En.panel_chart_title(), Locale::ZhCn.panel_chart_title()),
            (
                Locale::En.status_toggle_chart_panel(),
                Locale::ZhCn.status_toggle_chart_panel(),
            ),
            (Locale::En.chart_metric_count(), Locale::ZhCn.chart_metric_count()),
            (Locale::En.chart_metric_sum(), Locale::ZhCn.chart_metric_sum()),
            (Locale::En.chart_metric_avg(), Locale::ZhCn.chart_metric_avg()),
            (Locale::En.chart_uncategorized(), Locale::ZhCn.chart_uncategorized()),
            (Locale::En.chart_other(), Locale::ZhCn.chart_other()),
        ];
        for (en, zh) in pairs {
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
    }

    #[test]
    fn welcome_templates_and_onboarding_labels_are_localized_in_en_and_zh() {
        let pairs: Vec<(&str, &str)> = vec![
            (
                Locale::En.menu_welcome_templates(),
                Locale::ZhCn.menu_welcome_templates(),
            ),
            (
                Locale::En.menu_quick_start_guide(),
                Locale::ZhCn.menu_quick_start_guide(),
            ),
            (
                Locale::En.palette_act_open_welcome(),
                Locale::ZhCn.palette_act_open_welcome(),
            ),
            (
                Locale::En.palette_act_start_onboarding(),
                Locale::ZhCn.palette_act_start_onboarding(),
            ),
            (
                Locale::En.sidebar_btn_templates(),
                Locale::ZhCn.sidebar_btn_templates(),
            ),
            (Locale::En.welcome_title(), Locale::ZhCn.welcome_title()),
            (
                Locale::En.welcome_slot_pg_title(),
                Locale::ZhCn.welcome_slot_pg_title(),
            ),
            (
                Locale::En.welcome_slot_sqlite_title(),
                Locale::ZhCn.welcome_slot_sqlite_title(),
            ),
            (
                Locale::En.welcome_slot_coming_soon(),
                Locale::ZhCn.welcome_slot_coming_soon(),
            ),
            (
                Locale::En.welcome_slot_demo_title(),
                Locale::ZhCn.welcome_slot_demo_title(),
            ),
            (
                Locale::En.onboarding_step1_title(),
                Locale::ZhCn.onboarding_step1_title(),
            ),
            (
                Locale::En.onboarding_step2_body(true),
                Locale::ZhCn.onboarding_step2_body(true),
            ),
            (
                Locale::En.onboarding_step2_body(false),
                Locale::ZhCn.onboarding_step2_body(false),
            ),
            (
                Locale::En.onboarding_step3_title(),
                Locale::ZhCn.onboarding_step3_title(),
            ),
            (
                Locale::En.onboarding_step4_body(false),
                Locale::ZhCn.onboarding_step4_body(false),
            ),
            (
                Locale::En.settings_onboarding_heading(),
                Locale::ZhCn.settings_onboarding_heading(),
            ),
            (
                Locale::En.settings_nav_storage(),
                Locale::ZhCn.settings_nav_storage(),
            ),
            (
                Locale::En.settings_storage_subtitle(),
                Locale::ZhCn.settings_storage_subtitle(),
            ),
            (
                Locale::En.settings_storage_env_notice(),
                Locale::ZhCn.settings_storage_env_notice(),
            ),
            (
                Locale::En.settings_storage_security_hint(),
                Locale::ZhCn.settings_storage_security_hint(),
            ),
            (
                Locale::En.attachment_upload_btn(),
                Locale::ZhCn.attachment_upload_btn(),
            ),
            (
                Locale::En.attachment_unconfigured_hint(),
                Locale::ZhCn.attachment_unconfigured_hint(),
            ),
            (
                Locale::En.attachment_svg_no_inline_hint(),
                Locale::ZhCn.attachment_svg_no_inline_hint(),
            ),
            (
                Locale::En.col_type_label(ColType::Attachment),
                Locale::ZhCn.col_type_label(ColType::Attachment),
            ),
        ];
        for (en, zh) in pairs {
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
    }

    #[test]
    fn sqlite_backend_labels_are_localized_in_en_and_zh() {
        let pairs: Vec<(&str, &str)> = vec![
            (Locale::En.status_sqlite_local(), Locale::ZhCn.status_sqlite_local()),
            (Locale::En.settings_db_mode_label(), Locale::ZhCn.settings_db_mode_label()),
            (Locale::En.settings_db_mode_sqlite(), Locale::ZhCn.settings_db_mode_sqlite()),
            (
                Locale::En.settings_sqlite_path_label(),
                Locale::ZhCn.settings_sqlite_path_label(),
            ),
            (
                Locale::En.settings_sqlite_reset_default(),
                Locale::ZhCn.settings_sqlite_reset_default(),
            ),
            (
                Locale::En.welcome_slot_sqlite_cta(),
                Locale::ZhCn.welcome_slot_sqlite_cta(),
            ),
            (
                Locale::En.welcome_slot_sqlite_active_cta(),
                Locale::ZhCn.welcome_slot_sqlite_active_cta(),
            ),
        ];
        for (en, zh) in pairs {
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
        assert_ne!(
            Locale::En.settings_sqlite_status_connected("workspace.db"),
            Locale::ZhCn.settings_sqlite_status_connected("workspace.db")
        );
        assert_ne!(
            Locale::En.settings_sqlite_hint("/tmp/config.toml"),
            Locale::ZhCn.settings_sqlite_hint("/tmp/config.toml")
        );
        assert_ne!(
            Locale::En.welcome_slot_sqlite_failed("err"),
            Locale::ZhCn.welcome_slot_sqlite_failed("err")
        );
    }

    #[test]
    fn multi_workspace_and_actor_labels_are_localized_in_en_and_zh() {
        let pairs: Vec<(&str, &str)> = vec![
            (
                Locale::En.settings_nav_workspaces(),
                Locale::ZhCn.settings_nav_workspaces(),
            ),
            (
                Locale::En.settings_workspaces_subtitle(),
                Locale::ZhCn.settings_workspaces_subtitle(),
            ),
            (
                Locale::En.ws_switcher_demo_label(),
                Locale::ZhCn.ws_switcher_demo_label(),
            ),
            (
                Locale::En.ws_switcher_env_badge(),
                Locale::ZhCn.ws_switcher_env_badge(),
            ),
            (
                Locale::En.ws_switcher_new(),
                Locale::ZhCn.ws_switcher_new(),
            ),
            (
                Locale::En.ws_switcher_manage(),
                Locale::ZhCn.ws_switcher_manage(),
            ),
            (Locale::En.ws_actor_heading(), Locale::ZhCn.ws_actor_heading()),
            (
                Locale::En.ws_delete_confirm_note(),
                Locale::ZhCn.ws_delete_confirm_note(),
            ),
            (
                Locale::En.palette_cat_workspaces(),
                Locale::ZhCn.palette_cat_workspaces(),
            ),
            (
                Locale::En.palette_act_manage_workspaces(),
                Locale::ZhCn.palette_act_manage_workspaces(),
            ),
            (
                Locale::En.palette_act_new_workspace(),
                Locale::ZhCn.palette_act_new_workspace(),
            ),
        ];
        for (en, zh) in pairs {
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
    }

    #[test]
    fn plugin_host_labels_are_localized_in_en_and_zh() {
        let pairs: Vec<(&str, &str)> = vec![
            (Locale::En.settings_nav_plugins(), Locale::ZhCn.settings_nav_plugins()),
            (
                Locale::En.settings_plugins_subtitle(),
                Locale::ZhCn.settings_plugins_subtitle(),
            ),
            (
                Locale::En.settings_plugins_sandbox_note(),
                Locale::ZhCn.settings_plugins_sandbox_note(),
            ),
            (
                Locale::En.settings_plugins_btn_open_dir(),
                Locale::ZhCn.settings_plugins_btn_open_dir(),
            ),
            (
                Locale::En.settings_plugins_btn_rescan(),
                Locale::ZhCn.settings_plugins_btn_rescan(),
            ),
            (
                Locale::En.settings_plugins_status_blocked(),
                Locale::ZhCn.settings_plugins_status_blocked(),
            ),
            (Locale::En.plugin_error_hint(), Locale::ZhCn.plugin_error_hint()),
            (Locale::En.plugin_btn_reload(), Locale::ZhCn.plugin_btn_reload()),
        ];
        for (en, zh) in pairs {
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
        assert_ne!(
            Locale::En.plugin_error_title("Demo"),
            Locale::ZhCn.plugin_error_title("Demo")
        );
        assert_ne!(
            Locale::En.settings_plugins_rescanned(2),
            Locale::ZhCn.settings_plugins_rescanned(2)
        );
    }

    #[test]
    fn lock_view_labels_are_localized_in_en_and_zh() {
        let pairs: Vec<(&str, &str)> = vec![
            (Locale::En.menu_lock_view(), Locale::ZhCn.menu_lock_view()),
            (Locale::En.menu_unlock_view(), Locale::ZhCn.menu_unlock_view()),
            (
                Locale::En.menu_toggle_lock_view(),
                Locale::ZhCn.menu_toggle_lock_view(),
            ),
            (Locale::En.btn_lock_view(), Locale::ZhCn.btn_lock_view()),
            (Locale::En.btn_view_locked(), Locale::ZhCn.btn_view_locked()),
            (
                Locale::En.tooltip_view_locked(),
                Locale::ZhCn.tooltip_view_locked(),
            ),
            (
                Locale::En.tooltip_lock_view(),
                Locale::ZhCn.tooltip_lock_view(),
            ),
            (
                Locale::En.tooltip_unlock_view(),
                Locale::ZhCn.tooltip_unlock_view(),
            ),
            (
                Locale::En.banner_view_locked_sort_drag(),
                Locale::ZhCn.banner_view_locked_sort_drag(),
            ),
            (
                Locale::En.banner_view_locked_jump_filter(),
                Locale::ZhCn.banner_view_locked_jump_filter(),
            ),
            (
                Locale::En.palette_act_lock_view(),
                Locale::ZhCn.palette_act_lock_view(),
            ),
            (
                Locale::En.palette_act_unlock_view(),
                Locale::ZhCn.palette_act_unlock_view(),
            ),
            (
                Locale::En.palette_disabled_view_locked(),
                Locale::ZhCn.palette_disabled_view_locked(),
            ),
        ];
        for (en, zh) in pairs {
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
        assert_eq!(
            Locale::En.tooltip_view_locked(),
            "View is locked. Unlock to edit view settings."
        );
        assert_eq!(Locale::ZhCn.tooltip_view_locked(), "视图已锁定，请先解锁");
    }

    #[test]
    fn duplicate_view_labels_are_localized_in_en_and_zh() {
        let pairs: Vec<(&str, &str)> = vec![
            (
                Locale::En.menu_duplicate_view(),
                Locale::ZhCn.menu_duplicate_view(),
            ),
            (
                Locale::En.view_copy_suffix(),
                Locale::ZhCn.view_copy_suffix(),
            ),
            (
                Locale::En.palette_act_duplicate_view(),
                Locale::ZhCn.palette_act_duplicate_view(),
            ),
        ];
        for (en, zh) in pairs {
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
        let en_ok = Locale::En.banner_view_duplicated("Sprint Copy");
        let zh_ok = Locale::ZhCn.banner_view_duplicated("Sprint 副本");
        assert!(en_ok.contains("Sprint Copy"));
        assert!(zh_ok.contains("Sprint 副本"));
        assert_ne!(en_ok, zh_ok);

        let en_err = Locale::En.banner_view_duplicate_failed("boom");
        let zh_err = Locale::ZhCn.banner_view_duplicate_failed("boom");
        assert!(en_err.contains("boom"));
        assert!(zh_err.contains("boom"));
        assert_ne!(en_err, zh_err);
    }

    #[test]
    fn changelog_labels_are_localized_in_en_and_zh() {
        let pairs: Vec<(&str, &str)> = vec![
            (Locale::En.menu_changelog(), Locale::ZhCn.menu_changelog()),
            (
                Locale::En.btn_view_changelog(),
                Locale::ZhCn.btn_view_changelog(),
            ),
            (
                Locale::En.palette_act_open_changelog(),
                Locale::ZhCn.palette_act_open_changelog(),
            ),
            (
                Locale::En.sidebar_version_changelog_tooltip(),
                Locale::ZhCn.sidebar_version_changelog_tooltip(),
            ),
            (Locale::En.changelog_title(), Locale::ZhCn.changelog_title()),
            (
                Locale::En.changelog_unreleased(),
                Locale::ZhCn.changelog_unreleased(),
            ),
            (
                Locale::En.changelog_unreleased_badge(),
                Locale::ZhCn.changelog_unreleased_badge(),
            ),
            (
                Locale::En.changelog_category_added(),
                Locale::ZhCn.changelog_category_added(),
            ),
            (
                Locale::En.changelog_category_changed(),
                Locale::ZhCn.changelog_category_changed(),
            ),
            (
                Locale::En.changelog_category_fixed(),
                Locale::ZhCn.changelog_category_fixed(),
            ),
            (Locale::En.changelog_empty(), Locale::ZhCn.changelog_empty()),
        ];
        for (en, zh) in pairs {
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
        assert_eq!(Locale::En.changelog_github_releases(), "GitHub Releases");
        assert_eq!(Locale::ZhCn.changelog_github_releases(), "GitHub Releases");
    }

    #[test]
    fn markdown_text_column_and_focus_modal_labels_are_localized() {
        let pairs: Vec<(&str, &str)> = vec![
            (
                Locale::En.field_enable_markdown(),
                Locale::ZhCn.field_enable_markdown(),
            ),
            (
                Locale::En.field_enable_markdown_hint(),
                Locale::ZhCn.field_enable_markdown_hint(),
            ),
            (
                Locale::En.markdown_expand_btn(),
                Locale::ZhCn.markdown_expand_btn(),
            ),
            (
                Locale::En.markdown_expand_tooltip(),
                Locale::ZhCn.markdown_expand_tooltip(),
            ),
            (
                Locale::En.markdown_mode_wysiwyg(),
                Locale::ZhCn.markdown_mode_wysiwyg(),
            ),
            (
                Locale::En.markdown_mode_source(),
                Locale::ZhCn.markdown_mode_source(),
            ),
            (
                Locale::En.markdown_status_saved(),
                Locale::ZhCn.markdown_status_saved(),
            ),
            (
                Locale::En.markdown_status_unsaved(),
                Locale::ZhCn.markdown_status_unsaved(),
            ),
            (
                Locale::En.markdown_status_readonly(),
                Locale::ZhCn.markdown_status_readonly(),
            ),
            (
                Locale::En.markdown_editor_placeholder(),
                Locale::ZhCn.markdown_editor_placeholder(),
            ),
            (
                Locale::En.markdown_modal_esc_hint(),
                Locale::ZhCn.markdown_modal_esc_hint(),
            ),
        ];
        for (en, zh) in pairs {
            assert!(!en.is_empty());
            assert!(!zh.is_empty());
            assert_ne!(en, zh);
        }
    }
}
