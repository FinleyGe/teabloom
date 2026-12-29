mod command_palette;
mod date_picker;
mod delegate;
mod formula_autocomplete;
mod i18n;
#[cfg(not(target_family = "wasm"))]
mod macos_icon;
mod markdown_editor;
mod panels;
#[cfg(not(target_family = "wasm"))]
mod plugins;
mod runtime;
mod sheets;
mod theme;
mod undo;
mod web_platform;
mod widgets;
mod workspace;

use std::borrow::Cow;

#[cfg(not(target_family = "wasm"))]
use gpui_kit::{Menu, MenuItem};
use gpui_kit::{
    App, AppContext as _, AssetSource, Bounds, Global, KeyBinding, Result as GpuiResult,
    SharedString, Size, TitlebarOptions, WindowBounds, WindowOptions, assets, init, open_window,
    px,
};
#[cfg(not(target_family = "wasm"))]
use teabloom_core::TeabloomConfig;

assets::icon_assets!(
    AppIconAssets,
    [
        ArrowDown,
        ArrowDownUp,
        ArrowLeft,
        ArrowUp,
        ArrowUpRight,
        Calendar,
        ChartBar,
        ChartColumn,
        ChartPie,
        Check,
        ChevronDown,
        ChevronLeft,
        ChevronRight,
        ChevronUp,
        ChevronsLeft,
        ChevronsRight,
        ChevronsUpDown,
        CircleCheck,
        CircleDot,
        CircleX,
        ClipboardPaste,
        Clock,
        Close,
        Code,
        Copy,
        CopyPlus,
        CornerDownRight,
        Database,
        Download,
        Ellipsis,
        ExternalLink,
        Eye,
        EyeOff,
        FileDown,
        FileText,
        FileUp,
        FoldVertical,
        FolderOpen,
        GripVertical,
        HardDrive,
        Hash,
        Image,
        Info,
        Kanban,
        Keyboard,
        Languages,
        Leaf,
        Link2,
        ListChecks,
        ListIndentDecrease,
        ListIndentIncrease,
        ListTree,
        Lock,
        LockOpen,
        Maximize2,
        Minus,
        Moon,
        PanelLeft,
        PanelRight,
        Paperclip,
        Pencil,
        Plus,
        Puzzle,
        Redo2,
        RefreshCw,
        Search,
        Settings,
        Settings2,
        ShieldAlert,
        ShieldCheck,
        SlidersHorizontal,
        SortAscending,
        SortDescending,
        SquareCheck,
        SquareFunction,
        Sun,
        Table2,
        Tags,
        Terminal,
        Trash,
        TriangleAlert,
        Type,
        Undo2,
        UnfoldVertical,
        Upload,
    ]
);

struct TeabloomAssets;

impl AssetSource for TeabloomAssets {
    fn load(&self, path: &str) -> GpuiResult<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = AppIconAssets.load(path)? {
            return Ok(Some(bytes));
        }
        #[cfg(not(target_family = "wasm"))]
        {
            assets::Assets.load(path)
        }
        #[cfg(target_family = "wasm")]
        {
            Ok(None)
        }
    }

    fn list(&self, path: &str) -> GpuiResult<Vec<SharedString>> {
        #[cfg(not(target_family = "wasm"))]
        {
            let mut items = assets::Assets.list(path)?;
            for extra in AppIconAssets.list(path)? {
                if !items.contains(&extra) {
                    items.push(extra);
                }
            }
            Ok(items)
        }
        #[cfg(target_family = "wasm")]
        {
            AppIconAssets.list(path)
        }
    }
}

use crate::i18n::I18n;
#[cfg(not(target_family = "wasm"))]
use crate::i18n::Locale;
use crate::panels::register_builtin_panels;
use crate::runtime::TokioBridge;
use crate::workspace::{
    AddChildRow, AddSiblingRow, CancelEditCell, CloseSettings, CollapseAllRows, CopySelection,
    DeleteSelectedRow, DuplicateSelectedRows, ExpandAllRows, ExtendSelectionDown,
    ExtendSelectionUp, FocusFilter, IndentRow, MoveRowDown, MoveRowUp, OpenSettings, OutdentRow,
    PasteSelection, RedoAction, RefreshTable, SelectAllRows, StartEditCell, ToggleCommandPalette,
    ToggleExpandSelected, ToggleLeftSidebar, ToggleRightDock, ToggleRowSelection, UndoAction,
    WorkspaceView,
};
#[cfg(not(target_family = "wasm"))]
use crate::workspace::{
    CheckForUpdates, OpenChangelog, OpenMainWindow, OpenWelcome, QuitApp, StartOnboarding,
    ToggleDarkMode, ToggleFreezeFirstColumn, ToggleLockView, ToggleRowNumbers,
};

#[derive(Debug, Default)]
struct MainWindowOpenGuard {
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    opening: bool,
}

impl Global for MainWindowOpenGuard {}

#[cfg(not(target_family = "wasm"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReopenDecision {
    ActivateExisting,
    SkipAlreadyOpening,
    OpenNewWindow,
}

#[cfg(not(target_family = "wasm"))]
fn decide_reopen_action(open_window_count: usize, opening_in_flight: bool) -> ReopenDecision {
    if open_window_count > 0 {
        ReopenDecision::ActivateExisting
    } else if opening_in_flight {
        ReopenDecision::SkipAlreadyOpening
    } else {
        ReopenDecision::OpenNewWindow
    }
}

#[cfg(not(target_family = "wasm"))]
fn should_quit_on_last_window_closed(is_macos: bool, remaining_windows: usize) -> bool {
    !is_macos && remaining_windows == 0
}

fn set_main_window_opening(cx: &mut App, opening: bool) {
    cx.set_global(MainWindowOpenGuard { opening });
}

#[cfg(not(target_family = "wasm"))]
fn is_main_window_opening(cx: &App) -> bool {
    cx.try_global::<MainWindowOpenGuard>()
        .is_some_and(|guard| guard.opening)
}

fn open_main_window(tokio: TokioBridge, cx: &mut App) {
    set_main_window_opening(cx, true);

    #[cfg(not(target_family = "wasm"))]
    let options = {
        let bounds = Bounds::centered(None, Size::new(px(1440.0), px(880.0)), cx);
        WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("Teabloom".into()),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..WindowOptions::default()
        }
    };

    #[cfg(target_family = "wasm")]
    let options = {
        let _ = (Bounds::<gpui_kit::Pixels>::default(), Size::new(px(0.0), px(0.0)), TitlebarOptions::default(), WindowBounds::default());
        WindowOptions::default()
    };

    let open_task = open_window(options, cx, move |window, cx| {
        let current_pref = theme::current_theme_preference(cx);
        theme::apply_theme_preference(current_pref, Some(window), cx);
        window
            .observe_window_appearance(|window, cx| {
                if theme::current_theme_preference(cx) == theme::ThemePreference::System {
                    theme::apply_theme_preference(theme::ThemePreference::System, Some(window), cx);
                }
            })
            .detach();
        cx.new(|cx| WorkspaceView::new(tokio, window, cx))
    });

    cx.spawn(async move |cx| {
        let result = open_task.await;
        cx.update(|cx| {
            set_main_window_opening(cx, false);
        });
        if let Err(err) = result {
            tracing::error!("Failed to open Teabloom main window: {err:#}");
        }
    })
    .detach();
}

#[cfg(not(target_family = "wasm"))]
fn reopen_or_activate_main_window(tokio: &TokioBridge, cx: &mut App) {
    let windows = cx.windows();
    match decide_reopen_action(windows.len(), is_main_window_opening(cx)) {
        ReopenDecision::ActivateExisting => {
            if let Some(existing) = windows.into_iter().next() {
                let _ = existing.update(cx, |_, window, _| {
                    window.activate_window();
                });
            }
        }
        ReopenDecision::SkipAlreadyOpening => {}
        ReopenDecision::OpenNewWindow => {
            open_main_window(tokio.clone(), cx);
        }
    }
    cx.activate(true);
}

#[cfg(not(target_family = "wasm"))]
pub fn build_app_menus(locale: Locale) -> Vec<Menu> {
    vec![
        Menu::new("Teabloom").items(vec![
            MenuItem::action(locale.menu_open_main_window(), OpenMainWindow),
            MenuItem::separator(),
            MenuItem::action(locale.menu_settings(), OpenSettings),
            MenuItem::action(locale.menu_welcome_templates(), OpenWelcome),
            MenuItem::action(locale.menu_quick_start_guide(), StartOnboarding),
            MenuItem::action(locale.menu_check_updates(), CheckForUpdates),
            MenuItem::action(locale.menu_changelog(), OpenChangelog),
            MenuItem::separator(),
            MenuItem::action(locale.menu_quit(), QuitApp),
        ]),
        Menu::new(locale.menu_edit()).items(vec![
            MenuItem::action(locale.menu_undo(), UndoAction),
            MenuItem::action(locale.menu_redo(), RedoAction),
            MenuItem::separator(),
            MenuItem::action(locale.btn_copy(), CopySelection),
            MenuItem::action(locale.btn_paste(), PasteSelection),
            MenuItem::action(locale.btn_duplicate(), DuplicateSelectedRows),
            MenuItem::action(locale.menu_select_all(), SelectAllRows),
            MenuItem::separator(),
            MenuItem::action(locale.btn_delete(), DeleteSelectedRow),
        ]),
        Menu::new(locale.menu_view()).items(vec![
            MenuItem::action(locale.menu_command_palette(), ToggleCommandPalette),
            MenuItem::separator(),
            MenuItem::action(locale.menu_toggle_left_sidebar(), ToggleLeftSidebar),
            MenuItem::action(locale.menu_toggle_right_dock(), ToggleRightDock),
            MenuItem::action(locale.menu_row_numbers(), ToggleRowNumbers),
            MenuItem::action(locale.menu_freeze_first_column(), ToggleFreezeFirstColumn),
            MenuItem::action(locale.menu_toggle_lock_view(), ToggleLockView),
            MenuItem::action(locale.menu_toggle_dark_mode(), ToggleDarkMode),
            MenuItem::separator(),
            MenuItem::action(locale.expand_all(), ExpandAllRows),
            MenuItem::action(locale.collapse_all(), CollapseAllRows),
        ]),
    ]
}

fn bind_shared_keys(cx: &mut App) {
    let mut bindings = vec![
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("ctrl-,", OpenSettings, None),
        KeyBinding::new("cmd-k", ToggleCommandPalette, None),
        KeyBinding::new("ctrl-k", ToggleCommandPalette, None),
        KeyBinding::new(
            "escape",
            CloseSettings,
            Some("TeabloomSettings && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-z",
            UndoAction,
            Some("TeabloomWorkspace && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-z",
            UndoAction,
            Some("TeabloomWorkspace && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-shift-z",
            RedoAction,
            Some("TeabloomWorkspace && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-shift-z",
            RedoAction,
            Some("TeabloomWorkspace && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-y",
            RedoAction,
            Some("TeabloomWorkspace && !Input && !Editor"),
        ),
        KeyBinding::new("cmd-f", FocusFilter, Some("TeabloomWorkspace")),
        KeyBinding::new("ctrl-f", FocusFilter, Some("TeabloomWorkspace")),
        KeyBinding::new(
            "cmd-r",
            RefreshTable,
            Some("TeabloomWorkspace && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-r",
            RefreshTable,
            Some("TeabloomWorkspace && !Input && !Editor"),
        ),
        KeyBinding::new(
            "enter",
            StartEditCell,
            Some("TeabloomGrid && DataTable && !Input && !Editor"),
        ),
        KeyBinding::new(
            "f2",
            StartEditCell,
            Some("TeabloomGrid && DataTable && !Input && !Editor"),
        ),
        KeyBinding::new(
            "escape",
            CancelEditCell,
            Some("TeabloomGrid && DataTable && !Editor"),
        ),
        KeyBinding::new(
            "escape",
            CancelEditCell,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "space",
            ToggleExpandSelected,
            Some("TeabloomGrid && DataTable && !Input && !Editor"),
        ),
        KeyBinding::new(
            "shift-space",
            ToggleRowSelection,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-a",
            SelectAllRows,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-a",
            SelectAllRows,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "shift-up",
            ExtendSelectionUp,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "shift-down",
            ExtendSelectionDown,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-c",
            CopySelection,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-c",
            CopySelection,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-v",
            PasteSelection,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-v",
            PasteSelection,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-d",
            DuplicateSelectedRows,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-d",
            DuplicateSelectedRows,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-shift-e",
            ExpandAllRows,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-shift-e",
            ExpandAllRows,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-shift-c",
            CollapseAllRows,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-shift-c",
            CollapseAllRows,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-n",
            AddSiblingRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-n",
            AddSiblingRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-shift-n",
            AddChildRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-shift-n",
            AddChildRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-backspace",
            DeleteSelectedRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-backspace",
            DeleteSelectedRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "delete",
            DeleteSelectedRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "alt-up",
            MoveRowUp,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "alt-down",
            MoveRowDown,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-]",
            IndentRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-]",
            IndentRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "cmd-[",
            OutdentRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
        KeyBinding::new(
            "ctrl-[",
            OutdentRow,
            Some("TeabloomGrid && !Input && !Editor"),
        ),
    ];

    // On Web browsers, both macOS (cmd) and Windows/Linux (ctrl) users share one WASM bundle,
    // so bind both sidebar/dock toggle modifiers. On desktop, bind OS-native modifiers plus
    // window/quit actions.
    #[cfg(target_family = "wasm")]
    {
        bindings.extend([
            KeyBinding::new(
                "cmd-b",
                ToggleLeftSidebar,
                Some("TeabloomWorkspace && !Input && !Editor"),
            ),
            KeyBinding::new(
                "ctrl-b",
                ToggleLeftSidebar,
                Some("TeabloomWorkspace && !Input && !Editor"),
            ),
            KeyBinding::new("cmd-alt-b", ToggleRightDock, Some("TeabloomWorkspace")),
            KeyBinding::new("ctrl-alt-b", ToggleRightDock, Some("TeabloomWorkspace")),
        ]);
    }

    #[cfg(not(target_family = "wasm"))]
    {
        bindings.extend([
            KeyBinding::new("cmd-n", OpenMainWindow, None),
            KeyBinding::new("cmd-q", QuitApp, None),
            KeyBinding::new("ctrl-q", QuitApp, None),
            #[cfg(target_os = "macos")]
            KeyBinding::new(
                "cmd-b",
                ToggleLeftSidebar,
                Some("TeabloomWorkspace && !Input && !Editor"),
            ),
            #[cfg(not(target_os = "macos"))]
            KeyBinding::new(
                "ctrl-b",
                ToggleLeftSidebar,
                Some("TeabloomWorkspace && !Input && !Editor"),
            ),
            #[cfg(target_os = "macos")]
            KeyBinding::new("cmd-alt-b", ToggleRightDock, Some("TeabloomWorkspace")),
            #[cfg(not(target_os = "macos"))]
            KeyBinding::new("ctrl-alt-b", ToggleRightDock, Some("TeabloomWorkspace")),
        ]);
    }

    cx.bind_keys(bindings);
}

#[cfg(not(target_family = "wasm"))]
pub fn run_desktop() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let tokio = TokioBridge::new();

    let app = gpui_kit::application().with_assets(TeabloomAssets);
    let reopen_tokio = tokio.clone();
    app.on_reopen(move |cx| {
        reopen_or_activate_main_window(&reopen_tokio, cx);
    });

    app.run(move |cx| {
        init(cx);
        gpui_shell::init(cx);
        zorite_editor::bind_keys(cx);
        let initial_theme_pref = theme::ThemePreference::from_config_str(
            TeabloomConfig::load_theme_preference().as_deref(),
        );
        theme::apply_theme_preference(initial_theme_pref, None, cx);
        macos_icon::install_app_icon();

        let initial_i18n = I18n::from_config(TeabloomConfig::load_locale_preference().as_deref());
        let initial_locale = initial_i18n.locale;
        cx.set_global(initial_i18n);

        register_builtin_panels(cx);

        let open_action_tokio = tokio.clone();
        cx.on_action(move |_: &OpenMainWindow, cx| {
            reopen_or_activate_main_window(&open_action_tokio, cx);
        });
        cx.on_action(|_: &QuitApp, cx| cx.quit());
        cx.on_window_closed(|cx, _window_id| {
            if should_quit_on_last_window_closed(cfg!(target_os = "macos"), cx.windows().len()) {
                cx.quit();
            }
        })
        .detach();
        cx.set_menus(build_app_menus(initial_locale));

        bind_shared_keys(cx);

        open_main_window(tokio, cx);
        cx.activate(true);
    });
}

/// Browser WASM entry point for Teabloom.
///
/// Explicitly constructs `WebPlatform::new_with_backend_and_font_fallback` with
/// `allow_multi_threading = false` (no COOP/COEP required), `WebBackendPreference::Auto`
/// (WebGPU with automatic WebGL2 fallback), and `CanvasFontFallback::EmojiAndCjk`
/// (0-byte CJK font download using host OS fonts), plus embedded `AppIconAssets`.
#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn start_teabloom_web(font_bytes: Option<js_sys::Uint8Array>) {
    use std::rc::Rc;

    use gpui_kit::Application;
    use gpui_kit::web::{CanvasFontFallback, WebBackendPreference, WebPlatform};

    gpui_kit::web::init_logging();

    let extra_font: Option<Vec<u8>> = font_bytes.map(|arr| {
        let mut buf = vec![0u8; arr.length() as usize];
        arr.copy_to(&mut buf);
        buf
    });

    let platform = WebPlatform::new_with_backend_and_font_fallback(
        false,
        WebBackendPreference::Auto,
        CanvasFontFallback::EmojiAndCjk,
    );
    let tokio = TokioBridge::new();

    Application::with_platform(Rc::new(platform))
        .with_assets(TeabloomAssets)
        .run(move |cx| {
            if let Some(bytes) = extra_font
                && !bytes.is_empty()
                && let Err(err) = cx.text_system().add_fonts(vec![Cow::Owned(bytes)])
            {
                tracing::warn!("Failed to register preloaded web Latin font: {err:#}");
            }

            init(cx);
            zorite_editor::bind_keys(cx);

            let initial_theme_pref = theme::ThemePreference::from_config_str(
                web_platform::load_web_pref("theme").as_deref(),
            );
            theme::apply_theme_preference(initial_theme_pref, None, cx);

            let initial_i18n = I18n::from_config(web_platform::load_web_pref("locale").as_deref());
            cx.set_global(initial_i18n);

            register_builtin_panels(cx);
            bind_shared_keys(cx);

            open_main_window(tokio, cx);
            cx.activate(true);
        });
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use gpui_kit::assets::IconName;

    #[test]
    fn teabloom_assets_resolve_all_app_and_default_icons() {
        let icons = [
            IconName::ArrowDown,
            IconName::ArrowDownUp,
            IconName::ArrowLeft,
            IconName::ArrowUp,
            IconName::ArrowUpRight,
            IconName::Calendar,
            IconName::ChartBar,
            IconName::ChartColumn,
            IconName::ChevronDown,
            IconName::ChevronLeft,
            IconName::ChevronRight,
            IconName::ChevronUp,
            IconName::ChevronsLeft,
            IconName::ChevronsRight,
            IconName::ChevronsUpDown,
            IconName::CircleCheck,
            IconName::CircleDot,
            IconName::CircleX,
            IconName::Copy,
            IconName::CopyPlus,
            IconName::CornerDownRight,
            IconName::Database,
            IconName::Download,
            IconName::Ellipsis,
            IconName::Eye,
            IconName::EyeOff,
            IconName::FileDown,
            IconName::FileUp,
            IconName::FoldVertical,
            IconName::GripVertical,
            IconName::HardDrive,
            IconName::Hash,
            IconName::Image,
            IconName::Info,
            IconName::Kanban,
            IconName::Keyboard,
            IconName::Languages,
            IconName::Leaf,
            IconName::ListChecks,
            IconName::ListIndentDecrease,
            IconName::ListIndentIncrease,
            IconName::ListTree,
            IconName::Minus,
            IconName::Moon,
            IconName::Paperclip,
            IconName::Pencil,
            IconName::Plus,
            IconName::Redo2,
            IconName::RefreshCw,
            IconName::Settings,
            IconName::Settings2,
            IconName::SlidersHorizontal,
            IconName::SortAscending,
            IconName::SortDescending,
            IconName::SquareCheck,
            IconName::SquareFunction,
            IconName::Sun,
            IconName::Table2,
            IconName::Tags,
            IconName::Terminal,
            IconName::Trash,
            IconName::TriangleAlert,
            IconName::Type,
            IconName::Undo2,
            IconName::UnfoldVertical,
            IconName::Upload,
            // Also verify default gpui-component icons used by Teabloom resolve via AppIconAssets
            IconName::Search,
            IconName::Check,
            IconName::Close,
            IconName::PanelLeft,
            IconName::PanelRight,
            IconName::FileText,
            IconName::ChartPie,
            IconName::Code,
            IconName::Maximize2,
        ];

        for icon in icons {
            let path = icon.path();
            let loaded = AppIconAssets
                .load(path.as_ref())
                .expect("AppIconAssets load should succeed");
            assert!(
                loaded.as_ref().is_some_and(|b| !b.is_empty()),
                "missing embedded SVG asset in AppIconAssets for {:?} at {}",
                icon,
                path
            );
            let loaded_all = TeabloomAssets
                .load(path.as_ref())
                .expect("TeabloomAssets load should succeed");
            assert!(
                loaded_all.as_ref().is_some_and(|b| !b.is_empty()),
                "missing SVG asset for {:?} at {}",
                icon,
                path
            );
        }
    }

    #[test]
    fn reopen_decision_opens_only_when_no_windows_and_not_opening() {
        assert_eq!(
            decide_reopen_action(0, false),
            ReopenDecision::OpenNewWindow
        );
        assert_eq!(
            decide_reopen_action(0, true),
            ReopenDecision::SkipAlreadyOpening
        );
        assert_eq!(
            decide_reopen_action(1, false),
            ReopenDecision::ActivateExisting
        );
        assert_eq!(
            decide_reopen_action(2, true),
            ReopenDecision::ActivateExisting
        );
    }

    #[test]
    fn last_window_closed_quits_only_off_macos() {
        // macOS keeps the app resident in the Dock when all windows close.
        assert!(!should_quit_on_last_window_closed(true, 0));
        assert!(!should_quit_on_last_window_closed(true, 1));
        // Linux / non-macOS quits once the last window closes to avoid headless zombie processes.
        assert!(should_quit_on_last_window_closed(false, 0));
        assert!(!should_quit_on_last_window_closed(false, 1));
    }

    #[test]
    fn app_menus_include_open_main_window_and_quit_in_both_locales() {
        for locale in [Locale::En, Locale::ZhCn] {
            let menus = build_app_menus(locale);
            assert_eq!(menus.len(), 3);
            let app_menu = &menus[0];
            assert_eq!(app_menu.name.as_ref(), "Teabloom");
            assert!(
                app_menu.items.iter().any(|item| matches!(
                    item,
                    MenuItem::Action { name, .. } if name.as_ref() == locale.menu_open_main_window()
                )),
                "Teabloom menu missing Open Main Window for {:?}",
                locale
            );
            assert!(
                app_menu.items.iter().any(|item| matches!(
                    item,
                    MenuItem::Action { name, .. } if name.as_ref() == locale.menu_quit()
                )),
                "Teabloom menu missing Quit for {:?}",
                locale
            );
        }
    }
}
