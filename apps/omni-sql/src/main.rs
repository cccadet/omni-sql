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
mod csv_dialog;
mod explorer;
mod history;
mod i18n;
mod info_dialogs;
mod notify;
mod plan;
mod loading;
mod mcp;
mod query_tab;
mod related;
mod results;
mod risk_dialog;
mod row_editor;
mod settings;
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

fn main() {
    #[cfg(windows)]
    attach_parent_console();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("OMNI_SQL_LOG").unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();

    // `omni-sql mcp`: what MCP clients launch. Bridges stdio to the running
    // app; it never opens the window or the databases itself.
    if std::env::args().nth(1).as_deref() == Some("mcp") {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
        if let Err(err) = runtime.block_on(omni_mcp::transport::bridge_stdio(&omni_mcp::transport::default_endpoint_file())) {
            eprintln!("omni-sql mcp: {err:#}");
            std::process::exit(1);
        }
        return;
    }

    let engine = match Engine::open_default() {
        Ok(e) => e,
        Err(err) => {
            eprintln!("omni-sql: cannot open the app database: {err:#}");
            std::process::exit(1);
        }
    };

    gpui_kit::application().with_assets(chrome::AppAssets).run(move |cx| {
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
        cx.bind_keys([KeyBinding::new("ctrl-q", Quit, None)]);
        cx.on_action(|_: &Quit, cx| workspace::quit(cx));
        // The window opens where it was closed, kept inside a screen.
        let min = size(px(900.), px(560.));
        let bounds = dock::initial_window_bounds(&engine, size(px(1440.), px(900.)), min, cx);
        let options = WindowOptions {
            // Own title bar (logo, connection pill, window buttons), as the old app.
            window_bounds: Some(bounds),
            titlebar: Some(TitlebarOptions { title: Some("omni-sql".into()), ..gpui_kit::component::TitleBar::title_bar_options() }),
            window_min_size: Some(min),
            ..gpui_kit::component::TitleBar::window_options()
        };
        gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| workspace::Workspace::new(engine, window, cx)))
            .detach_and_log_err(cx);
    });
}
