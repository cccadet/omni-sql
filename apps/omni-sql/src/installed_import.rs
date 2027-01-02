//! Microsoft Store version: brings over the data of the omni-sql installed
//! with the setup or portable copy. The files are copied while the app is
//! open and merged when it opens again (`omni_store::installed`).

use crate::i18n::t;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_engine::omni_store::installed;
use omni_engine::{Engine, StagedImport};

/// Whether there is an installed copy to import from.
pub fn available() -> bool {
    installed::source().is_some()
}

pub struct InstalledImport {
    engine: Engine,
    copying: bool,
    error: Option<String>,
    /// What did not come along; the user reads it before the app reopens.
    staged: Option<StagedImport>,
}

impl InstalledImport {
    /// The first time only.
    pub fn offer(engine: &Engine, window: &mut Window, cx: &mut App) {
        if available() && !engine.store().setting::<bool>(installed::ANSWERED).unwrap_or(false) {
            Self::open(engine.clone(), window, cx);
        }
    }

    pub fn open(engine: Engine, window: &mut Window, cx: &mut App) {
        let view = cx.new(|_| InstalledImport { engine, copying: false, error: None, staged: None });
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(t("Import from the installed omni-sql")).w(px(560.)).child(view.clone())
        });
    }

    fn not_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = self.engine.store().set_setting(installed::ANSWERED, &true) {
            tracing::warn!("saving {}: {e:#}", installed::ANSWERED);
        }
        window.close_dialog(cx);
    }

    fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.copying = true;
        self.error = None;
        cx.notify();
        let engine = self.engine.clone();
        let copy = cx.background_executor().spawn(async move { engine.stage_installed() });
        cx.spawn_in(window, async move |this, cx| {
            let result = copy.await;
            this.update_in(cx, |this, window, cx| {
                this.copying = false;
                match result {
                    Ok(staged) if staged.passwords_missing == 0 && !staged.analysis_kept => Self::reopen(window, cx),
                    Ok(staged) => this.staged = Some(staged),
                    Err(e) if e.to_string() == installed::STILL_OPEN => {
                        this.error = Some(t("The installed omni-sql is open. Close it and try again.").to_string());
                    }
                    Err(e) => {
                        tracing::warn!("importing the installed copy's data: {e:#}");
                        this.error = Some(format!("{e:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn reopen(window: &mut Window, cx: &mut App) {
        window.close_dialog(cx);
        // The dialog closes first: closing the app may ask something.
        cx.defer(crate::workspace::reopen);
    }
}

impl Render for InstalledImport {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let body = v_flex().gap_3().text_sm();
        if let Some(staged) = self.staged {
            return body
                .child(t("The data was copied. omni-sql reopens to finish."))
                .when(staged.passwords_missing > 0, |el| el.child(t("Some passwords could not be copied; they are asked on first use.")))
                .when(staged.analysis_kept, |el| el.child(t("This version already has local analysis data, so it was kept and the installed copy's was not imported.")))
                .child(h_flex().justify_end().child(Button::new("installed-reopen").primary().label(t("Reopen omni-sql")).on_click(|_, window, cx| Self::reopen(window, cx))));
        }
        body.child(t("There is another omni-sql on this computer. Import its connections, saved passwords, folders, tabs, history, settings and local analysis data?"))
            .child(
                div()
                    .text_color(muted)
                    .child(t("Close the other omni-sql first. Its data does not change, and the two do not stay in sync. What both have becomes the imported one. omni-sql reopens at the end.")),
            )
            .when_some(self.error.clone(), |el, e| el.child(div().text_color(cx.theme().danger).child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("installed-later").outline().label(t("Not now")).disabled(self.copying).on_click(cx.listener(|this, _, window, cx| this.not_now(window, cx))))
                    .child(
                        Button::new("installed-import")
                            .primary()
                            .label(if self.copying { t("Importing…") } else { t("Import") })
                            .loading(self.copying)
                            .disabled(self.copying)
                            .on_click(cx.listener(|this, _, window, cx| this.import(window, cx))),
                    ),
            )
    }
}
