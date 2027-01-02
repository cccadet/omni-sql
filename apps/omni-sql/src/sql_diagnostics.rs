//! Editor diagnostics from `omni_sql::diagnostics`: underlines in the
//! editor, and a code action (Ctrl+.) that converts the statement to the
//! connection's dialect after showing the result, as the old app did.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use anyhow::Result;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{CodeActionProvider, EditorState, RopeExt as _};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::*;
use lsp_types::CodeAction;
use omni_core::Dialect;
use omni_sql::{Severity, SqlDiagnostic};
use crate::i18n::{t, tr};


/// Above this size the editor is not checked on each edit.
const MAX_CHECKED_BYTES: usize = 256 * 1024;

/// A diagnostic placed in the editor: `statement` is the byte range the
/// conversion replaces.
#[derive(Clone)]
pub struct Placed {
    pub range: Range<usize>,
    pub statement: Range<usize>,
    pub diagnostic: SqlDiagnostic,
}

pub type Shared = Rc<RefCell<Vec<Placed>>>;

/// Function diagnostics for every statement of `text`.
pub fn check(text: &str, dialect: Dialect) -> Vec<Placed> {
    if text.len() > MAX_CHECKED_BYTES {
        return vec![];
    }
    let mut out = Vec::new();
    for s in omni_sql::split(text, omni_sql::SqlDialect::get(dialect)) {
        let stmt = &text[s.range.clone()];
        for d in omni_sql::function_diagnostics(stmt, dialect) {
            out.push(Placed { range: s.range.start + d.range.start..s.range.start + d.range.end, statement: s.range.clone(), diagnostic: d });
        }
    }
    out
}

/// The database's error `message`, underlined where it says it happened.
pub fn at_error(statement: Range<usize>, location: Range<usize>, message: &str, dialect: Dialect) -> Placed {
    Placed {
        range: statement.start + location.start..statement.start + location.end,
        statement,
        diagnostic: SqlDiagnostic { range: location, message: message.to_string(), portable: None, severity: Severity::Error, source_dialect: dialect, converted: None },
    }
}

/// Shows `placed` in the editor.
pub fn show(editor: &mut EditorState, placed: &[Placed], target: Dialect, cx: &mut Context<EditorState>) {
    let rope = editor.text().clone();
    let Some(set) = editor.diagnostics_mut() else { return };
    set.reset(&rope);
    for p in placed {
        let severity = match p.diagnostic.severity {
            Severity::Error => DiagnosticSeverity::Error,
            Severity::Info => DiagnosticSeverity::Info,
        };
        let (from, to) = (p.diagnostic.source_dialect.label(), target.label());
        let mut message = match p.diagnostic.portable {
            // The database's own error, where it says it is.
            _ if p.diagnostic.source_dialect == target => p.diagnostic.message.clone(),
            Some(portable) => tr!("{function} does not exist in {to}. Possible conversion {from} → {to}: {portable}.", function = rope.slice(p.range.clone()), from = from, to = to, portable = portable),
            None => tr!("The database rejected the syntax; possible conversion {from} → {to}.", from = from, to = to),
        };
        if p.diagnostic.converted.is_some() {
            message.push_str(t(" (Ctrl+. to convert)"));
        }
        set.push(Diagnostic::new(rope.offset_to_position(p.range.start)..rope.offset_to_position(p.range.end), message).with_severity(severity));
    }
    cx.notify();
}

pub struct ConvertAction {
    pub placed: Shared,
    pub dialect: Rc<dyn Fn(&App) -> Dialect>,
}

impl CodeActionProvider for ConvertAction {
    fn id(&self) -> SharedString {
        "omni-convert".into()
    }

    fn code_actions(&self, _: Entity<EditorState>, range: Range<usize>, _: &mut Window, cx: &mut App) -> Task<Result<Vec<CodeAction>>> {
        let target = (self.dialect)(cx);
        // Offered anywhere in the statement; the same conversion found by two
        // checks is offered once.
        let mut seen = std::collections::HashSet::new();
        let actions = self
            .placed
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, p)| p.diagnostic.converted.is_some() && p.statement.start <= range.end && range.start <= p.statement.end)
            .filter(|(_, p)| seen.insert(p.diagnostic.converted.clone()))
            .map(|(i, p)| CodeAction {
                title: tr!("Convert {from} → {to}", from = p.diagnostic.source_dialect.label(), to = target.label()),
                data: Some(serde_json::json!(i)),
                ..Default::default()
            })
            .collect();
        Task::ready(Ok(actions))
    }

    fn perform_code_action(&self, state: Entity<EditorState>, action: CodeAction, _: bool, window: &mut Window, cx: &mut App) -> Task<Result<()>> {
        let Some(p) = action.data.and_then(|d| d.as_u64()).and_then(|i| self.placed.borrow().get(i as usize).cloned()) else {
            return Task::ready(Ok(()));
        };
        let Some(converted) = p.diagnostic.converted.clone() else { return Task::ready(Ok(())) };
        // The editor calls this while it is being updated: reading it here
        // would abort the app.
        window.defer(cx, move |window, cx| {
            let original = state.read(cx).text().to_string().get(p.statement.clone()).unwrap_or_default().trim().to_string();
            let title = action.title.clone();
            window.open_dialog(cx, move |dialog, _, cx| {
                let dialog = dialog.centered();
                let (state, converted, statement) = (state.clone(), converted.clone(), p.statement.clone());
                let replace = {
                    let converted = converted.clone();
                    Rc::new(move |window: &mut Window, cx: &mut App| {
                        window.close_dialog(cx);
                        let (converted, statement) = (converted.clone(), statement.clone());
                        state.update(cx, |e, cx| {
                            // The text may have changed since the check: only replace what was checked.
                            if e.text().len() >= statement.end {
                                e.set_selected_range(statement, cx);
                                e.replace(converted, window, cx);
                            }
                        });
                    })
                };
                let entered = replace.clone();
                let block = |label: &str, text: &str, cx: &App| {
                    v_flex()
                        .gap_1()
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(label.to_string()))
                        .child(div().p_2().rounded_md().bg(cx.theme().secondary).font_family(cx.theme().mono_font_family.clone()).text_sm().child(text.to_string()))
                };
                dialog
                    .title(title.clone())
                    .w(px(640.))
                    .on_ok(move |_, window, cx| {
                        entered(window, cx);
                        false
                    })
                    .child(v_flex().gap_3().child(block(t("Original"), &original, cx)).child(block(t("Result"), &converted, cx)))
                    .footer(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(Button::new("conv-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                            .child(Button::new("conv-ok").primary().label(t("Replace")).on_click(move |_, window, cx| replace(window, cx))),
                    )
            });
        });
        Task::ready(Ok(()))
    }
}
