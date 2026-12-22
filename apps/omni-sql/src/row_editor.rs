//! Dialog that edits one result row, or inserts a new one, in the table the
//! result came from. Only changed fields are written; each field can be set
//! to NULL. The engine applies the edit in its own transaction, keyed by the
//! full primary key.

use crate::i18n::{t, tr};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::*;
use gpui_kit::component::Disableable as _;
use omni_core::{CellValue, ResultSet};
use omni_engine::{EditableResult, Engine};
use omni_sql::RowEdit;

/// Why an edit was not kept, in the app's language when it is not the
/// database's own message.
pub fn edit_error(e: &anyhow::Error) -> String {
    if e.is::<omni_engine::SourceChanged>() {
        return t("the connection now points to another database; run the query again before editing its rows").into();
    }
    match e.downcast_ref::<omni_engine::EditConflict>() {
        Some(c) => tr!("the edit would change {affected} rows instead of {expected}; nothing was changed (is the result out of date?)", affected = c.affected, expected = c.expected),
        None => format!("{e:#}"),
    }
}

type OnDone = Rc<dyn Fn(&mut Window, &mut App)>;

/// One line, or several for values that have them (one line would join them).
#[derive(Clone)]
enum Editor {
    Line(Entity<InputState>),
    Lines(Entity<TextareaState>),
}

impl Editor {
    fn new(text: String, window: &mut Window, cx: &mut App) -> Self {
        if text.contains(['\n', '\r']) {
            Self::Lines(cx.new(|cx| TextareaState::new(window, cx).auto_grow(2, 8).default_value(text)))
        } else {
            Self::Line(cx.new(|cx| InputState::new(window, cx).default_value(text)))
        }
    }

    fn text(&self, cx: &App) -> String {
        match self {
            Self::Line(s) => s.read(cx).value().to_string(),
            Self::Lines(s) => s.read(cx).value().to_string(),
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Line(s) => s.update(cx, |s, cx| s.focus(window, cx)),
            Self::Lines(s) => s.update(cx, |s, cx| s.focus(window, cx)),
        }
    }
}

struct Field {
    column: String,
    data_type: String,
    original: Option<CellValue>,
    input: Editor,
    /// The text the field opened with: left as is, the field did not change.
    opened: String,
    null: bool,
    key: bool,
}

pub struct RowEditor {
    engine: Engine,
    conn: String,
    target: EditableResult,
    /// `Some(row)`: edit that row; `None`: insert.
    row: Option<(ResultSet, usize)>,
    fields: Vec<Field>,
    status: Option<String>,
    busy: bool,
}

impl RowEditor {
    /// Opens the dialog. `focus_column` is the table column to focus first.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        engine: Engine,
        conn: String,
        target: EditableResult,
        row: Option<(ResultSet, usize)>,
        focus_column: Option<String>,
        window: &mut Window,
        cx: &mut App,
        on_done: impl Fn(&mut Window, &mut App) + 'static,
    ) {
        let title = match &row {
            Some(_) => tr!("Edit row in {table}", table = target.table),
            None => tr!("Insert row into {table}", table = target.table),
        };
        let form = cx.new(|cx| Self::new(engine, conn, target, row, window, cx));
        if let Some(col) = focus_column {
            // After the dialog has taken focus for itself.
            let form = form.clone();
            window.defer(cx, move |window, cx| {
                let input = form.read(cx).fields.iter().find(|x| x.column == col).map(|f| f.input.clone());
                if let Some(input) = input {
                    input.focus(window, cx);
                }
            });
        }
        let on_done: OnDone = Rc::new(on_done);
        window.open_dialog(cx, move |dialog, _, cx| {
            let dialog = dialog.centered();
            let busy = form.read(cx).busy;
            let f = form.clone();
            let on_done = on_done.clone();
            let (entered, done) = (form.clone(), on_done.clone());
            dialog
                .title(title.clone())
                .w(px(620.))
                .on_ok(move |_, window, cx| {
                    entered.update(cx, |f, cx| f.save(done.clone(), window, cx));
                    false
                })
                .child(form.clone())
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("row-cancel").ghost().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("row-save").primary().label(t("Save")).disabled(busy).on_click(move |_, window, cx| {
                            let on_done = on_done.clone();
                            f.update(cx, |f, cx| f.save(on_done, window, cx));
                        })),
                )
        });
    }

    fn new(engine: Engine, conn: String, target: EditableResult, row: Option<(ResultSet, usize)>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let key_cols: Vec<&str> = target.key.iter().map(|(_, k)| k.as_str()).collect();
        let mut fields = Vec::new();
        match &row {
            Some((rs, r)) => {
                // The result's columns that are real table columns, in result order.
                for (i, col) in target.columns.iter().enumerate() {
                    let Some(col) = col else { continue };
                    if fields.iter().any(|f: &Field| &f.column == col) {
                        continue;
                    }
                    let value = rs.cell_value(*r, i);
                    let text = match &value {
                        CellValue::Null => String::new(),
                        v => v.to_display(),
                    };
                    let data_type = target.table_columns.iter().find(|c| &c.name == col).map(|c| c.data_type.clone()).unwrap_or_default();
                    let input = Editor::new(text, window, cx);
                    fields.push(Field {
                        column: col.clone(),
                        data_type,
                        null: value == CellValue::Null,
                        original: Some(value),
                        opened: input.text(cx),
                        input,
                        key: key_cols.contains(&col.as_str()),
                    });
                }
            }
            None => {
                for c in &target.table_columns {
                    let placeholder = c.default_value.as_ref().map(|d| format!("default: {d}")).unwrap_or_else(|| if c.nullable { "NULL".into() } else { String::new() });
                    fields.push(Field {
                        column: c.name.clone(),
                        data_type: c.data_type.clone(),
                        original: None,
                        null: false,
                        opened: String::new(),
                        input: Editor::Line(cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))),
                        key: key_cols.contains(&c.name.as_str()),
                    });
                }
            }
        }
        Self { engine, conn, target, row, fields, status: None, busy: false }
    }

    fn edit(&self, cx: &App) -> Result<RowEdit, String> {
        match &self.row {
            Some((rs, r)) => {
                let mut set = Vec::new();
                for f in &self.fields {
                    let text = f.input.text(cx);
                    let value = if f.null { CellValue::Null } else { CellValue::Text(text) };
                    let unchanged = match (&f.original, &value) {
                        (Some(CellValue::Null), CellValue::Null) => true,
                        (Some(o), CellValue::Text(t)) => *o != CellValue::Null && *t == f.opened,
                        _ => false,
                    };
                    if !unchanged {
                        set.push((f.column.clone(), value));
                    }
                }
                if set.is_empty() {
                    return Err(t("Nothing changed.").into());
                }
                Ok(RowEdit::Update { key: self.target.row_key(rs, *r), set })
            }
            None => {
                let values: Vec<(String, CellValue)> = self
                    .fields
                    .iter()
                    .filter_map(|f| {
                        let text = f.input.text(cx);
                        if f.null {
                            Some((f.column.clone(), CellValue::Null))
                        } else if text.is_empty() {
                            None // left to the column default
                        } else {
                            Some((f.column.clone(), CellValue::Text(text)))
                        }
                    })
                    .collect();
                if values.is_empty() {
                    return Err(t("Fill in at least one column.").into());
                }
                Ok(RowEdit::Insert { values })
            }
        }
    }

    fn save(&mut self, on_done: OnDone, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let edit = match self.edit(cx) {
            Ok(e) => e,
            Err(msg) => {
                self.status = Some(msg);
                cx.notify();
                return;
            }
        };
        self.busy = true;
        self.status = None;
        cx.notify();
        let rx = self.engine.apply_edit(&self.conn, &self.target, edit);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(Ok(_)) => {
                        window.close_dialog(cx);
                        on_done(window, cx);
                    }
                    Ok(Err(e)) => this.status = Some(edit_error(&e)),
                    Err(_) => this.status = Some(t("Cancelled").into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for RowEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.fields.iter().enumerate().map(|(i, f)| {
            let label = format!("{}{}", f.column, if f.key { format!("  ({})", t("key")) } else { String::new() });
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    v_flex()
                        .w(px(180.))
                        .child(div().text_sm().child(label))
                        .child(div().text_xs().text_color(cx.theme().muted_foreground).child(f.data_type.clone())),
                )
                .child(div().flex_1().child(match &f.input {
                    Editor::Line(s) => Input::new(s).disabled(f.null).into_any_element(),
                    Editor::Lines(s) => Textarea::new(s).disabled(f.null).into_any_element(),
                }))
                .child(Checkbox::new(("null", i)).label("NULL").checked(f.null).on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    if let Some(f) = this.fields.get_mut(i) {
                        f.null = *checked;
                    }
                    cx.notify();
                })))
        });
        v_flex()
            .gap_2()
            .max_h(px(520.))
            .child(v_flex().gap_2().children(rows).overflow_y_scrollbar())
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(if self.row.is_some() {
                        t("Only changed fields are written. The row is found by its primary key; the change is kept only if exactly one row matches.")
                    } else {
                        t("Empty fields are left to the column default.")
                    }),
            )
            .children(self.status.as_ref().map(|msg| div().text_sm().text_color(cx.theme().danger).child(msg.clone())))
    }
}
