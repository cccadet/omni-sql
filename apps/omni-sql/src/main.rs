//! omni-sql: a native SQL IDE. One process: GPUI for the interface, the
//! engine (Tokio) for the databases.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod commands;
mod completion;
mod dump_dialog;
mod environments;
mod sql_diagnostics;
mod connection_dialog;
mod connection_import;
mod csv_dialog;
mod explorer;
mod history;
mod info_dialogs;
mod notify;
mod mcp;
mod query_tab;
mod related;
mod results;
mod row_editor;
mod settings;
mod table_dialogs;
mod workspace;

use gpui_kit::*;
use omni_engine::Engine;

actions!(omni, [Quit]);

fn main() {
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

    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
        gpui_kit::init(cx);
        workspace::init(cx);
        cx.set_global(settings::Settings::load(&engine));
        cx.set_global(environments::Environments::load(&engine));
        cx.bind_keys([KeyBinding::new("ctrl-q", Quit, None)]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("omni-sql".into()), ..Default::default() }),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| cx.new(|cx| workspace::Workspace::new(engine, window, cx)))
            .detach_and_log_err(cx);
    });
}
