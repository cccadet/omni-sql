//! System notifications (the old app's `desktop-notify.ts`): while the
//! window is in the background, a notification and a flashing taskbar
//! entry when an MCP client asks for approval or a long query finishes.

use std::time::Duration;

use gpui_kit::*;

/// Queries shorter than this finish before the user has switched away.
pub const LONG_QUERY: Duration = Duration::from_secs(10);

/// Notifies only when enabled and the window is not in front: in front of
/// the user the window itself is enough. Failures are ignored.
pub fn desktop(title: &str, body: &str, window: &mut Window, cx: &App) {
    if !crate::settings::Settings::get(cx).desktop_notifications || window.is_window_active() {
        return;
    }
    window.request_attention();
    let (title, body) = (title.to_string(), body.to_string());
    // Showing can block on the system's notification service.
    std::thread::spawn(move || {
        match notify_rust::Notification::new().appname("omni-sql").summary(&title).body(&body).show() {
            Ok(_) => tracing::info!("desktop notification shown: {title}"),
            Err(e) => tracing::warn!("desktop notification failed: {e}"),
        }
    });
}
