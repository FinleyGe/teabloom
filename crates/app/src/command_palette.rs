use std::collections::HashSet;

use teabloom_core::{
    RowId, TableSnapshot, TableSummary, ViewDef, ViewType, WorkspaceProfile,
    display_database_target,
};

use crate::i18n::Locale;

pub const MAX_TOTAL_RESULTS: usize = 50;
pub const MAX_ROW_RESULTS: usize = 20;
pub const BACKGROUND_ROW_SEARCH_THRESHOLD: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaletteCategory {
    Workspaces,
    Actions,
    Tables,
    Views,
    Rows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaletteActionId {
    NewTable,
    NewView,
    ImportData,
    ExportData,
    RefreshTable,
    ToggleDarkMode,
    ThemeSystem,
    ThemeLight,
    ThemeDark,
    LocaleEn,
    LocaleZhCn,
    LocaleSystem,
    ExpandAllRows,
    CollapseAllRows,
    ToggleLeftSidebar,
    ToggleRightDock,
    ToggleChartPanel,
    ToggleNotesPanel,
    ToggleInventoryAlertPanel,
    ToggleRowNumbers,
    ToggleFreezeFirstColumn,
    ToggleLockView,
    DuplicateView,
    FocusFilter,
    OpenSettings,
    ManageWorkspaces,
    NewWorkspace,
    OpenWelcome,
    StartOnboarding,
    CheckForUpdates,
    OpenChangelog,
    Undo,
    Redo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteDisabledReason {
    ReadOnly,
    Loading,
    NoActiveTable,
    NotTreeView,
    ViewLocked,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteCommand {
    Action(PaletteActionId),
    SwitchWorkspace {
        workspace_id: String,
    },
    SwitchTable {
        table_name: String,
    },
    SwitchView {
        view_id: i64,
    },
    JumpToRow {
        row_id: RowId,
        is_hidden_by_filter: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub category: PaletteCategory,
    pub title: String,
    pub subtitle: Option<String>,
    pub badge: Option<String>,
    pub shortcut: Option<&'static str>,
    pub command: PaletteCommand,
    pub disabled_reason: Option<PaletteDisabledReason>,
    pub score: u32,
}

impl PaletteItem {
    pub fn is_disabled(&self) -> bool {
        self.disabled_reason.is_some()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PaletteActionContext {
    pub is_read_only: bool,
    pub is_blocking_grid: bool,
    pub has_active_table: bool,
    pub is_tree_view: bool,
    pub is_kanban_view: bool,
    pub is_view_locked: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub is_macos: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowSearchHit {
    pub row_id: RowId,
    pub title: String,
    pub match_detail: String,
    pub depth: u16,
    pub parent_context: Option<String>,
    pub is_hidden_by_filter: bool,
    pub score: u32,
}

/// Pure-Rust case-insensitive fuzzy matcher (Unicode/CJK safe).
/// Ranking tiers: exact > prefix > substring (with word-boundary bonus) > ordered subsequence.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<u32> {
    let q_trimmed = query.trim();
    if q_trimmed.is_empty() {
        return Some(0);
    }
    let q_chars: Vec<char> = q_trimmed.to_lowercase().chars().collect();
    let c_chars: Vec<char> = candidate.to_lowercase().chars().collect();
    if c_chars.is_empty() || q_chars.len() > c_chars.len() {
        return None;
    }

    // 1. Exact match
    if q_chars == c_chars {
        return Some(10_000);
    }

    // 2. Prefix match
    if c_chars.starts_with(&q_chars) {
        let len_penalty = (c_chars.len() - q_chars.len()).min(1_000) as u32;
        return Some(6_000u32.saturating_sub(len_penalty));
    }

    // 3. Contiguous substring match
    if let Some(pos) = find_subslice(&c_chars, &q_chars) {
        let boundary_bonus = if is_word_boundary(&c_chars, pos) {
            800
        } else {
            0
        };
        let pos_penalty = (pos * 12).min(1_200) as u32;
        let len_penalty = (c_chars.len() - q_chars.len()).min(500) as u32;
        return Some(
            3_200u32
                .saturating_add(boundary_bonus)
                .saturating_sub(pos_penalty)
                .saturating_sub(len_penalty),
        );
    }

    // 4. Ordered subsequence fuzzy match
    let mut qi = 0usize;
    let mut prev_match: Option<usize> = None;
    let mut consecutive: u32 = 0;
    let mut max_consecutive: u32 = 0;
    let mut boundary_hits: u32 = 0;
    let mut total_gap: u32 = 0;
    let mut first_pos: usize = 0;

    for (ci, &ch) in c_chars.iter().enumerate() {
        if ch == q_chars[qi] {
            if qi == 0 {
                first_pos = ci;
            }
            if let Some(prev) = prev_match {
                if ci == prev + 1 {
                    consecutive += 1;
                    max_consecutive = max_consecutive.max(consecutive);
                } else {
                    consecutive = 0;
                    total_gap = total_gap.saturating_add((ci - prev - 1) as u32);
                }
            }
            if is_word_boundary(&c_chars, ci) {
                boundary_hits += 1;
            }
            prev_match = Some(ci);
            qi += 1;
            if qi == q_chars.len() {
                break;
            }
        }
    }

    if qi == q_chars.len() {
        let base = 1_000u32;
        let bonus = max_consecutive
            .saturating_mul(120)
            .saturating_add(boundary_hits.saturating_mul(90));
        let penalty = total_gap
            .saturating_mul(15)
            .saturating_add((first_pos as u32).saturating_mul(8))
            .min(900);
        Some(base.saturating_add(bonus).saturating_sub(penalty).max(1))
    } else {
        None
    }
}

fn find_subslice(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn is_word_boundary(chars: &[char], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    matches!(
        chars[idx - 1],
        ' ' | '_' | '-' | '/' | ':' | '(' | '[' | '.' | '·' | '—'
    )
}

fn best_score(query: &str, candidates: &[&str]) -> Option<u32> {
    let mut best: Option<u32> = None;
    for &c in candidates {
        if let Some(s) = fuzzy_score(query, c) {
            best = Some(best.map_or(s, |cur| cur.max(s)));
        }
    }
    best
}

struct ActionSpec {
    id: PaletteActionId,
    aliases: &'static str,
    shortcut_macos: Option<&'static str>,
    shortcut_other: Option<&'static str>,
}

const ACTION_SPECS: &[ActionSpec] = &[
    ActionSpec {
        id: PaletteActionId::NewTable,
        aliases: "new table create table 新建表 创建表",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::NewView,
        aliases: "new view create view 新建视图 创建视图",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ImportData,
        aliases: "import csv json data 导入 数据",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ExportData,
        aliases: "export csv json data 导出 数据",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::RefreshTable,
        aliases: "refresh reload sync table 刷新 同步 重载",
        shortcut_macos: Some("⌘R"),
        shortcut_other: Some("Ctrl+R"),
    },
    ActionSpec {
        id: PaletteActionId::ToggleDarkMode,
        aliases: "toggle dark light theme mode appearance 切换 主题 深色 浅色 暗黑",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ThemeSystem,
        aliases: "theme system auto follow appearance 主题 跟随系统",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ThemeLight,
        aliases: "theme light mode appearance 主题 浅色",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ThemeDark,
        aliases: "theme dark mode appearance 主题 深色 暗黑",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::LocaleEn,
        aliases: "language locale english en 语言 英文 英语",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::LocaleZhCn,
        aliases: "language locale chinese zh cn 语言 中文 简体中文",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::LocaleSystem,
        aliases: "language locale system auto 语言 跟随系统",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ExpandAllRows,
        aliases: "expand all tree rows unfold 展开 全部 行",
        shortcut_macos: Some("⇧⌘E"),
        shortcut_other: Some("Ctrl+Shift+E"),
    },
    ActionSpec {
        id: PaletteActionId::CollapseAllRows,
        aliases: "collapse all tree rows fold 折叠 全部 行",
        shortcut_macos: Some("⇧⌘C"),
        shortcut_other: Some("Ctrl+Shift+C"),
    },
    ActionSpec {
        id: PaletteActionId::ToggleLeftSidebar,
        aliases: "toggle left sidebar navigation panel 侧边栏 左侧",
        shortcut_macos: Some("⌘B"),
        shortcut_other: Some("Ctrl+B"),
    },
    ActionSpec {
        id: PaletteActionId::ToggleRightDock,
        aliases: "toggle right dock panel detail summary 右侧 面板 详情 统计",
        shortcut_macos: Some("⌥⌘B"),
        shortcut_other: Some("Ctrl+Alt+B"),
    },
    ActionSpec {
        id: PaletteActionId::ToggleChartPanel,
        aliases: "toggle chart widget bar column graph visualization 图表 条形图 柱状图 统计图",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ToggleNotesPanel,
        aliases: "toggle markdown notes widget memo sop readme doc 备注 笔记 说明 文档",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ToggleInventoryAlertPanel,
        aliases: "toggle inventory alert widget low stock out of stock reorder 库存 预警 缺货 低库存",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ToggleRowNumbers,
        aliases: "toggle row numbers line gutter # 行号",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ToggleFreezeFirstColumn,
        aliases: "toggle freeze unfreeze pin first primary column sticky 冻结 取消冻结 首列 主列 固定",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::ToggleLockView,
        aliases: "lock unlock view protect config settings 锁定 解锁 视图 保护 配置",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::DuplicateView,
        aliases: "duplicate clone copy view current 复制 克隆 当前 视图 副本",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::FocusFilter,
        aliases: "focus filter search find toolbar 过滤 筛选 搜索",
        shortcut_macos: Some("⌘F"),
        shortcut_other: Some("Ctrl+F"),
    },
    ActionSpec {
        id: PaletteActionId::OpenSettings,
        aliases: "open settings preferences config 设置 偏好 配置",
        shortcut_macos: Some("⌘,"),
        shortcut_other: Some("Ctrl+,"),
    },
    ActionSpec {
        id: PaletteActionId::ManageWorkspaces,
        aliases: "manage switch workspaces profiles database connection 工作区 切换 管理 连接",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::NewWorkspace,
        aliases: "new add create workspace profile 新建 添加 工作区",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::OpenWelcome,
        aliases: "welcome templates starter gallery 欢迎 模板 开箱模板",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::StartOnboarding,
        aliases: "onboarding quick start guide tutorial 上手 引导 教程 指引",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::CheckForUpdates,
        aliases: "check updates upgrade version 检查更新 更新",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::OpenChangelog,
        aliases: "changelog release notes what's new whats new history version 更新日志 版本历史 新功能 变更记录",
        shortcut_macos: None,
        shortcut_other: None,
    },
    ActionSpec {
        id: PaletteActionId::Undo,
        aliases: "undo revert 撤销",
        shortcut_macos: Some("⌘Z"),
        shortcut_other: Some("Ctrl+Z"),
    },
    ActionSpec {
        id: PaletteActionId::Redo,
        aliases: "redo repeat 重做",
        shortcut_macos: Some("⇧⌘Z"),
        shortcut_other: Some("Ctrl+Y"),
    },
];

pub fn action_title(id: PaletteActionId, locale: Locale) -> &'static str {
    match id {
        PaletteActionId::NewTable => locale.palette_act_new_table(),
        PaletteActionId::NewView => locale.palette_act_new_view(),
        PaletteActionId::ImportData => locale.palette_act_import(),
        PaletteActionId::ExportData => locale.palette_act_export(),
        PaletteActionId::RefreshTable => locale.palette_act_refresh(),
        PaletteActionId::ToggleDarkMode => locale.palette_act_toggle_dark_mode(),
        PaletteActionId::ThemeSystem => locale.palette_act_theme_system(),
        PaletteActionId::ThemeLight => locale.palette_act_theme_light(),
        PaletteActionId::ThemeDark => locale.palette_act_theme_dark(),
        PaletteActionId::LocaleEn => locale.palette_act_locale_en(),
        PaletteActionId::LocaleZhCn => locale.palette_act_locale_zh(),
        PaletteActionId::LocaleSystem => locale.palette_act_locale_system(),
        PaletteActionId::ExpandAllRows => locale.palette_act_expand_all(),
        PaletteActionId::CollapseAllRows => locale.palette_act_collapse_all(),
        PaletteActionId::ToggleLeftSidebar => locale.palette_act_toggle_left_sidebar(),
        PaletteActionId::ToggleRightDock => locale.palette_act_toggle_right_dock(),
        PaletteActionId::ToggleChartPanel => locale.palette_act_toggle_chart_panel(),
        PaletteActionId::ToggleNotesPanel => locale.palette_act_toggle_notes_panel(),
        PaletteActionId::ToggleInventoryAlertPanel => {
            locale.palette_act_toggle_inventory_alert_panel()
        }
        PaletteActionId::ToggleRowNumbers => locale.palette_act_toggle_row_numbers(),
        PaletteActionId::ToggleFreezeFirstColumn => {
            locale.palette_act_toggle_freeze_first_column()
        }
        PaletteActionId::ToggleLockView => locale.palette_act_lock_view(),
        PaletteActionId::DuplicateView => locale.palette_act_duplicate_view(),
        PaletteActionId::FocusFilter => locale.palette_act_focus_filter(),
        PaletteActionId::OpenSettings => locale.palette_act_open_settings(),
        PaletteActionId::ManageWorkspaces => locale.palette_act_manage_workspaces(),
        PaletteActionId::NewWorkspace => locale.palette_act_new_workspace(),
        PaletteActionId::OpenWelcome => locale.palette_act_open_welcome(),
        PaletteActionId::StartOnboarding => locale.palette_act_start_onboarding(),
        PaletteActionId::CheckForUpdates => locale.palette_act_check_updates(),
        PaletteActionId::OpenChangelog => locale.palette_act_open_changelog(),
        PaletteActionId::Undo => locale.palette_act_undo(),
        PaletteActionId::Redo => locale.palette_act_redo(),
    }
}

pub fn action_disabled_reason(
    id: PaletteActionId,
    ctx: PaletteActionContext,
) -> Option<PaletteDisabledReason> {
    match id {
        PaletteActionId::NewTable => {
            if ctx.is_blocking_grid {
                Some(PaletteDisabledReason::Loading)
            } else if ctx.is_read_only {
                Some(PaletteDisabledReason::ReadOnly)
            } else {
                None
            }
        }
        PaletteActionId::NewView | PaletteActionId::ImportData => {
            if ctx.is_blocking_grid {
                Some(PaletteDisabledReason::Loading)
            } else if ctx.is_read_only {
                Some(PaletteDisabledReason::ReadOnly)
            } else if !ctx.has_active_table {
                Some(PaletteDisabledReason::NoActiveTable)
            } else {
                None
            }
        }
        PaletteActionId::ExportData | PaletteActionId::RefreshTable => {
            if ctx.is_blocking_grid {
                Some(PaletteDisabledReason::Loading)
            } else if !ctx.has_active_table {
                Some(PaletteDisabledReason::NoActiveTable)
            } else {
                None
            }
        }
        PaletteActionId::ToggleRowNumbers | PaletteActionId::FocusFilter => {
            if ctx.is_blocking_grid {
                Some(PaletteDisabledReason::Loading)
            } else if !ctx.has_active_table {
                Some(PaletteDisabledReason::NoActiveTable)
            } else if ctx.is_view_locked {
                Some(PaletteDisabledReason::ViewLocked)
            } else {
                None
            }
        }
        PaletteActionId::ToggleFreezeFirstColumn => {
            if ctx.is_blocking_grid {
                Some(PaletteDisabledReason::Loading)
            } else if !ctx.has_active_table {
                Some(PaletteDisabledReason::NoActiveTable)
            } else if ctx.is_kanban_view {
                Some(PaletteDisabledReason::Unavailable)
            } else if ctx.is_view_locked {
                Some(PaletteDisabledReason::ViewLocked)
            } else {
                None
            }
        }
        PaletteActionId::ToggleLockView | PaletteActionId::DuplicateView => {
            if ctx.is_blocking_grid {
                Some(PaletteDisabledReason::Loading)
            } else if ctx.is_read_only {
                Some(PaletteDisabledReason::ReadOnly)
            } else if !ctx.has_active_table {
                Some(PaletteDisabledReason::NoActiveTable)
            } else {
                None
            }
        }
        PaletteActionId::ExpandAllRows | PaletteActionId::CollapseAllRows => {
            if ctx.is_blocking_grid {
                Some(PaletteDisabledReason::Loading)
            } else if !ctx.has_active_table {
                Some(PaletteDisabledReason::NoActiveTable)
            } else if !ctx.is_tree_view {
                Some(PaletteDisabledReason::NotTreeView)
            } else {
                None
            }
        }
        PaletteActionId::Undo => {
            if ctx.is_blocking_grid {
                Some(PaletteDisabledReason::Loading)
            } else if ctx.is_read_only {
                Some(PaletteDisabledReason::ReadOnly)
            } else if !ctx.has_active_table {
                Some(PaletteDisabledReason::NoActiveTable)
            } else if !ctx.can_undo {
                Some(PaletteDisabledReason::Unavailable)
            } else {
                None
            }
        }
        PaletteActionId::Redo => {
            if ctx.is_blocking_grid {
                Some(PaletteDisabledReason::Loading)
            } else if ctx.is_read_only {
                Some(PaletteDisabledReason::ReadOnly)
            } else if !ctx.has_active_table {
                Some(PaletteDisabledReason::NoActiveTable)
            } else if !ctx.can_redo {
                Some(PaletteDisabledReason::Unavailable)
            } else {
                None
            }
        }
        PaletteActionId::ToggleDarkMode
        | PaletteActionId::ThemeSystem
        | PaletteActionId::ThemeLight
        | PaletteActionId::ThemeDark
        | PaletteActionId::LocaleEn
        | PaletteActionId::LocaleZhCn
        | PaletteActionId::LocaleSystem
        | PaletteActionId::ToggleLeftSidebar
        | PaletteActionId::ToggleRightDock
        | PaletteActionId::ToggleChartPanel
        | PaletteActionId::ToggleNotesPanel
        | PaletteActionId::ToggleInventoryAlertPanel
        | PaletteActionId::OpenSettings
        | PaletteActionId::ManageWorkspaces
        | PaletteActionId::NewWorkspace
        | PaletteActionId::OpenWelcome
        | PaletteActionId::StartOnboarding
        | PaletteActionId::CheckForUpdates
        | PaletteActionId::OpenChangelog => None,
    }
}

/// Filter built-in workspace actions, tables, and active table views synchronously.
pub fn filter_static_items(
    query: &str,
    locale: Locale,
    action_ctx: PaletteActionContext,
    tables: &[TableSummary],
    active_table_name: &str,
    views: &[ViewDef],
    active_view_id: Option<i64>,
) -> Vec<PaletteItem> {
    let q = query.trim();
    let is_empty = q.is_empty();

    let mut actions = Vec::new();
    for spec in ACTION_SPECS {
        if spec.id == PaletteActionId::ToggleFreezeFirstColumn && action_ctx.is_kanban_view {
            continue;
        }
        let title = if spec.id == PaletteActionId::ToggleLockView {
            if action_ctx.is_view_locked {
                locale.palette_act_unlock_view()
            } else {
                locale.palette_act_lock_view()
            }
        } else {
            action_title(spec.id, locale)
        };
        let disabled_reason = action_disabled_reason(spec.id, action_ctx);
        let score = if is_empty {
            // Keep default list clean: skip unavailable tree-only / secondary theme/locale variants?
            // No, show all core actions; keep Tree actions visible (disabled if flat) or all actions.
            0
        } else {
            let mut candidates = vec![title, spec.aliases];
            // Also include individual whitespace-separated alias tokens for prefix/exact hits
            let tokens: Vec<&str> = spec.aliases.split_whitespace().collect();
            candidates.extend(tokens);
            match best_score(q, &candidates) {
                Some(s) => s,
                None => continue,
            }
        };

        let shortcut = if action_ctx.is_macos {
            spec.shortcut_macos
        } else {
            spec.shortcut_other
        };

        let badge = disabled_reason.map(|r| match r {
            PaletteDisabledReason::ReadOnly => locale.palette_disabled_read_only().to_string(),
            PaletteDisabledReason::Loading => locale.palette_disabled_loading().to_string(),
            PaletteDisabledReason::NoActiveTable => locale.palette_disabled_no_table().to_string(),
            PaletteDisabledReason::NotTreeView => locale.palette_disabled_not_tree().to_string(),
            PaletteDisabledReason::ViewLocked => {
                locale.palette_disabled_view_locked().to_string()
            }
            PaletteDisabledReason::Unavailable => locale.palette_disabled_unavailable().to_string(),
        });

        actions.push(PaletteItem {
            category: PaletteCategory::Actions,
            title: title.to_string(),
            subtitle: None,
            badge,
            shortcut,
            command: PaletteCommand::Action(spec.id),
            disabled_reason,
            score,
        });
    }
    if !is_empty {
        actions.sort_by(|a, b| {
            a.is_disabled()
                .cmp(&b.is_disabled())
                .then_with(|| b.score.cmp(&a.score))
                .then_with(|| a.title.cmp(&b.title))
        });
    }

    let mut table_items = Vec::new();
    for tbl in tables {
        let score = if is_empty {
            0
        } else {
            match best_score(q, &[tbl.display_name.as_str(), tbl.name.as_str()]) {
                Some(s) => s,
                None => continue,
            }
        };
        let is_active = tbl.name == active_table_name;
        table_items.push(PaletteItem {
            category: PaletteCategory::Tables,
            title: tbl.display_name.clone(),
            subtitle: Some(tbl.name.clone()),
            badge: if is_active {
                Some(locale.palette_current_badge().to_string())
            } else {
                None
            },
            shortcut: None,
            command: PaletteCommand::SwitchTable {
                table_name: tbl.name.clone(),
            },
            disabled_reason: None,
            score,
        });
    }
    if !is_empty {
        table_items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.title.cmp(&b.title)));
    }

    let mut view_items = Vec::new();
    for view in views {
        let type_label = match view.view_type {
            ViewType::TreeGrid => locale.view_type_tree(),
            ViewType::Grid => locale.view_type_flat(),
            ViewType::Kanban => locale.view_type_kanban(),
            ViewType::Gantt => locale.view_type_gantt(),
        };
        let type_alias = match view.view_type {
            ViewType::TreeGrid => "tree treegrid 树形",
            ViewType::Grid => "grid flat 平面 表格",
            ViewType::Kanban => "kanban board 看板",
            ViewType::Gantt => "gantt timeline 甘特图 时间线",
        };
        let score = if is_empty {
            0
        } else {
            match best_score(q, &[view.name.as_str(), type_label, type_alias]) {
                Some(s) => s,
                None => continue,
            }
        };
        let is_active = active_view_id == Some(view.id);
        view_items.push(PaletteItem {
            category: PaletteCategory::Views,
            title: view.name.clone(),
            subtitle: Some(type_label.to_string()),
            badge: if is_active {
                Some(locale.palette_current_badge().to_string())
            } else {
                None
            },
            shortcut: None,
            command: PaletteCommand::SwitchView { view_id: view.id },
            disabled_reason: None,
            score,
        });
    }
    if !is_empty {
        view_items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.title.cmp(&b.title)));
    }

    let mut out = Vec::with_capacity(
        (actions.len() + table_items.len() + view_items.len()).min(MAX_TOTAL_RESULTS),
    );
    out.extend(actions);
    out.extend(table_items);
    out.extend(view_items);
    out.truncate(MAX_TOTAL_RESULTS);
    out
}

/// Filter saved workspace profiles for the Command Palette (credential-free subtitles).
pub fn filter_workspace_items(
    query: &str,
    locale: Locale,
    workspaces: &[WorkspaceProfile],
    active_workspace_id: Option<&str>,
) -> Vec<PaletteItem> {
    let q = query.trim();
    let is_empty = q.is_empty();
    let mut items = Vec::new();
    for ws in workspaces {
        let target = display_database_target(&ws.database_url);
        let score = if is_empty {
            0
        } else {
            match best_score(
                q,
                &[
                    ws.name.as_str(),
                    ws.id.as_str(),
                    target.as_str(),
                    "workspace 工作区",
                ],
            ) {
                Some(s) => s,
                None => continue,
            }
        };
        let is_active = active_workspace_id == Some(ws.id.as_str());
        items.push(PaletteItem {
            category: PaletteCategory::Workspaces,
            title: ws.name.clone(),
            subtitle: (!target.is_empty()).then_some(target),
            badge: if is_active {
                Some(locale.palette_current_badge().to_string())
            } else {
                None
            },
            shortcut: None,
            command: PaletteCommand::SwitchWorkspace {
                workspace_id: ws.id.clone(),
            },
            disabled_reason: None,
            score,
        });
    }
    if !is_empty {
        items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.title.cmp(&b.title)));
    }
    items
}

/// Search all in-memory rows of the active `TableSnapshot` (including evaluated formula columns
/// and `#row_id`). Safe to run on a background thread for large tables (> 2,000 rows).
pub fn search_snapshot_rows(
    snapshot: &TableSnapshot,
    query: &str,
    max_rows: usize,
) -> Vec<RowSearchHit> {
    let q = query.trim();
    if q.is_empty() || max_rows == 0 || snapshot.rows.is_empty() {
        return Vec::new();
    }

    let q_lower = q.to_lowercase();
    let hash_id_query = q.strip_prefix('#').map(str::trim);
    let has_active_filter =
        !snapshot.filter_query.trim().is_empty() || snapshot.foreign_key_filter.is_some();
    let visible_ids: HashSet<RowId> = if has_active_filter {
        snapshot
            .tree
            .visible_rows
            .iter()
            .map(|vr| vr.row_id)
            .collect()
    } else {
        HashSet::new()
    };

    let primary_col = snapshot.schema.primary_column();
    let is_tree = snapshot.is_tree_view();

    let mut hits: Vec<RowSearchHit> = Vec::new();

    for (&row_id, row) in &snapshot.rows {
        let id_str = row_id.to_string();
        let hash_id_str = format!("#{row_id}");

        let mut best_row_score: Option<u32> = None;
        let mut best_match_detail = String::new();

        // Check #row_id match
        if let Some(id_q) = hash_id_query {
            if !id_q.is_empty()
                && let Some(s) = fuzzy_score(id_q, &id_str)
            {
                let boosted = s.saturating_add(500);
                best_row_score = Some(boosted);
                best_match_detail = hash_id_str.clone();
            }
        } else if q_lower.chars().all(|c| c.is_ascii_digit())
            && let Some(s) = fuzzy_score(&q_lower, &id_str)
        {
            best_row_score = Some(s);
            best_match_detail = hash_id_str.clone();
        }

        // Check all columns (stored + evaluated formula columns)
        for col in &snapshot.schema.columns {
            let val = snapshot.cell_value(row_id, col);
            let display = val.display_string();
            if display.is_empty() {
                continue;
            }
            if let Some(mut s) = fuzzy_score(q, &display) {
                if primary_col.is_some_and(|p| p.id == col.id) {
                    s = s.saturating_add(250);
                }
                if best_row_score.is_none_or(|cur| s > cur) {
                    best_row_score = Some(s);
                    let snippet = truncate_snippet(&display, 64);
                    best_match_detail = format!("{}: {}", col.display_name, snippet);
                }
            }
        }

        let Some(score) = best_row_score else {
            continue;
        };

        let title = row_display_title(snapshot, row_id);
        let depth = if is_tree {
            compute_row_depth(snapshot, row_id)
        } else {
            0
        };
        let parent_context = if is_tree {
            row.parent_id
                .filter(|pid| snapshot.rows.contains_key(pid))
                .map(|pid| row_display_title(snapshot, pid))
        } else {
            None
        };
        let is_hidden_by_filter = has_active_filter && !visible_ids.contains(&row_id);

        hits.push(RowSearchHit {
            row_id,
            title,
            match_detail: best_match_detail,
            depth,
            parent_context,
            is_hidden_by_filter,
            score,
        });
    }

    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.row_id.cmp(&b.row_id))
    });
    hits.truncate(max_rows);
    hits
}

pub fn row_hits_to_items(hits: &[RowSearchHit], locale: Locale) -> Vec<PaletteItem> {
    hits.iter()
        .map(|hit| {
            let mut parts = Vec::new();
            parts.push(format!("#{}", hit.row_id));
            if let Some(parent) = &hit.parent_context {
                parts.push(format!("↳ {parent}"));
            }
            if !hit.match_detail.is_empty() && hit.match_detail != format!("#{}", hit.row_id) {
                parts.push(hit.match_detail.clone());
            }
            let subtitle = Some(parts.join(" · "));
            let badge = if hit.is_hidden_by_filter {
                Some(locale.palette_row_filtered_badge().to_string())
            } else if hit.depth > 0 {
                Some(format!("L{}", hit.depth))
            } else {
                None
            };
            PaletteItem {
                category: PaletteCategory::Rows,
                title: hit.title.clone(),
                subtitle,
                badge,
                shortcut: None,
                command: PaletteCommand::JumpToRow {
                    row_id: hit.row_id,
                    is_hidden_by_filter: hit.is_hidden_by_filter,
                },
                disabled_reason: None,
                score: hit.score,
            }
        })
        .collect()
}

/// Merge static items (Actions / Tables / Views) and row search hits into the final capped list.
/// When query is non-empty, categories are ordered by their highest-scoring enabled item so
/// `#row_id` or table-name matches surface near the top while keeping items cleanly grouped.
pub fn merge_palette_items(
    query: &str,
    static_items: Vec<PaletteItem>,
    row_items: Vec<PaletteItem>,
) -> Vec<PaletteItem> {
    if query.trim().is_empty() {
        let mut out = static_items;
        out.truncate(MAX_TOTAL_RESULTS);
        return out;
    }

    let mut workspaces_group = Vec::new();
    let mut actions = Vec::new();
    let mut tables = Vec::new();
    let mut views = Vec::new();
    for item in static_items {
        match item.category {
            PaletteCategory::Workspaces => workspaces_group.push(item),
            PaletteCategory::Actions => actions.push(item),
            PaletteCategory::Tables => tables.push(item),
            PaletteCategory::Views => views.push(item),
            PaletteCategory::Rows => {}
        }
    }

    let mut groups: Vec<(PaletteCategory, u32, usize, Vec<PaletteItem>)> = vec![
        (
            PaletteCategory::Workspaces,
            top_group_score(&workspaces_group),
            0,
            workspaces_group,
        ),
        (
            PaletteCategory::Actions,
            top_group_score(&actions),
            1,
            actions,
        ),
        (PaletteCategory::Tables, top_group_score(&tables), 2, tables),
        (PaletteCategory::Views, top_group_score(&views), 3, views),
        (
            PaletteCategory::Rows,
            top_group_score(&row_items),
            4,
            row_items,
        ),
    ];
    groups.retain(|(_, _, _, items)| !items.is_empty());
    groups.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));

    let mut out = Vec::with_capacity(MAX_TOTAL_RESULTS);
    for (_, _, _, items) in groups {
        for item in items {
            if out.len() >= MAX_TOTAL_RESULTS {
                break;
            }
            out.push(item);
        }
    }
    out
}

fn top_group_score(items: &[PaletteItem]) -> u32 {
    items
        .iter()
        .filter(|i| !i.is_disabled())
        .map(|i| i.score)
        .max()
        .or_else(|| items.iter().map(|i| i.score).max())
        .unwrap_or(0)
}

fn row_display_title(snapshot: &TableSnapshot, row_id: RowId) -> String {
    if let Some(primary) = snapshot.schema.primary_column() {
        let s = snapshot.cell_value(row_id, primary).display_string();
        if !s.trim().is_empty() {
            return truncate_snippet(&s, 80);
        }
    }
    for col in &snapshot.schema.columns {
        let s = snapshot.cell_value(row_id, col).display_string();
        if !s.trim().is_empty() {
            return truncate_snippet(&s, 80);
        }
    }
    format!("#{row_id}")
}

fn compute_row_depth(snapshot: &TableSnapshot, row_id: RowId) -> u16 {
    let mut depth = 0u16;
    let mut cur = snapshot.row(row_id).and_then(|r| r.parent_id);
    let mut visited = 0usize;
    while let Some(pid) = cur {
        if !snapshot.rows.contains_key(&pid) || visited >= 32 {
            break;
        }
        depth = depth.saturating_add(1);
        visited += 1;
        cur = snapshot.row(pid).and_then(|r| r.parent_id);
    }
    depth
}

fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let single_line: String = text
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let count = single_line.chars().count();
    if count <= max_chars {
        single_line
    } else {
        let mut s: String = single_line.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Utc;
    use teabloom_core::{
        CellValue, ColType, ColumnOptions, ColumnSchema, RowData, TableSchema, TableSnapshot,
        TableSummary, ViewConfig, ViewDef, ViewType,
    };

    use super::*;

    fn sample_snapshot() -> TableSnapshot {
        let schema = TableSchema {
            id: 1,
            name: "tasks".to_string(),
            display_name: "Project Tasks".to_string(),
            tree_enabled: true,
            primary_col_id: Some(10),
            columns: vec![
                ColumnSchema {
                    id: 10,
                    table_id: 1,
                    name: "title".to_string(),
                    display_name: "Title".to_string(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    formula_version: 0,
                    options: ColumnOptions::default(),
                    position: 0,
                    width_px: 200.0,
                },
                ColumnSchema {
                    id: 11,
                    table_id: 1,
                    name: "score_formula".to_string(),
                    display_name: "Score".to_string(),
                    col_type: ColType::Number,
                    is_formula: true,
                    formula_expr: Some("100".to_string()),
                    formula_version: 1,
                    options: ColumnOptions::default(),
                    position: 1,
                    width_px: 120.0,
                },
            ],
        };
        let now = Utc::now();
        let rows = vec![
            RowData {
                id: 1,
                parent_id: None,
                sort_order: 1000.0,
                row_version: 1,
                values: BTreeMap::from([("title".into(), CellValue::Text("Release Alpha".into()))]),
                created_at: now,
                updated_at: now,
            },
            RowData {
                id: 2,
                parent_id: Some(1),
                sort_order: 2000.0,
                row_version: 1,
                values: BTreeMap::from([(
                    "title".into(),
                    CellValue::Text("Command Palette Spec".into()),
                )]),
                created_at: now,
                updated_at: now,
            },
            RowData {
                id: 42,
                parent_id: Some(2),
                sort_order: 3000.0,
                row_version: 1,
                values: BTreeMap::from([(
                    "title".into(),
                    CellValue::Text("验证中文搜索".into()),
                )]),
                created_at: now,
                updated_at: now,
            },
        ];
        let mut snap = TableSnapshot::new(schema, rows);
        snap.computed.insert((2, 11), CellValue::Text("MAGIC-987".into()));
        snap
    }

    #[test]
    fn fuzzy_score_ranks_exact_over_prefix_over_substring_over_subsequence() {
        let exact = fuzzy_score("export", "Export").unwrap();
        let prefix = fuzzy_score("export", "Export CSV / JSON").unwrap();
        let substr = fuzzy_score("export", "Table Export Tool").unwrap();
        let subseq = fuzzy_score("exp", "Extra Power").unwrap();

        assert!(exact > prefix, "exact ({exact}) should beat prefix ({prefix})");
        assert!(prefix > substr, "prefix ({prefix}) should beat substring ({substr})");
        assert!(substr > subseq, "substring ({substr}) should beat subsequence ({subseq})");
        assert!(fuzzy_score("zzz", "Export CSV").is_none());
    }

    #[test]
    fn fuzzy_score_handles_cjk_and_case_insensitivity() {
        assert!(fuzzy_score("中文", "验证中文搜索").is_some());
        assert!(fuzzy_score("导出", "导出 CSV / JSON").is_some());
        assert!(fuzzy_score("cPs", "Command Palette Spec").is_some());
    }

    #[test]
    fn bilingual_aliases_match_english_keywords_in_zh_locale() {
        let ctx = PaletteActionContext {
            is_read_only: false,
            is_blocking_grid: false,
            has_active_table: true,
            is_tree_view: true,
            is_kanban_view: false,
            is_view_locked: false,
            can_undo: true,
            can_redo: false,
            is_macos: false,
        };
        let tables = vec![TableSummary {
            id: 1,
            name: "inventory_items".into(),
            display_name: "库存台账".into(),
            tree_enabled: true,
            primary_col_id: Some(10),
            row_count: 10,
        }];
        let views = vec![ViewDef {
            id: 7,
            table_id: 1,
            name: "默认视图".into(),
            view_type: ViewType::TreeGrid,
            config: ViewConfig::default(),
            position: 0,
        }];

        let export_hits = filter_static_items(
            "export",
            Locale::ZhCn,
            ctx,
            &tables,
            "inventory_items",
            &views,
            Some(7),
        );
        assert!(export_hits.iter().any(|i| matches!(
            i.command,
            PaletteCommand::Action(PaletteActionId::ExportData)
        )));

        let settings_hits = filter_static_items(
            "settings",
            Locale::ZhCn,
            ctx,
            &tables,
            "inventory_items",
            &views,
            Some(7),
        );
        assert!(settings_hits.iter().any(|i| matches!(
            i.command,
            PaletteCommand::Action(PaletteActionId::OpenSettings)
        )));

        let table_by_phys = filter_static_items(
            "inventory",
            Locale::ZhCn,
            ctx,
            &tables,
            "inventory_items",
            &views,
            Some(7),
        );
        assert!(table_by_phys.iter().any(|i| matches!(
            &i.command,
            PaletteCommand::SwitchTable { table_name } if table_name == "inventory_items"
        )));
    }

    #[test]
    fn read_only_and_blocking_guards_disable_write_actions_only() {
        let ro_ctx = PaletteActionContext {
            is_read_only: true,
            is_blocking_grid: false,
            has_active_table: true,
            is_tree_view: false,
            is_kanban_view: false,
            is_view_locked: false,
            can_undo: true,
            can_redo: true,
            is_macos: true,
        };
        assert_eq!(
            action_disabled_reason(PaletteActionId::NewTable, ro_ctx),
            Some(PaletteDisabledReason::ReadOnly)
        );
        assert_eq!(
            action_disabled_reason(PaletteActionId::ImportData, ro_ctx),
            Some(PaletteDisabledReason::ReadOnly)
        );
        assert_eq!(
            action_disabled_reason(PaletteActionId::Undo, ro_ctx),
            Some(PaletteDisabledReason::ReadOnly)
        );
        // Read & navigation actions remain enabled in read-only mode
        assert_eq!(action_disabled_reason(PaletteActionId::ExportData, ro_ctx), None);
        assert_eq!(action_disabled_reason(PaletteActionId::OpenSettings, ro_ctx), None);
        assert_eq!(action_disabled_reason(PaletteActionId::ToggleDarkMode, ro_ctx), None);
        // Tree actions disabled in flat view
        assert_eq!(
            action_disabled_reason(PaletteActionId::ExpandAllRows, ro_ctx),
            Some(PaletteDisabledReason::NotTreeView)
        );

        let loading_ctx = PaletteActionContext {
            is_blocking_grid: true,
            ..ro_ctx
        };
        assert_eq!(
            action_disabled_reason(PaletteActionId::ExportData, loading_ctx),
            Some(PaletteDisabledReason::Loading)
        );
        assert_eq!(
            action_disabled_reason(PaletteActionId::OpenSettings, loading_ctx),
            None
        );
    }

    #[test]
    fn search_snapshot_rows_finds_formula_values_hash_id_and_filtered_rows() {
        let mut snap = sample_snapshot();

        // Formula column match
        let formula_hits = search_snapshot_rows(&snap, "MAGIC-987", MAX_ROW_RESULTS);
        assert_eq!(formula_hits.len(), 1);
        assert_eq!(formula_hits[0].row_id, 2);
        assert_eq!(formula_hits[0].depth, 1);
        assert_eq!(
            formula_hits[0].parent_context.as_deref(),
            Some("Release Alpha")
        );
        assert!(!formula_hits[0].is_hidden_by_filter);

        // #row_id match
        let id_hits = search_snapshot_rows(&snap, "#42", MAX_ROW_RESULTS);
        assert_eq!(id_hits.len(), 1);
        assert_eq!(id_hits[0].row_id, 42);
        assert_eq!(id_hits[0].depth, 2);

        // Active filter hides row 42, yet 2A full-snapshot search still finds it and marks is_hidden_by_filter
        snap.set_filter("Release");
        let filtered_hits = search_snapshot_rows(&snap, "中文", MAX_ROW_RESULTS);
        assert_eq!(filtered_hits.len(), 1);
        assert_eq!(filtered_hits[0].row_id, 42);
        assert!(filtered_hits[0].is_hidden_by_filter);
    }

    #[test]
    fn search_snapshot_rows_and_merge_respect_result_caps() {
        let schema = TableSchema {
            id: 1,
            name: "big".into(),
            display_name: "Big".into(),
            tree_enabled: false,
            primary_col_id: Some(1),
            columns: vec![ColumnSchema {
                id: 1,
                table_id: 1,
                name: "title".into(),
                display_name: "Title".into(),
                col_type: ColType::Text,
                is_formula: false,
                formula_expr: None,
                formula_version: 0,
                options: ColumnOptions::default(),
                position: 0,
                width_px: 200.0,
            }],
        };
        let now = Utc::now();
        let rows: Vec<RowData> = (1..=100)
            .map(|i| RowData {
                id: i,
                parent_id: None,
                sort_order: i as f64,
                row_version: 1,
                values: BTreeMap::from([("title".into(), CellValue::Text(format!("Item {i}")))]),
                created_at: now,
                updated_at: now,
            })
            .collect();
        let snap = TableSnapshot::new(schema, rows);

        let hits = search_snapshot_rows(&snap, "Item", MAX_ROW_RESULTS);
        assert_eq!(hits.len(), MAX_ROW_RESULTS);

        let merged = merge_palette_items("Item", Vec::new(), row_hits_to_items(&hits, Locale::En));
        assert_eq!(merged.len(), MAX_ROW_RESULTS);
        assert!(merged.len() <= MAX_TOTAL_RESULTS);
    }

    #[test]
    fn empty_query_excludes_rows_and_orders_actions_tables_views() {
        let ctx = PaletteActionContext {
            is_read_only: false,
            is_blocking_grid: false,
            has_active_table: true,
            is_tree_view: true,
            is_kanban_view: false,
            is_view_locked: false,
            can_undo: false,
            can_redo: false,
            is_macos: true,
        };
        let tables = vec![TableSummary {
            id: 1,
            name: "todos".into(),
            display_name: "Todos".into(),
            tree_enabled: true,
            primary_col_id: Some(1),
            row_count: 5,
        }];
        let views = vec![ViewDef {
            id: 1,
            table_id: 1,
            name: "Default".into(),
            view_type: ViewType::TreeGrid,
            config: ViewConfig::default(),
            position: 0,
        }];
        let static_items = filter_static_items("", Locale::En, ctx, &tables, "todos", &views, Some(1));
        let merged = merge_palette_items("", static_items, Vec::new());

        assert!(!merged.is_empty());
        assert!(merged.iter().all(|i| i.category != PaletteCategory::Rows));
        let first_table = merged.iter().position(|i| i.category == PaletteCategory::Tables).unwrap();
        let first_view = merged.iter().position(|i| i.category == PaletteCategory::Views).unwrap();
        assert!(first_table > 0);
        assert!(first_view > first_table);
        // Active table & view carry Current badge
        assert_eq!(merged[first_table].badge.as_deref(), Some("Current"));
        assert_eq!(merged[first_view].badge.as_deref(), Some("Current"));
    }

    #[test]
    fn no_match_query_returns_empty_list() {
        let ctx = PaletteActionContext {
            is_read_only: false,
            is_blocking_grid: false,
            has_active_table: true,
            is_tree_view: true,
            is_kanban_view: false,
            is_view_locked: false,
            can_undo: false,
            can_redo: false,
            is_macos: false,
        };
        let snap = sample_snapshot();
        let static_items = filter_static_items("zzzz_nonexistent_999", Locale::ZhCn, ctx, &[], "", &[], None);
        let row_hits = search_snapshot_rows(&snap, "zzzz_nonexistent_999", MAX_ROW_RESULTS);
        let merged = merge_palette_items(
            "zzzz_nonexistent_999",
            static_items,
            row_hits_to_items(&row_hits, Locale::ZhCn),
        );
        assert!(merged.is_empty());
    }

    #[test]
    fn freeze_first_column_action_hidden_in_kanban_and_searchable_in_grid() {
        let grid_ctx = PaletteActionContext {
            is_read_only: false,
            is_blocking_grid: false,
            has_active_table: true,
            is_tree_view: true,
            is_kanban_view: false,
            is_view_locked: false,
            can_undo: false,
            can_redo: false,
            is_macos: false,
        };
        let grid_hits = filter_static_items("冻结", Locale::ZhCn, grid_ctx, &[], "todos", &[], None);
        assert!(grid_hits.iter().any(|i| matches!(
            i.command,
            PaletteCommand::Action(PaletteActionId::ToggleFreezeFirstColumn)
        )));

        let kanban_ctx = PaletteActionContext {
            is_kanban_view: true,
            is_view_locked: false,
            ..grid_ctx
        };
        let kanban_hits =
            filter_static_items("freeze", Locale::En, kanban_ctx, &[], "todos", &[], None);
        assert!(!kanban_hits.iter().any(|i| matches!(
            i.command,
            PaletteCommand::Action(PaletteActionId::ToggleFreezeFirstColumn)
        )));
    }

    #[test]
    fn welcome_and_onboarding_palette_actions_are_bilingual_and_always_enabled() {
        let ro_ctx = PaletteActionContext {
            is_read_only: true,
            is_blocking_grid: true,
            has_active_table: false,
            is_tree_view: false,
            is_kanban_view: false,
            is_view_locked: false,
            can_undo: false,
            can_redo: false,
            is_macos: false,
        };
        assert_eq!(action_disabled_reason(PaletteActionId::OpenWelcome, ro_ctx), None);
        assert_eq!(
            action_disabled_reason(PaletteActionId::StartOnboarding, ro_ctx),
            None
        );

        let welcome_en =
            filter_static_items("templates", Locale::En, ro_ctx, &[], "", &[], None);
        assert!(welcome_en.iter().any(|i| matches!(
            i.command,
            PaletteCommand::Action(PaletteActionId::OpenWelcome)
        )));

        let guide_zh = filter_static_items("上手引导", Locale::ZhCn, ro_ctx, &[], "", &[], None);
        assert!(guide_zh.iter().any(|i| matches!(
            i.command,
            PaletteCommand::Action(PaletteActionId::StartOnboarding)
        )));
    }

    #[test]
    fn workspace_palette_items_filter_and_never_expose_passwords() {
        let workspaces = vec![
            WorkspaceProfile {
                id: "default".to_string(),
                name: "Default".to_string(),
                kind: teabloom_core::WorkspaceKind::Postgres,
                database_url: "postgres://user:topsecret@db1.internal:5432/personal".to_string(),
                actor_name: None,
            },
            WorkspaceProfile {
                id: "warehouse".to_string(),
                name: "Warehouse Ops".to_string(),
                kind: teabloom_core::WorkspaceKind::Postgres,
                database_url: "postgres://ops:anothersecret@db2.internal:5432/wms".to_string(),
                actor_name: Some("Alice".to_string()),
            },
        ];

        let hits = filter_workspace_items("warehouse", Locale::En, &workspaces, Some("default"));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].category, PaletteCategory::Workspaces);
        assert_eq!(hits[0].title, "Warehouse Ops");
        assert_eq!(hits[0].subtitle.as_deref(), Some("db2.internal:5432/wms"));
        assert!(!hits[0].subtitle.as_deref().unwrap().contains("anothersecret"));
        assert!(hits[0].badge.is_none());

        let all = filter_workspace_items("", Locale::En, &workspaces, Some("default"));
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].badge.as_deref(), Some("Current"));
    }

    #[test]
    fn lock_view_action_toggles_title_and_disables_view_config_actions() {
        let unlocked_ctx = PaletteActionContext {
            is_read_only: false,
            is_blocking_grid: false,
            has_active_table: true,
            is_tree_view: true,
            is_kanban_view: false,
            is_view_locked: false,
            can_undo: false,
            can_redo: false,
            is_macos: false,
        };
        let unlocked_hits =
            filter_static_items("锁定", Locale::ZhCn, unlocked_ctx, &[], "todos", &[], None);
        let lock_item = unlocked_hits
            .iter()
            .find(|i| i.command == PaletteCommand::Action(PaletteActionId::ToggleLockView))
            .expect("lock action present");
        assert_eq!(lock_item.title, Locale::ZhCn.palette_act_lock_view());
        assert!(lock_item.disabled_reason.is_none());

        let locked_ctx = PaletteActionContext {
            is_view_locked: true,
            ..unlocked_ctx
        };
        let locked_hits =
            filter_static_items("unlock", Locale::En, locked_ctx, &[], "todos", &[], None);
        let unlock_item = locked_hits
            .iter()
            .find(|i| i.command == PaletteCommand::Action(PaletteActionId::ToggleLockView))
            .expect("unlock action present");
        assert_eq!(unlock_item.title, Locale::En.palette_act_unlock_view());
        assert!(unlock_item.disabled_reason.is_none());

        assert_eq!(
            action_disabled_reason(PaletteActionId::ToggleFreezeFirstColumn, locked_ctx),
            Some(PaletteDisabledReason::ViewLocked)
        );
        assert_eq!(
            action_disabled_reason(PaletteActionId::ToggleRowNumbers, locked_ctx),
            Some(PaletteDisabledReason::ViewLocked)
        );
        assert_eq!(
            action_disabled_reason(PaletteActionId::FocusFilter, locked_ctx),
            Some(PaletteDisabledReason::ViewLocked)
        );

        let ro_ctx = PaletteActionContext {
            is_read_only: true,
            ..locked_ctx
        };
        assert_eq!(
            action_disabled_reason(PaletteActionId::ToggleLockView, ro_ctx),
            Some(PaletteDisabledReason::ReadOnly)
        );
    }

    #[test]
    fn duplicate_view_action_searchable_and_enabled_when_locked() {
        let locked_ctx = PaletteActionContext {
            is_read_only: false,
            is_blocking_grid: false,
            has_active_table: true,
            is_tree_view: true,
            is_kanban_view: false,
            is_view_locked: true,
            can_undo: false,
            can_redo: false,
            is_macos: false,
        };

        // Searchable in Chinese and enabled even when the active view is locked.
        let zh_hits =
            filter_static_items("复制视图", Locale::ZhCn, locked_ctx, &[], "todos", &[], None);
        let zh_item = zh_hits
            .iter()
            .find(|i| i.command == PaletteCommand::Action(PaletteActionId::DuplicateView))
            .expect("duplicate view action present for zh query");
        assert_eq!(zh_item.title, Locale::ZhCn.palette_act_duplicate_view());
        assert!(zh_item.disabled_reason.is_none());

        // Searchable in English and enabled even when locked.
        let en_hits = filter_static_items(
            "duplicate view",
            Locale::En,
            locked_ctx,
            &[],
            "todos",
            &[],
            None,
        );
        let en_item = en_hits
            .iter()
            .find(|i| i.command == PaletteCommand::Action(PaletteActionId::DuplicateView))
            .expect("duplicate view action present for en query");
        assert_eq!(en_item.title, Locale::En.palette_act_duplicate_view());
        assert!(en_item.disabled_reason.is_none());

        // Disabled when read-only, loading, or without an active table.
        assert_eq!(
            action_disabled_reason(
                PaletteActionId::DuplicateView,
                PaletteActionContext {
                    is_read_only: true,
                    ..locked_ctx
                }
            ),
            Some(PaletteDisabledReason::ReadOnly)
        );
        assert_eq!(
            action_disabled_reason(
                PaletteActionId::DuplicateView,
                PaletteActionContext {
                    is_blocking_grid: true,
                    ..locked_ctx
                }
            ),
            Some(PaletteDisabledReason::Loading)
        );
        assert_eq!(
            action_disabled_reason(
                PaletteActionId::DuplicateView,
                PaletteActionContext {
                    has_active_table: false,
                    ..locked_ctx
                }
            ),
            Some(PaletteDisabledReason::NoActiveTable)
        );
    }

    #[test]
    fn open_changelog_action_is_searchable_bilingually_and_always_enabled() {
        let offline_loading_ctx = PaletteActionContext {
            is_read_only: true,
            is_blocking_grid: true,
            has_active_table: false,
            is_tree_view: false,
            is_kanban_view: false,
            is_view_locked: true,
            can_undo: false,
            can_redo: false,
            is_macos: false,
        };

        assert_eq!(
            action_disabled_reason(PaletteActionId::OpenChangelog, offline_loading_ctx),
            None
        );

        for (query, locale) in [
            ("changelog", Locale::En),
            ("release notes", Locale::En),
            ("what's new", Locale::En),
            ("更新日志", Locale::ZhCn),
            ("版本历史", Locale::ZhCn),
            ("新功能", Locale::ZhCn),
        ] {
            let hits =
                filter_static_items(query, locale, offline_loading_ctx, &[], "", &[], None);
            let item = hits
                .iter()
                .find(|i| i.command == PaletteCommand::Action(PaletteActionId::OpenChangelog))
                .unwrap_or_else(|| panic!("expected OpenChangelog hit for query `{query}`"));
            assert_eq!(item.title, locale.palette_act_open_changelog());
            assert!(item.disabled_reason.is_none());
        }
    }
}
