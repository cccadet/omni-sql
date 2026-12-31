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
        let mut note = notify_rust::Notification::new();
        note.appname("omni-sql").summary(&title).body(&body);
        // Without an identity of its own Windows shows it as PowerShell's.
        // The Store version has the package's, and may use no other.
        #[cfg(windows)]
        if let Some(family) = omni_core::paths::package_family() {
            // The application's `Id` in distribution/msix/AppxManifest.xml.
            note.app_id(&format!("{family}!App"));
        } else if register_identity() {
            note.app_id(APP_ID);
        }
        // As omni-sql, with its icon; otherwise macOS shows it as Finder's.
        #[cfg(target_os = "macos")]
        {
            static NAMED: std::sync::Once = std::sync::Once::new();
            NAMED.call_once(|| {
                if let Err(e) = notify_rust::set_application("dev.omnisql") {
                    tracing::warn!("notifications without the app's name: {e}");
                }
            });
        }
        match note.show() {
            Ok(_) => tracing::info!("desktop notification shown: {title}"),
            Err(e) => tracing::warn!("desktop notification failed: {e}"),
        }
    });
}

#[cfg(windows)]
const APP_ID: &str = "dev.omnisql";

/// Names the app for Windows' notifications (`HKCU\Software\Classes\AppUserModelId`).
/// The process keeps its own identity, so a pinned taskbar icon still groups.
#[cfg(windows)]
fn register_identity() -> bool {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegSetKeyValueW(key: isize, sub_key: *const u16, name: *const u16, kind: u32, data: *const u16, bytes: u32) -> i32;
    }
    const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
    const REG_SZ: u32 = 1;
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, name, value) = (wide(&format!("Software\\Classes\\AppUserModelId\\{APP_ID}")), wide("DisplayName"), wide("omni-sql"));
    // SAFETY: the strings end with a null and outlive the call; the size counts it.
    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, value.as_ptr(), (value.len() * 2) as u32) == 0 }
}

/// In-window notice with a button that opens what it tells about.
pub fn with_open(message: String, open: impl Fn(&mut Window, &mut App) + 'static, window: &mut Window, cx: &mut App) {
    use gpui_kit::component::button::{Button, ButtonVariants as _};
    use gpui_kit::component::notification::Notification;
    use gpui_kit::component::{h_flex, v_flex, Sizable as _, WindowExt as _};
    let open = std::rc::Rc::new(open);
    let note = Notification::new().autohide(true).content(move |_, _, _| {
        let open = open.clone();
        v_flex()
            .gap_2()
            .child(message.clone())
            .child(h_flex().child(Button::new("notice-open").xsmall().primary().label(t("Open")).on_click(move |_, window, cx| open(window, cx))))
            .into_any_element()
    });
    window.push_notification(note, cx);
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
