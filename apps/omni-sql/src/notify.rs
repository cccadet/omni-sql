//! System notifications (the old app's `desktop-notify.ts`): while the
//! window is in the background, a notification and a flashing taskbar
//! entry when an MCP client asks for approval or a long query finishes.

use crate::i18n::t;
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

/// In-window notice that a file was written, with buttons to open it in its
/// app or show it in its folder, as the old export notice. Goes away by itself: it covers the tabs.
pub fn file_written(message: String, path: std::path::PathBuf, window: &mut Window, cx: &mut App) {
    use gpui_kit::component::button::{Button, ButtonVariants as _};
    use gpui_kit::component::notification::Notification;
    use gpui_kit::component::{h_flex, v_flex, Sizable as _, WindowExt as _};
    let note = Notification::new().autohide(true).content(move |_, _, _| {
        let (open, reveal) = (path.clone(), path.clone());
        v_flex()
            .gap_2()
            .child(message.clone())
            .child(
                h_flex()
                    .gap_2()
                    .child(Button::new("file-open").xsmall().primary().label(t("Open")).on_click(move |_, _, cx| cx.open_with_system(&open)))
                    .child(Button::new("file-reveal").xsmall().outline().label(t("Show in folder")).on_click(move |_, _, cx| cx.reveal_path(&reveal))),
            )
            .into_any_element()
    });
    window.push_notification(note, cx);
}
