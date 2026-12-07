mod delegate;
mod panels;
mod runtime;
mod sheets;
mod widgets;
mod workspace;

use gpui_kit::{
    AppContext as _, Bounds, KeyBinding, Menu, MenuItem, Size, TitlebarOptions, WindowBounds,
    WindowOptions, application, assets, init, open_window, px,
};

use crate::panels::register_builtin_panels;
use crate::runtime::TokioBridge;
use crate::workspace::{
    AddChildRow, AddSiblingRow, CancelEditCell, DeleteSelectedRow, IndentRow, MoveRowDown,
    MoveRowUp, OutdentRow, QuitApp, StartEditCell, ToggleExpandSelected, WorkspaceView,
};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let tokio = TokioBridge::new();

    application()
        .with_assets(assets::Assets)
        .run(move |cx| {
            init(cx);
            register_builtin_panels(cx);

            cx.on_action(|_: &QuitApp, cx| cx.quit());
            cx.set_menus(vec![
                Menu::new("Teabloom").items(vec![MenuItem::action("Quit Teabloom", QuitApp)]),
            ]);

            cx.bind_keys([
                KeyBinding::new("cmd-q", QuitApp, None),
                KeyBinding::new("ctrl-q", QuitApp, None),
                KeyBinding::new(
                    "enter",
                    StartEditCell,
                    Some("TeabloomGrid && DataTable && !Input"),
                ),
                KeyBinding::new("escape", CancelEditCell, Some("TeabloomGrid && DataTable")),
                KeyBinding::new(
                    "space",
                    ToggleExpandSelected,
                    Some("TeabloomGrid && DataTable && !Input"),
                ),
                KeyBinding::new("cmd-n", AddSiblingRow, Some("TeabloomGrid && !Input")),
                KeyBinding::new("ctrl-n", AddSiblingRow, Some("TeabloomGrid && !Input")),
                KeyBinding::new("cmd-shift-n", AddChildRow, Some("TeabloomGrid && !Input")),
                KeyBinding::new("ctrl-shift-n", AddChildRow, Some("TeabloomGrid && !Input")),
                KeyBinding::new(
                    "cmd-backspace",
                    DeleteSelectedRow,
                    Some("TeabloomGrid && !Input"),
                ),
                KeyBinding::new(
                    "ctrl-backspace",
                    DeleteSelectedRow,
                    Some("TeabloomGrid && !Input"),
                ),
                KeyBinding::new("alt-up", MoveRowUp, Some("TeabloomGrid && !Input")),
                KeyBinding::new("alt-down", MoveRowDown, Some("TeabloomGrid && !Input")),
                KeyBinding::new("cmd-]", IndentRow, Some("TeabloomGrid && !Input")),
                KeyBinding::new("ctrl-]", IndentRow, Some("TeabloomGrid && !Input")),
                KeyBinding::new("cmd-[", OutdentRow, Some("TeabloomGrid && !Input")),
                KeyBinding::new("ctrl-[", OutdentRow, Some("TeabloomGrid && !Input")),
            ]);

            let bounds = Bounds::centered(None, Size::new(px(1440.0), px(880.0)), cx);
            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Teabloom".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..WindowOptions::default()
            };

            let bridge = tokio.clone();
            open_window(options, cx, move |window, cx| {
                cx.new(|cx| WorkspaceView::new(bridge, window, cx))
            })
            .expect("failed to open Teabloom window");

            cx.activate(true);
        });
}
