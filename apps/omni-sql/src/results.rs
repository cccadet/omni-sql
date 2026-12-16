//! The results grid: a virtualized table that reads cells straight from the
//! Arrow batches of a `ResultSet`, only for the rows on screen.

use std::rc::Rc;

use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::component::{h_flex, ActiveTheme as _, Icon, IconName, Sizable as _};
use gpui_kit::*;
use omni_core::{ColumnRef, ResultColumn, ResultSet};

/// Opens the row a foreign-key cell points to: (row, column).
pub type OnRelated = Rc<dyn Fn(usize, usize, &mut Window, &mut App)>;

pub struct ResultTable {
    pub rs: ResultSet,
    columns: Vec<ResultColumn>,
    widths: Vec<f32>,
    /// Per column, the key it references (single-column foreign keys).
    foreign_keys: Vec<Option<ColumnRef>>,
    on_related: Option<OnRelated>,
}

impl ResultTable {
    pub fn new(rs: ResultSet) -> Self {
        let mut t = Self { rs, columns: vec![], widths: vec![], foreign_keys: vec![], on_related: None };
        t.sync_columns();
        t
    }

    /// Picks up the schema once the first batch arrives.
    pub fn sync_columns(&mut self) -> bool {
        if self.columns.is_empty() && self.rs.has_columns() {
            self.columns = self.rs.columns();
            let sample = self.rs.row_count().min(50);
            self.widths = (0..self.columns.len())
                .map(|c| {
                    let header = self.columns[c].name.chars().count().max(self.columns[c].data_type.chars().count());
                    let longest = (0..sample).filter_map(|r| self.rs.cell_text(r, c)).map(|s| s.chars().count()).max().unwrap_or(4);
                    ((header.max(longest) as f32) * 7.5 + 28.).clamp(64., 420.)
                })
                .collect();
            return true;
        }
        false
    }

    /// Marks the columns that reference another table's key; their cells
    /// get a link that calls `on_related`.
    pub fn set_foreign_keys(&mut self, keys: Vec<Option<ColumnRef>>, on_related: OnRelated) {
        self.foreign_keys = keys;
        self.on_related = Some(on_related);
    }

    pub fn foreign_key(&self, col: usize) -> Option<&ColumnRef> {
        self.foreign_keys.get(col).and_then(Option::as_ref)
    }
}

fn display(text: Option<String>) -> SharedString {
    match text {
        // One line per cell; the full value is available on copy.
        Some(s) if s.contains('\n') => s.replace(['\r', '\n'], " ⏎ ").into(),
        Some(s) => s.into(),
        None => "NULL".into(),
    }
}

impl TableDelegate for ResultTable {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rs.row_count()
    }

    fn column(&self, col: usize, _: &App) -> Column {
        let c = &self.columns[col];
        Column::new(format!("c{col}"), c.name.clone()).width(px(self.widths.get(col).copied().unwrap_or(120.)))
    }

    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        Some(display(self.rs.cell_text(row, col)))
    }

    fn render_td(&mut self, row: usize, col: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let text = self.rs.cell_text(row, col);
        let link = match (&text, self.foreign_key(col), &self.on_related) {
            (Some(_), Some(target), Some(open)) => {
                let open = open.clone();
                Some(
                    div()
                        .id(("fk", row * 4096 + col))
                        .flex_shrink_0()
                        .cursor_pointer()
                        .text_color(cx.theme().link)
                        .child(Icon::new(IconName::ExternalLink).xsmall())
                        .tooltip({
                            let tip: SharedString = format!("Open related row in {}.{}", target.schema, target.table).into();
                            move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                        })
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            open(row, col, window, cx);
                        }),
                )
            }
            _ => None,
        };
        match text {
            None => h_flex().text_color(cx.theme().muted_foreground).italic().child("NULL"),
            text => h_flex().gap_1().child(div().flex_1().overflow_hidden().child(display(text))).children(link),
        }
    }
}
