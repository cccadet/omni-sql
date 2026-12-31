//! Excel import: which sheet and cells to read, with a preview of the first
//! rows. An unknown sheet fails with the names that exist.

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
use omni_engine::omni_analysis::{CsvPreview, ExcelOptions};
use omni_engine::Engine;

pub type OnExcel = Rc<dyn Fn(ExcelOptions, &mut Window, &mut App)>;

const HEADERS: [(&str, Option<bool>); 3] = [(n("Detect"), None), (n("First row"), Some(true)), (n("No header"), Some(false))];

pub struct ExcelImport {
    engine: Engine,
    path: PathBuf,
    sheet: Entity<InputState>,
    range: Entity<InputState>,
    header: usize,
    preview: Option<(ExcelOptions, Result<CsvPreview, String>)>,
    generation: u64,
    on_done: OnExcel,
    _subs: [Subscription; 2],
}

impl ExcelImport {
    pub fn open(engine: Engine, path: PathBuf, on_done: OnExcel, window: &mut Window, cx: &mut App) {
        let view = cx.new(|cx| {
            let sheet = cx.new(|cx| InputState::new(window, cx).placeholder(t("First sheet")));
            let range = cx.new(|cx| InputState::new(window, cx).placeholder("A1:F200"));
            let subs = [&sheet, &range].map(|input| {
                cx.subscribe_in(input, window, |this: &mut Self, _, e: &InputEvent, window, cx| {
                    if matches!(e, InputEvent::Change) {
                        this.reload(window, cx);
                    }
                })
            });
            let mut this = ExcelImport { engine, path, sheet, range, header: 0, preview: None, generation: 0, on_done, _subs: subs };
            this.reload(window, cx);
            this
        });
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(t("Import Excel")).w(px(760.)).child(view.clone()));
    }

    fn options(&self, cx: &App) -> ExcelOptions {
        let text = |input: &Entity<InputState>| Some(input.read(cx).value().trim().to_string()).filter(|v| !v.is_empty());
        ExcelOptions { sheet: text(&self.sheet), range: text(&self.range), header: HEADERS[self.header].1 }
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        self.generation += 1;
        let (generation, options, path, engine) = (self.generation, self.options(cx), self.path.clone(), self.engine.clone());
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(400)).await;
            if this.read_with(cx, |this, _| this.generation != generation).unwrap_or(true) {
                return;
            }
            let result = match engine.preview_excel(path, options.clone()).await {
                Ok(r) => r.map_err(|e| format!("{e:#}")),
                Err(_) => return,
            };
            this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.preview = Some((options, result));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }
}

impl Render for ExcelImport {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let options = self.options(cx);
        let current = self.preview.as_ref().filter(|(o, _)| *o == options).map(|(_, r)| r);
        let ready = matches!(current, Some(Ok(_)));
        let this = cx.entity().downgrade();
        let header = self.header;
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_3()
            .children(self.path.file_name().map(|n| div().text_sm().font_weight(FontWeight::SEMIBOLD).child(n.to_string_lossy().to_string())))
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(t("Sheet"))
                    .child(div().w(px(180.)).child(Input::new(&self.sheet).small()))
                    .child(t("Cells"))
                    .child(div().w(px(120.)).child(Input::new(&self.range).small()))
                    .child(t("Column names"))
                    .child(Button::new("excel-header").outline().small().label(t_dyn(HEADERS[header].0)).icon(IconName::ChevronDown).dropdown_menu(
                        move |mut menu, _, _| {
                            for (i, (label, _)) in HEADERS.iter().enumerate() {
                                let this = this.clone();
                                menu = menu.item(PopupMenuItem::new(t_dyn(label)).checked(i == header).on_click(move |_, window, cx| {
                                    this.update(cx, |v, cx| {
                                        v.header = i;
                                        v.reload(window, cx);
                                    })
                                    .ok();
                                }));
                            }
                            menu
                        },
                    )),
            )
            .when(current.is_none(), |el| el.child(div().text_sm().text_color(muted).child(t("Reading preview…"))))
            .when_some(current, |el, result| match result {
                Err(e) => el.child(div().text_sm().text_color(cx.theme().danger).child(tr!("Preview failed: {error}", error = e))),
                Ok(p) => el
                    .child(div().text_xs().text_color(muted).child(format!(
                        "{}{}",
                        tr!("{rows} rows, {columns} columns", rows = p.rows.len(), columns = p.columns.len()),
                        if p.rows_more_available { t(" (more in the file)") } else { "" },
                    )))
                    .child(crate::csv_dialog::CsvOptions::preview_table(p, cx)),
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("excel-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("excel-ok").primary().label(t("Import")).disabled(!ready).on_click(cx.listener(|this, _, window, cx| {
                        window.close_dialog(cx);
                        (this.on_done)(this.options(cx), window, cx);
                    }))),
            )
    }
}
