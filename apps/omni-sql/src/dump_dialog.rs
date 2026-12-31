//! Dump dialog (the old app's): structure and/or data of a table or of a
//! whole schema, written to a .sql file chosen by the user.

use crate::i18n::{t, tr};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::CancellationToken;
use omni_engine::{DumpRequest, Engine};

pub struct DumpDialog {
    engine: Engine,
    conn: String,
    schema: String,
    tables: Vec<String>,
    views: Vec<String>,
    /// Every table of the schema, which the file then creates too.
    whole_schema: bool,
    structure: bool,
    data: bool,
    limit: Entity<InputState>,
    busy: Option<CancellationToken>,
    message: Option<(bool, String)>,
}

impl DumpDialog {
    /// `table`: one table; `None`: every table of the schema in the cached catalog.
    pub fn open(engine: Engine, conn: String, schema: String, table: Option<String>, window: &mut Window, cx: &mut App) {
        let catalog = engine.catalog(&conn);
        let of_kind = |kind: omni_core::RelationKind| -> Vec<String> {
            let relations = catalog.schemas.iter().filter(|s| s.name == schema).flat_map(|s| s.relations.iter());
            relations.filter(|r| r.kind == kind).map(|r| r.name.clone()).collect()
        };
        let (tables, views) = match &table {
            Some(t) => (vec![t.clone()], vec![]),
            None => (of_kind(omni_core::RelationKind::Table), of_kind(omni_core::RelationKind::View)),
        };
        let whole_schema = table.is_none();
        let title = match &table {
            Some(t) => tr!("Dump {schema}.{table}", schema = schema, table = t),
            None => tr!("Dump schema {schema} ({count} tables)", schema = schema, count = tables.len()),
        };
        let view = cx.new(|cx| DumpDialog {
            engine,
            conn,
            schema,
            tables,
            views,
            whole_schema,
            structure: true,
            data: true,
            limit: cx.new(|cx| InputState::new(window, cx).placeholder(t("All rows"))),
            busy: None,
            message: None,
        });
        window.open_dialog(cx, move |dialog, _, _| {
            // Closing it would hide a dump still being written: Cancel first.
            let writing = view.clone();
            dialog
                .centered()
                .on_ok(crate::chrome::enter_keeps_open)
                .on_cancel(move |_, _, cx| writing.read(cx).busy.is_none())
                .title(title.clone())
                .w(px(460.))
                .child(view.clone())
        });
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let limit = self.limit.read(cx).value().trim().to_string();
        let row_limit = if limit.is_empty() {
            None
        } else {
            match limit.parse::<usize>() {
                Ok(n) if n > 0 => Some(n),
                _ => {
                    self.message = Some((false, t("Row limit must be a positive whole number.").into()));
                    cx.notify();
                    return;
                }
            }
        };
        let name = if self.tables.len() == 1 { format!("{}.{}.sql", self.schema, self.tables[0]) } else { format!("{}.sql", self.schema) };
        let path = cx.prompt_for_new_path(&documents_dir(), Some(&name));
        let token = CancellationToken::new();
        self.busy = Some(token.clone());
        self.message = None;
        cx.notify();
        let (engine, conn) = (self.engine.clone(), self.conn.clone());
        let mut req = DumpRequest { schema: self.schema.clone(), tables: self.tables.clone(), views: self.views.clone(), whole_schema: self.whole_schema, structure: self.structure, data: self.data, row_limit, path: Default::default() };
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(mut path))) = path.await else {
                this.update(cx, |this, cx| {
                    this.busy = None;
                    cx.notify();
                })
                .ok();
                return;
            };
            if path.extension().is_none() {
                path.set_extension("sql");
            }
            req.path = path;
            let result = engine.dump(&conn, req, token.clone()).await;
            this.update(cx, |this, cx| {
                this.busy = None;
                this.message = Some(match result {
                    Ok(Ok(s)) => {
                        let mut text = tr!("{tables} tables, {rows} rows written to {path}", tables = s.tables, rows = s.rows, path = s.path.display());
                        if !s.truncated.is_empty() {
                            text.push_str(&tr!(" · row limit reached in {tables}", tables = s.truncated.join(", ")));
                        }
                        (true, text)
                    }
                    Ok(Err(_)) if token.is_cancelled() => (false, t("Dump cancelled.").into()),
                    Ok(Err(e)) => (false, format!("{e:#}")),
                    Err(_) => (false, t("Cancelled").into()),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

/// Where file dialogs start: the user's documents (the app's own folder is
/// the current directory of an installed app).
pub(crate) fn documents_dir() -> std::path::PathBuf {
    dirs::document_dir().or_else(dirs::home_dir).unwrap_or_default()
}

impl Drop for DumpDialog {
    fn drop(&mut self) {
        if let Some(t) = &self.busy {
            t.cancel();
        }
    }
}

impl Render for DumpDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy.is_some();
        v_flex()
            .gap_3()
            .when(self.tables.is_empty(), |el| el.child(div().text_sm().child(t("No tables in the cached metadata; refresh the connection first."))))
            .child(Checkbox::new("dump-structure").label(t("Structure (CREATE TABLE)")).checked(self.structure).disabled(busy).on_click(cx.listener(
                |this, checked: &bool, _, cx| {
                    this.structure = *checked;
                    cx.notify();
                },
            )))
            .child(Checkbox::new("dump-data").label(t("Data (INSERT)")).checked(self.data).disabled(busy).on_click(cx.listener(
                |this, checked: &bool, _, cx| {
                    this.data = *checked;
                    cx.notify();
                },
            )))
            .when(self.data, |el| {
                el.child(v_flex().gap_1().child(div().text_sm().child(t("Rows per table"))).child(Input::new(&self.limit).disabled(busy)))
            })
            .when_some(self.message.clone(), |el, (ok, text)| {
                el.child(div().text_sm().text_color(if ok { cx.theme().success } else { cx.theme().danger }).child(text))
            })
            .when(busy, |el| el.child(div().text_sm().text_color(cx.theme().muted_foreground).child(t("Writing dump…"))))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("dump-close").outline().label(if busy { t("Cancel") } else { t("Close") }).on_click(cx.listener(
                        |this, _, window, cx| {
                            if let Some(t) = this.busy.take() {
                                t.cancel();
                                cx.notify();
                            } else {
                                window.close_dialog(cx);
                            }
                        },
                    )))
                    .child(
                        Button::new("dump-run")
                            .primary()
                            .label(t("Dump…"))
                            .disabled(busy || self.tables.is_empty() || (!self.structure && !self.data))
                            .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
                    ),
            )
    }
}
