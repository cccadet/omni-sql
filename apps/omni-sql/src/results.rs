//! The results grid: a virtualized table that reads cells straight from the
//! Arrow batches of a `ResultSet`, only for the rows on screen.

use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;
use omni_core::{ResultColumn, ResultSet};

pub struct ResultTable {
    pub rs: ResultSet,
    columns: Vec<ResultColumn>,
    widths: Vec<f32>,
}

impl ResultTable {
    pub fn new(rs: ResultSet) -> Self {
        let mut t = Self { rs, columns: vec![], widths: vec![] };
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
        match self.rs.cell_text(row, col) {
            None => div().text_color(cx.theme().muted_foreground).italic().child("NULL"),
            text => div().child(display(text)),
        }
    }

}
