//! CSV options (the old app's): delimiter for import and export. On import
//! it previews the file's first rows with the chosen delimiter.

use crate::i18n::{n, t, t_dyn, tr};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_engine::omni_analysis::CsvPreview;
use omni_engine::Engine;

pub type OnDelimiter = Rc<dyn Fn(String, &mut Window, &mut App)>;

const CHOICES: [(&str, &str); 4] = [(n("Comma ( , )"), ","), (n("Semicolon ( ; )"), ";"), (n("Tab"), "\t"), (n("Custom…"), "")];
const SHOWN_ROWS: usize = 50;
const SHOWN_CHARS: usize = 300;

/// A single printable ASCII character other than `"`, or a tab.
pub fn valid_delimiter(d: &str) -> bool {
    d == "\t" || (d.len() == 1 && d.bytes().all(|b| (0x20..=0x7e).contains(&b) && b != b'"'))
}

pub struct CsvOptions {
    engine: Engine,
    path: Option<PathBuf>,
    choice: usize,
    custom: Entity<InputState>,
    preview: Option<(String, Result<CsvPreview, String>)>,
    generation: u64,
    on_done: OnDelimiter,
    _sub: Subscription,
}

impl CsvOptions {
    /// `path`: the file being imported (previewed); `None`: an export.
    pub fn open(engine: Engine, path: Option<PathBuf>, on_done: OnDelimiter, window: &mut Window, cx: &mut App) {
        let title = if path.is_some() { t("Import CSV") } else { t("CSV export options") };
        let view = cx.new(|cx| {
            let custom = cx.new(|cx| InputState::new(window, cx).placeholder(t("One character")));
            let sub = cx.subscribe_in(&custom, window, |this: &mut Self, _, e: &InputEvent, window, cx| {
                if matches!(e, InputEvent::Change) {
                    this.reload(window, cx);
                }
            });
            let choice = path.as_deref().map(omni_engine::sniff_delimiter).and_then(|d| CHOICES.iter().position(|(_, c)| *c == d)).unwrap_or(0);
            let mut this = CsvOptions { engine, path, choice, custom, preview: None, generation: 0, on_done, _sub: sub };
            this.reload(window, cx);
            this
        });
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(title).w(px(760.)).child(view.clone()));
    }

    fn delimiter(&self, cx: &App) -> String {
        match CHOICES[self.choice].1 {
            "" => self.custom.read(cx).value().to_string(),
            d => d.to_string(),
        }
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        let Some(path) = self.path.clone() else { return };
        let delimiter = self.delimiter(cx);
        if !valid_delimiter(&delimiter) {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let engine = self.engine.clone();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(250)).await;
            if this.read_with(cx, |this, _| this.generation != generation).unwrap_or(true) {
                return;
            }
            let result = match engine.preview_csv(path, Some(delimiter.clone())).await {
                Ok(r) => r.map_err(|e| format!("{e:#}")),
                Err(_) => return,
            };
            this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.preview = Some((delimiter, result));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn preview_table(p: &CsvPreview, cx: &App) -> impl IntoElement {
        let clip = |s: &str| if s.chars().count() > SHOWN_CHARS { format!("{}…", s.chars().take(SHOWN_CHARS).collect::<String>()) } else { s.to_string() };
        let cell = |text: String, head: bool| {
            div()
                .w(px(140.))
                .flex_shrink_0()
                .px_2()
                .py_1()
                .border_r_1()
                .border_color(cx.theme().border)
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .when(head, |d| d.font_weight(FontWeight::SEMIBOLD))
                .child(text)
        };
        div()
            .id("csv-preview")
            .max_h(px(320.))
            .overflow_scroll()
            .border_1()
            .border_color(cx.theme().border)
            .rounded_md()
            .text_xs()
            .child(
                v_flex()
                    .child(h_flex().bg(cx.theme().secondary).children(p.columns.iter().map(|c| cell(clip(c), true))))
                    .children(p.rows.iter().take(SHOWN_ROWS).map(|row| {
                        h_flex().border_t_1().border_color(cx.theme().border).children(row.iter().map(|v| cell(clip(v.as_deref().unwrap_or("")), false)))
                    })),
            )
    }
}

impl Render for CsvOptions {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let delimiter = self.delimiter(cx);
        let valid = valid_delimiter(&delimiter);
        let current = self.preview.as_ref().filter(|(d, _)| *d == delimiter).map(|(_, r)| r);
        let loading = self.path.is_some() && valid && current.is_none();
        let this = cx.entity().downgrade();
        let choice = self.choice;
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_3()
            .when_some(self.path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()), |el, name| {
                el.child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(name))
            })
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_sm().child(t("Delimiter")))
                    .child(Button::new("csv-delim").outline().small().label(t_dyn(CHOICES[choice].0)).icon(IconName::ChevronDown).dropdown_menu(
                        move |mut menu, _, _| {
                            for (i, (label, _)) in CHOICES.iter().enumerate() {
                                let this = this.clone();
                                menu = menu.item(PopupMenuItem::new(t_dyn(label)).checked(i == choice).on_click(move |_, window, cx| {
                                    this.update(cx, |v, cx| {
                                        v.choice = i;
                                        v.reload(window, cx);
                                    })
                                    .ok();
                                }));
                            }
                            menu
                        },
                    ))
                    .when(CHOICES[choice].1.is_empty(), |el| el.child(div().w(px(120.)).child(Input::new(&self.custom).small()))),
            )
            .when(!valid, |el| el.child(div().text_sm().text_color(cx.theme().danger).child(t("Use one printable character (not a double quote) or Tab."))))
            .child(div().text_xs().text_color(muted).child(t("Values containing the delimiter, quotes or line breaks are quoted.")))
            .when(self.path.is_some(), |el| {
                el.when(loading, |el| el.child(div().text_sm().text_color(muted).child(t("Reading preview…"))))
                    .when_some(current, |el, result| match result {
                        Err(e) => el.child(div().text_sm().text_color(cx.theme().danger).child(tr!("Preview failed: {error}", error = e))),
                        Ok(p) => el
                            .child(div().text_xs().text_color(muted).child(format!(
                                "{}{}{}",
                                tr!("{rows} rows, {columns} columns", rows = p.rows.len(), columns = p.columns.len()),
                                if p.rows_more_available { t(" (more in the file)") } else { "" },
                                if p.columns.len() == 1 { t(" · one column: check the delimiter") } else { "" },
                            )))
                            .child(Self::preview_table(p, cx)),
                    })
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("csv-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("csv-ok")
                            .primary()
                            .label(if self.path.is_some() { t("Import") } else { t("Choose destination…") })
                            .disabled(!valid || loading)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                window.close_dialog(cx);
                                (this.on_done)(this.delimiter(cx), window, cx);
                            })),
                    ),
            )
    }
}
