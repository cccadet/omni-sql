//! The results grid: a virtualized table that reads cells straight from the
//! Arrow batches of a `ResultSet`, only for the rows on screen.
//!
//! As in the old grid, the rows can be filtered, are shown 100 per page,
//! columns can be hidden, and cells edited in place wait as pending changes
//! until they are applied together. The table sees *display* indices (the
//! page, the filter and the visible columns); everything else in this module
//! and outside it uses the result's own (*source*) indices.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::component::{h_flex, ActiveTheme as _, Icon, IconName, Sizable as _};
use gpui_kit::*;
use gpui_kit::prelude::FluentBuilder as _;
use omni_core::{ColumnRef, ResultColumn, ResultSet};

/// Opens the row a foreign-key cell points to: (source row, source column).
pub type OnRelated = Rc<dyn Fn(usize, usize, &mut Window, &mut App)>;

/// Rows per page, as in the old grid.
pub const PAGE_SIZE: usize = 100;

/// A value typed into a cell: `None` is NULL.
pub type PendingValue = Option<String>;

struct Editing {
    row: usize,
    col: usize,
    input: Entity<InputState>,
    _sub: Subscription,
}

pub struct ResultTable {
    pub rs: ResultSet,
    columns: Vec<ResultColumn>,
    widths: Vec<f32>,
    /// Per column, the key it references (single-column foreign keys).
    foreign_keys: Vec<Option<ColumnRef>>,
    on_related: Option<OnRelated>,
    /// Per column, whether it can be edited (pencil in the header).
    editable: Vec<bool>,
    /// Lowercase filter text; empty shows every row.
    filter: String,
    /// Source rows matching `filter` (only while it is not empty).
    matches: Vec<usize>,
    /// Source rows already checked against `filter` (rows keep streaming in).
    scanned: usize,
    page: usize,
    hidden: BTreeSet<usize>,
    /// Display column → source column.
    visible: Vec<usize>,
    /// Edited cells by (source row, source column), waiting for Apply.
    pending: BTreeMap<(usize, usize), PendingValue>,
    editing: Option<Editing>,
}

/// Short type label of a header, as in the old grid: `123`, `abc`, …
fn type_badge(c: &ResultColumn) -> &'static str {
    let t = c.data_type.to_ascii_lowercase();
    if c.numeric {
        "123"
    } else if t.contains("bool") || t == "bit" {
        "bool"
    } else if t.contains("date") || t.contains("time") {
        "date"
    } else if t.contains("json") || t.contains("struct") || t.contains("map") || t.contains("list") || t.contains("document") {
        "{ }"
    } else if t.contains("binary") || t.contains("blob") || t.contains("bytea") || t.contains("raw") {
        "bin"
    } else {
        "abc"
    }
}

impl ResultTable {
    pub fn new(rs: ResultSet) -> Self {
        let mut t = Self {
            rs,
            columns: vec![],
            widths: vec![],
            foreign_keys: vec![],
            on_related: None,
            editable: vec![],
            filter: String::new(),
            matches: vec![],
            scanned: 0,
            page: 0,
            hidden: BTreeSet::new(),
            visible: vec![],
            pending: BTreeMap::new(),
            editing: None,
        };
        t.sync();
        t
    }

    /// Picks up the schema once the first batch arrives and filters the rows
    /// that arrived since the last call. True when the columns changed.
    pub fn sync(&mut self) -> bool {
        let mut changed = false;
        if self.columns.is_empty() && self.rs.has_columns() {
            self.columns = self.rs.columns();
            let sample = self.rs.row_count().min(50);
            self.widths = (0..self.columns.len())
                .map(|c| {
                    let header = self.columns[c].name.chars().count().max(self.columns[c].data_type.chars().count());
                    let longest = (0..sample).filter_map(|r| self.rs.cell_text(r, c)).map(|s| s.chars().count()).max().unwrap_or(4);
                    ((header.max(longest) as f32) * 7.5 + 56.).clamp(80., 440.)
                })
                .collect();
            self.update_visible();
            changed = true;
        }
        self.scan();
        changed
    }

    fn scan(&mut self) {
        let rows = self.rs.row_count();
        if self.filter.is_empty() {
            self.scanned = rows;
            return;
        }
        for r in self.scanned..rows {
            if (0..self.columns.len()).any(|c| self.rs.cell_text(r, c).is_some_and(|t| t.to_lowercase().contains(&self.filter))) {
                self.matches.push(r);
            }
        }
        self.scanned = rows;
    }

    fn update_visible(&mut self) {
        self.visible = (0..self.columns.len()).filter(|c| !self.hidden.contains(c)).collect();
    }

    /// Shows only the rows with a cell containing `text` (any case).
    pub fn set_filter(&mut self, text: &str) {
        let text = text.trim().to_lowercase();
        if text == self.filter {
            return;
        }
        self.filter = text;
        self.matches.clear();
        self.scanned = 0;
        self.page = 0;
        self.scan();
    }

    pub fn columns(&self) -> &[ResultColumn] {
        &self.columns
    }

    pub fn is_hidden(&self, col: usize) -> bool {
        self.hidden.contains(&col)
    }

    /// Hides or shows a column; the last visible one stays.
    pub fn toggle_column(&mut self, col: usize) {
        if !self.hidden.remove(&col) && self.visible.len() > 1 {
            self.hidden.insert(col);
        }
        self.update_visible();
    }

    /// Rows that pass the filter.
    pub fn shown_rows(&self) -> usize {
        if self.filter.is_empty() { self.rs.row_count() } else { self.matches.len() }
    }

    pub fn page(&self) -> usize {
        self.page
    }

    pub fn page_count(&self) -> usize {
        self.shown_rows().div_ceil(PAGE_SIZE).max(1)
    }

    pub fn set_page(&mut self, page: usize) {
        self.page = page.min(self.page_count() - 1);
    }

    /// The result row shown at `row` of the page.
    pub fn source_row(&self, row: usize) -> Option<usize> {
        let ix = self.page * PAGE_SIZE + row;
        if self.filter.is_empty() { (ix < self.rs.row_count()).then_some(ix) } else { self.matches.get(ix).copied() }
    }

    /// The result column shown at `col`.
    pub fn source_col(&self, col: usize) -> Option<usize> {
        self.visible.get(col).copied()
    }

    /// Marks the columns that reference another table's key; their cells
    /// get a link that calls `on_related`.
    pub fn set_foreign_keys(&mut self, keys: Vec<Option<ColumnRef>>, on_related: OnRelated) {
        self.foreign_keys = keys;
        self.on_related = Some(on_related);
    }

    pub fn set_editable(&mut self, editable: Vec<bool>) {
        self.editable = editable;
    }

    pub fn foreign_key(&self, col: usize) -> Option<&ColumnRef> {
        self.foreign_keys.get(col).and_then(Option::as_ref)
    }

    fn is_editable(&self, col: usize) -> bool {
        self.editable.get(col).copied().unwrap_or(false)
    }

    pub fn pending(&self) -> &BTreeMap<(usize, usize), PendingValue> {
        &self.pending
    }

    pub fn discard_pending(&mut self) {
        self.pending.clear();
        self.editing = None;
    }

    /// Opens an editor in the cell at display (`row`, `col`), when its
    /// column can be edited. Enter or leaving the cell keeps the value as a
    /// pending change; Escape drops it.
    pub fn start_edit(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<TableState<Self>>) -> bool {
        let (Some(row), Some(col)) = (self.source_row(row), self.source_col(col)) else { return false };
        if !self.is_editable(col) {
            return false;
        }
        let current = self.value(row, col);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("NULL").default_value(current.unwrap_or_default()));
        input.update(cx, |s, cx| {
            s.focus(window, cx);
            s.select_all(window, cx);
        });
        let sub = cx.subscribe_in(&input, window, |table: &mut TableState<Self>, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                table.delegate_mut().commit_edit(cx);
                cx.notify();
            }
        });
        self.editing = Some(Editing { row, col, input, _sub: sub });
        true
    }

    fn commit_edit(&mut self, cx: &App) {
        let Some(e) = self.editing.take() else { return };
        let text = e.input.read(cx).value().to_string();
        let original = self.rs.cell_text(e.row, e.col);
        // An empty cell that was NULL stays NULL; typing the old value back
        // removes the change.
        let value = if text.is_empty() && original.is_none() { None } else { Some(text) };
        self.stage(e.row, e.col, value);
    }

    /// Keeps `value` for the cell at source (`row`, `col`) as a pending
    /// change; the cell's own value drops the change.
    fn stage(&mut self, row: usize, col: usize, value: PendingValue) {
        if !self.is_editable(col) {
            return;
        }
        if value == self.rs.cell_text(row, col) {
            self.pending.remove(&(row, col));
        } else {
            self.pending.insert((row, col), value);
        }
    }

    pub fn cancel_edit(&mut self) {
        self.editing = None;
    }

    fn value(&self, row: usize, col: usize) -> PendingValue {
        match self.pending.get(&(row, col)) {
            Some(v) => v.clone(),
            None => self.rs.cell_text(row, col),
        }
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
        self.visible.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.shown_rows().saturating_sub(self.page * PAGE_SIZE).min(PAGE_SIZE)
    }

    fn column(&self, col: usize, _: &App) -> Column {
        let src = self.visible[col];
        let c = &self.columns[src];
        Column::new(format!("c{src}"), c.name.clone()).width(px(self.widths.get(src).copied().unwrap_or(120.)))
    }

    fn render_th(&mut self, col: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let src = self.visible[col];
        let c = &self.columns[src];
        let badge = type_badge(c);
        let tip: SharedString = c.data_type.clone().into();
        h_flex()
            .w_full()
            .gap_1p5()
            .child(
                div()
                    .id(("type", src))
                    .flex_shrink_0()
                    .text_xs()
                    .font_weight(FontWeight::BOLD)
                    .text_color(crate::chrome::amber())
                    .child(badge)
                    .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)),
            )
            .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).text_color(cx.theme().foreground).child(c.name.clone()))
            .when(self.is_editable(src), |el| {
                el.child(Icon::new(gpui_kit::assets::IconName::Pencil).xsmall().text_color(cx.theme().muted_foreground))
            })
    }

    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        let (row, col) = (self.source_row(row)?, self.source_col(col)?);
        Some(display(self.value(row, col)))
    }

    fn cell_text(&self, row: usize, col: usize, _: &App) -> String {
        match (self.source_row(row), self.source_col(col)) {
            (Some(row), Some(col)) => self.value(row, col).unwrap_or_default(),
            _ => String::new(),
        }
    }

    fn render_td(&mut self, row: usize, col: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let (Some(row), Some(col)) = (self.source_row(row), self.source_col(col)) else { return h_flex() };
        if let Some(e) = self.editing.as_ref().filter(|e| e.row == row && e.col == col) {
            return h_flex()
                .w_full()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_key_down(cx.listener(|table, ev: &KeyDownEvent, _, cx| {
                    if ev.keystroke.key == "escape" {
                        cx.stop_propagation();
                        table.delegate_mut().cancel_edit();
                        cx.notify();
                    }
                }))
                .child(Input::new(&e.input).xsmall().w_full());
        }
        let changed = self.pending.contains_key(&(row, col));
        let text = self.value(row, col);
        let link = match (&text, self.foreign_key(col), &self.on_related) {
            (Some(_), Some(target), Some(open)) if !changed => {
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
        let cell = match text {
            None => h_flex().text_color(cx.theme().muted_foreground).italic().child("NULL"),
            text => h_flex().gap_1().child(div().flex_1().overflow_hidden().child(display(text))).children(link),
        };
        // A pending change is marked, as in the old grid.
        cell.w_full().when(changed, |el| el.bg(crate::chrome::amber().opacity(0.18)).text_color(cx.theme().foreground))
    }
}

#[cfg(test)]
mod tests {
    use super::ResultTable;
    use omni_core::ResultSet;
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use std::sync::Arc;

    /// `rows` rows: id, and name NULL every 10th row, else "Ana" (even) or
    /// "Bob <id>" (odd).
    fn result(rows: i64) -> ResultSet {
        let rs = ResultSet::new("select");
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false), Field::new("name", DataType::Utf8, true)]));
        let ids = Int64Array::from_iter_values(0..rows);
        let names = StringArray::from_iter((0..rows).map(|i| (i % 10 != 0).then(|| if i % 2 == 0 { "Ana".to_string() } else { format!("Bob {i}") })));
        rs.push(RecordBatch::try_new(schema, vec![Arc::new(ids), Arc::new(names)]).unwrap());
        rs
    }

    #[test]
    fn pages_filters_and_hides_columns_in_source_indices() {
        let mut t = ResultTable::new(result(250));
        assert_eq!((t.shown_rows(), t.page_count()), (250, 3));
        t.set_page(2);
        assert_eq!(t.source_row(0), Some(200));
        assert_eq!(t.source_row(50), None, "the last page holds 50 rows");

        t.set_filter("BOB 1");
        assert_eq!(t.page(), 0, "a new filter goes back to the first page");
        assert_eq!(t.source_row(0), Some(1));
        assert_eq!(t.source_row(1), Some(11));
        assert!(t.shown_rows() < 250);

        t.toggle_column(0);
        assert_eq!(t.source_col(0), Some(1), "hidden columns are skipped");
        t.toggle_column(1);
        assert_eq!(t.source_col(0), Some(1), "the last visible column stays");
    }

    #[test]
    fn pending_changes_keep_only_real_changes() {
        let mut t = ResultTable::new(result(20));
        t.set_editable(vec![false, true]);
        t.stage(1, 0, Some("9".into()));
        assert!(t.pending().is_empty(), "a read-only column is not changed");
        t.stage(1, 1, Some("Carla".into()));
        t.stage(10, 1, None);
        assert_eq!(t.pending().get(&(1, 1)), Some(&Some("Carla".into())));
        assert_eq!(t.value(1, 1), Some("Carla".into()), "the grid shows the pending value");
        assert!(!t.pending().contains_key(&(10, 1)), "NULL set to NULL is no change");
        t.stage(1, 1, Some("Bob 1".into()));
        assert!(t.pending().is_empty(), "typing the old value back drops the change");
        t.stage(3, 1, None);
        t.discard_pending();
        assert!(t.pending().is_empty());
    }
}
