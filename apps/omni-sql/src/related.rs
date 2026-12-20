//! The row a foreign-key value points to, as column/value pairs (the old
//! grid's "Related" view).

use crate::i18n::t;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::ResultSet;

/// Opens the lookup SQL in a new tab.
pub type OpenSql = Rc<dyn Fn(String, &mut Window, &mut App)>;

pub fn show(title: String, sql: String, rs: ResultSet, open: OpenSql, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, _, cx| {
        let dialog = dialog.centered();
        let columns = rs.columns();
        let rows = rs.row_count();
        let muted = cx.theme().muted_foreground;
        let (sql, open) = (sql.clone(), open.clone());
        let body = v_flex()
            .gap_3()
            .when(rows == 0, |el| el.child(div().text_sm().child(t("No related row found."))))
            .when(rows > 1, |el| el.child(div().text_xs().text_color(cx.theme().warning).child(t("More than one row matches: the referenced column is not unique."))))
            .children((0..rows).map(|r| {
                v_flex().gap_1().p_2().rounded_md().border_1().border_color(cx.theme().border).children(columns.iter().enumerate().map(|(c, col)| {
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(div().w(px(180.)).flex_shrink_0().font_weight(FontWeight::SEMIBOLD).child(col.name.clone()))
                        .child(match rs.cell_text(r, c) {
                            Some(v) => div().flex_1().child(v),
                            None => div().flex_1().italic().text_color(muted).child("NULL"),
                        })
                }))
            }))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("rel-open").outline().label(t("Open as query")).on_click(move |_, window, cx| {
                        window.close_dialog(cx);
                        open(sql.clone(), window, cx);
                    }))
                    .child(Button::new("rel-close").primary().label(t("Close")).on_click(|_, window, cx| window.close_dialog(cx))),
            );
        dialog.title(title.clone()).w(px(620.)).child(div().id("rel-body").max_h(px(560.)).overflow_y_scroll().child(body))
    });
}
