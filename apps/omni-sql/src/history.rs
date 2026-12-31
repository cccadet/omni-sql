//! Query history (the old app's history panel): search, copy, open in a new
//! tab and clear. Entries come from `omni-sql.db`, newest first.

use crate::i18n::{t, tr};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_engine::omni_store::{HistoryEntry, CANCELLED};
use omni_engine::Engine;

/// Opens SQL in a new tab bound to a connection.
pub type OpenInTab = Rc<dyn Fn(String, Option<String>, &mut Window, &mut App)>;

const LIMIT: usize = 500;

pub struct HistoryPanel {
    engine: Engine,
    search: Entity<InputState>,
    entries: Vec<HistoryEntry>,
    selected: Option<HistoryEntry>,
    open_in_tab: OpenInTab,
    _sub: Subscription,
}

impl HistoryPanel {
    pub fn open(engine: Engine, open_in_tab: OpenInTab, window: &mut Window, cx: &mut App) {
        let panel = cx.new(|cx| {
            let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search history")));
            let sub = cx.subscribe(&search, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.reload(cx);
                }
            });
            let mut panel = HistoryPanel { engine, search, entries: vec![], selected: None, open_in_tab, _sub: sub };
            panel.reload(cx);
            panel
        });
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(t("History")).w(px(760.)).child(panel.clone()));
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let search = self.search.read(cx).value().trim().to_string();
        self.entries = self.engine.store().history(None, &search, LIMIT).unwrap_or_default();
        cx.notify();
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.engine.store().clear_history() {
            Ok(()) => {
                self.selected = None;
                self.reload(cx);
            }
            Err(e) => window.push_notification(tr!("Clearing the history failed: {error}", error = format!("{e:#}")), cx),
        }
    }

    fn confirm_clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            alert.centered().title(t("Clear history?")).description(t("Every query of the history is removed, not only the ones listed. This cannot be undone.")).footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("clear-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("clear-ok").danger().label(t("Clear history")).on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        this.update(cx, |this, cx| this.clear(window, cx)).ok();
                    })),
            )
        });
    }

    fn header(&self, e: &HistoryEntry) -> String {
        let when = chrono::DateTime::from_timestamp_millis(e.executed_at)
            .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| t("time unknown").into());
        let conn = e.connection_id.as_ref().and_then(|id| self.engine.connection(id)).map(|c| format!(" · {}", c.label)).unwrap_or_default();
        let outcome = match (&e.error, e.rows) {
            (Some(e), _) if e == CANCELLED => format!("⊘ {}", t("cancelled")),
            (Some(_), _) => format!("✗ {}", t("failed")),
            (None, Some(n)) => tr!("✓ {count} rows", count = n),
            (None, None) => "✓".to_string(),
        };
        let lines = e.sql.lines().count().max(1);
        let lines = if lines == 1 { t("1 line").to_string() } else { tr!("{count} lines", count = lines) };
        format!("{when}{conn} · {outcome} · {} ms · {lines}", e.elapsed_ms)
    }
}

fn copy(sql: &str, window: &mut Window, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(sql.to_string()));
    window.push_notification(t("SQL copied."), cx);
}

impl Render for HistoryPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // As tall as the window allows (the old app had a full-height panel).
        let tall = (window.viewport_size().height - px(240.)).max(px(320.));
        if let Some(e) = self.selected.clone() {
            let (sql, conn) = (e.sql.clone(), e.connection_id.clone());
            let open = self.open_in_tab.clone();
            return v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("history-back")
                                .ghost()
                                .small()
                                .icon(IconName::ArrowLeft)
                                .label(t("Back to history"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.selected = None;
                                    cx.notify();
                                })),
                        )
                        .child(div().flex_1())
                        .child(Button::new("history-open").outline().small().label(t("Open in new tab")).on_click({
                            let (sql, conn) = (sql.clone(), conn.clone());
                            move |_, window, cx| {
                                window.close_dialog(cx);
                                open(sql.clone(), conn.clone(), window, cx);
                            }
                        }))
                        .child(Button::new("history-copy").primary().small().label(t("Copy SQL")).on_click({
                            let sql = sql.clone();
                            move |_, window, cx| copy(&sql, window, cx)
                        })),
                )
                .child(div().text_xs().text_color(cx.theme().muted_foreground).child(self.header(&e)))
                .children(e.error.clone().filter(|err| err != CANCELLED).map(|err| div().text_sm().text_color(cx.theme().danger).child(err)))
                .child(
                    div()
                        .id("history-sql")
                        .max_h(tall)
                        .overflow_y_scroll()
                        .p_2()
                        .rounded_md()
                        .bg(cx.theme().secondary)
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_sm()
                        .child(sql),
                )
                .into_any_element();
        }
        let total = self.entries.len();
        let empty = if self.search.read(cx).value().trim().is_empty() { t("No queries yet.") } else { t("No query matches the search.") };
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.search)))
                    .child(
                        Button::new("history-clear")
                            .ghost()
                            .small()
                            .icon(IconName::Delete)
                            .tooltip(t("Clear history"))
                            .disabled(total == 0)
                            .on_click(cx.listener(|this, _, window, cx| this.confirm_clear(window, cx))),
                    ),
            )
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(if total == 1 { t("1 result").to_string() } else { tr!("{count} results", count = total) }))
            .child(
                div()
                    .id("history-list")
                    .h(tall)
                    .overflow_y_scroll()
                    .when(total == 0, |el| el.child(div().p_3().text_sm().text_color(cx.theme().muted_foreground).child(empty)))
                    .children(self.entries.iter().enumerate().map(|(i, e)| {
                        let preview: String = e.sql.lines().take(3).collect::<Vec<_>>().join("\n");
                        let picked = e.clone();
                        let sql = e.sql.clone();
                        h_flex()
                            .id(("history-entry", i))
                            .mb_1()
                            .p_2()
                            .gap_2()
                            .items_start()
                            .rounded_md()
                            .border_1()
                            .border_color(cx.theme().border)
                            .bg(cx.theme().secondary)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected = Some(picked.clone());
                                cx.notify();
                            }))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if e.error.is_some() { cx.theme().danger } else { cx.theme().muted_foreground })
                                            .child(self.header(e)),
                                    )
                                    .child(div().font_family(cx.theme().mono_font_family.clone()).text_xs().child(preview)),
                            )
                            .child(
                                Button::new(("history-copy-row", i))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Copy)
                                    .tooltip(t("Copy SQL"))
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        copy(&sql, window, cx);
                                    }),
                            )
                    })),
            )
            .into_any_element()
    }
}
