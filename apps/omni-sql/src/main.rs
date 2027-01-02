//! omni-sql: a native SQL IDE. One process: GPUI for the interface, the
//! engine (Tokio) for the databases.

// No console window, in dev builds too. Started from a terminal, the app
// writes its logs there (see `attach_parent_console`); `omni-sql mcp` uses
// the pipes its MCP client gives it.
#![cfg_attr(windows, windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod chrome;
mod commands;
mod completion;
mod dock;
mod documents;
mod dump_dialog;
mod environments;
mod sql_diagnostics;
mod connection_dialog;
mod connection_import;
mod connection_switcher;
mod connections;
mod analyses;
mod csv_dialog;
mod excel_dialog;
mod explorer;
mod history;
mod i18n;
mod info_dialogs;
mod installed_import;
mod notify;
mod plan;
mod loading;
mod logs;
mod mcp;
mod query_tab;
mod related;
mod results;
mod risk_dialog;
mod row_editor;
mod settings;
mod sql_diff;
mod table_dialogs;
mod update;
mod workspace;

use gpui_kit::*;
use omni_engine::Engine;

actions!(omni, [Quit]);

/// A GUI-subsystem process has no console: started from a terminal, it
/// borrows that terminal's so its logs still show. Started from Explorer or
/// with redirected pipes, it changes nothing.
#[cfg(windows)]
fn attach_parent_console() {
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
        fn GetStdHandle(std_handle: u32) -> isize;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    // SAFETY: plain Win32 calls with constant arguments.
    unsafe {
        if GetStdHandle(STD_ERROR_HANDLE) == 0 {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// macOS' menu bar: Quit, and the editing commands, which the system's own
/// dialogs also take from it. The rest is in the window's ☰ menu.
#[cfg(target_os = "macos")]
fn set_menu_bar(cx: &mut App) {
    use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
    use i18n::t;
    cx.set_menus([
        Menu::new("omni-sql").items([MenuItem::action(t("Quit"), Quit)]),
        Menu::new(t("Edit")).items([
            MenuItem::os_action(t("Undo"), Undo, OsAction::Undo),
            MenuItem::os_action(t("Redo"), Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action(t("Cut"), Cut, OsAction::Cut),
            MenuItem::os_action(t("Copy"), Copy, OsAction::Copy),
            MenuItem::os_action(t("Paste"), Paste, OsAction::Paste),
            MenuItem::os_action(t("Select all"), SelectAll, OsAction::SelectAll),
        ]),
    ]);
}

fn main() {
    #[cfg(windows)]
    attach_parent_console();
    let mcp_bridge = std::env::args().nth(1).as_deref() == Some("mcp");
    logs::init(!mcp_bridge);

    // `omni-sql mcp`: what MCP clients launch. Bridges stdio to the running
    // app; it never opens the window or the databases itself.
    if mcp_bridge {
        if let Err(err) = omni_mcp::transport::bridge_stdio(&omni_mcp::transport::default_endpoint_file()) {
            eprintln!("omni-sql mcp: {err:#}");
            std::process::exit(1);
        }
        return;
    }

    let engine = match Engine::open_default() {
        Ok(e) => e,
        Err(err) => {
            tracing::error!("cannot open the app database: {err:#}");
            std::process::exit(1);
        }
    };

    // `omni-sql import-installed`: the Store version's import without the
    // window; the next start merges it. The package test uses it.
    if std::env::args().nth(1).as_deref() == Some("import-installed") {
        if let Err(err) = engine.stage_installed() {
            eprintln!("omni-sql import-installed: {err:#}");
            std::process::exit(1);
        }
        return;
    }

    // Closing the window quits on macOS too: there is one window, and closing
    // it already ended the sessions (`Workspace::finish`).
    gpui_kit::application().with_quit_mode(QuitMode::LastWindowClosed).with_assets(chrome::AppAssets).run(move |cx| {
        gpui_kit::init(cx);
        loading::follow_system_motion(cx);
        workspace::init(cx);
        let settings = settings::Settings::load(&engine);
        i18n::set(settings.language);
        // Format SQL has a shortcut chosen in the settings.
        if !settings::bind_format_shortcut(None, &settings.format_shortcut, cx) {
            settings::bind_format_shortcut(None, settings::DEFAULT_FORMAT_SHORTCUT, cx);
        }
        cx.set_global(settings);
        cx.set_global(environments::Environments::load(&engine));
        cx.bind_keys([KeyBinding::new(workspace::primary!("q"), Quit, None)]);
        #[cfg(target_os = "macos")]
        set_menu_bar(cx);
        cx.on_action(|_: &Quit, cx| workspace::quit(cx));
        cx.on_app_quit(|_| {
            logs::closed();
            async {}
        })
        .detach();
        // The window opens where it was closed, kept inside a screen.
        let min = size(px(900.), px(560.));
        let bounds = dock::initial_window_bounds(&engine, size(px(1440.), px(900.)), min, cx);
        let options = WindowOptions {
            // Own title bar (logo, connection pill, window buttons), as the old app.
            window_bounds: Some(bounds),
            titlebar: Some(TitlebarOptions { title: Some("omni-sql".into()), ..gpui_kit::component::TitleBar::title_bar_options() }),
            window_min_size: Some(min),
            // Linux finds the window's name and icon in `omni-sql.desktop` by it.
            app_id: Some("omni-sql".into()),
            ..gpui_kit::component::TitleBar::window_options()
        };
        gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| workspace::Workspace::new(engine, window, cx)))
            .detach_and_log_err(cx);
    });
}
