//! The results grid: a virtualized table that reads cells straight from the
//! Arrow batches of a `ResultSet`, only for the rows on screen.
//!
//! As in the old grid, the rows can be filtered and sorted, are shown 100
//! per page, columns can be hidden or found (scrolled to and highlighted),
//! and cells edited in place wait as pending changes until they are applied
//! together. The table sees *display* indices (the page, the filter, the
//! order and the visible columns); everything else in this module and
//! outside it uses the result's own (*source*) indices.


use crate::i18n::tr;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::table::{Column, ColumnSort, TableDelegate, TableState};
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

/// Column widths the user set, with the column names, so a rerun with the
/// same columns keeps them.
pub type SavedWidths = (Vec<String>, Vec<f32>);

struct Editing {
    row: usize,
    col: usize,
    input: Entity<InputState>,
    /// The text the editor opened with: leaving it as is changes nothing.
    opened: String,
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
    /// Widths to reuse when the columns arrive with these names.
    saved_widths: Option<SavedWidths>,
    page: usize,
    hidden: BTreeSet<usize>,
    /// Display column → source column.
    visible: Vec<usize>,
    /// Edited cells by (source row, source column), waiting for Apply.
    pending: BTreeMap<(usize, usize), PendingValue>,
    editing: Option<Editing>,
    /// Sorted by (source column, ascending), as the old grid's header arrows.
    sort: Option<(usize, bool)>,
    /// Source rows in sorted order (after the filter), while `sort` is set.
    order: Option<Vec<usize>>,
    /// Column picked in the Columns list: highlighted for a moment.
    focused: Option<usize>,
    /// Per column, its catalog comment (header tooltip).
    comments: Vec<Option<String>>,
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

/// Lower case, with letters written as a base plus a combining accent joined
/// (`a` + U+0303 → `ã`): both spellings look the same and match the filter.
fn fold(text: &str) -> String {
    const ACCENTS: &[(char, &str, &str)] = &[
        ('\u{300}', "aeiounwy", "àèìòùǹẁỳ"),
        ('\u{301}', "aeiouycnszlr", "áéíóúýćńśźĺŕ"),
        ('\u{302}', "aeioucghjswy", "âêîôûĉĝĥĵŝŵŷ"),
        ('\u{303}', "aeinouy", "ãẽĩñõũỹ"),
        ('\u{308}', "aeiouy", "äëïöüÿ"),
        ('\u{30a}', "au", "åů"),
        ('\u{30c}', "cdenrstz", "čďěňřšťž"),
        ('\u{327}', "cst", "çşţ"),
    ];
    let mut out = String::with_capacity(text.len());
    for c in text.chars().flat_map(char::to_lowercase) {
        let joined = ACCENTS.iter().find(|a| a.0 == c).and_then(|(_, bases, letters)| {
            let base = out.chars().next_back()?;
            letters.chars().nth(bases.chars().position(|b| b == base)?)
        });
        if joined.is_some() {
            out.pop();
        }
        out.push(joined.unwrap_or(c));
    }
    out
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
            saved_widths: None,
            page: 0,
            hidden: BTreeSet::new(),
            visible: vec![],
            pending: BTreeMap::new(),
            editing: None,
            sort: None,
            order: None,
            focused: None,
            comments: vec![],
        };
        t.sync();
        t
    }

    /// Reuses `saved` if the result has the same columns.
    pub fn with_widths(mut self, saved: Option<SavedWidths>) -> Self {
        self.saved_widths = saved;
        if !self.columns.is_empty() {
            self.apply_saved_widths();
        }
        self
    }

    fn apply_saved_widths(&mut self) {
        if let Some((names, widths)) = self.saved_widths.take()
            && names.len() == self.columns.len()
            && widths.len() == names.len()
            && names.iter().zip(&self.columns).all(|(n, c)| *n == c.name)
        {
            self.widths = widths;
        }
    }

    /// Takes the widths the table reports (one per shown column) and returns
    /// all of them, with the column names, for the next run.
    pub fn record_widths(&mut self, shown: &[Pixels]) -> SavedWidths {
        for (col, w) in self.visible.iter().zip(shown) {
            if let Some(slot) = self.widths.get_mut(*col) {
                *slot = f32::from(*w);
            }
        }
        (self.columns.iter().map(|c| c.name.clone()).collect(), self.widths.clone())
    }

    /// Picks up the schema once the first batch arrives and filters the rows
    /// that arrived since the last call. True when the columns changed.
    pub fn sync(&mut self) -> bool {
        let mut changed = false;
        if self.columns.is_empty() && self.rs.has_columns() {
            self.columns = self.rs.columns();
            // Exact decimals (PostgreSQL numeric, MySQL decimal…) arrive as text
            // to keep their precision; the grid still treats them as numbers.
            for c in &mut self.columns {
                let t = c.data_type.to_ascii_lowercase();
                if !c.numeric && ["numeric", "decimal", "money", "number"].iter().any(|n| t.starts_with(n)) {
                    c.numeric = true;
                }
            }
            let sample = self.rs.row_count().min(50);
            self.widths = (0..self.columns.len())
                .map(|c| {
                    let header = self.columns[c].name.chars().count().max(self.columns[c].data_type.chars().count());
                    let longest = (0..sample).filter_map(|r| self.rs.cell_text(r, c)).map(|s| s.chars().count()).max().unwrap_or(4);
                    ((header.max(longest) as f32) * 7.5 + 56.).clamp(80., 440.)
                })
                .collect();
            self.apply_saved_widths();
            self.update_visible();
            changed = true;
        }
        self.scan();
        changed
    }

    fn scan(&mut self) {
        let rows = self.rs.row_count();
        let grew = rows != self.scanned;
        if !self.filter.is_empty() {
            for r in self.scanned..rows {
                if (0..self.columns.len()).any(|c| self.rs.cell_text(r, c).is_some_and(|t| fold(&t).contains(&self.filter))) {
                    self.matches.push(r);
                }
            }
        }
        self.scanned = rows;
        if grew {
            self.resort();
        }
    }

    /// Orders the rows that pass the filter by the sorted column: numbers
    /// as numbers, text without case, NULL last either way.
    fn resort(&mut self) {
        let Some((col, ascending)) = self.sort else {
            self.order = None;
            return;
        };
        let rows: Vec<usize> = if self.filter.is_empty() { (0..self.rs.row_count()).collect() } else { self.matches.clone() };
        let numeric = self.columns.get(col).is_some_and(|c| c.numeric);
        let mut keyed: Vec<(usize, Option<String>)> = rows.into_iter().map(|r| (r, self.value(r, col))).collect();
        keyed.sort_by(|(_, x), (_, y)| match (x, y) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, _) => std::cmp::Ordering::Greater,
            (_, None) => std::cmp::Ordering::Less,
            (Some(x), Some(y)) => {
                let o = match (numeric, x.trim().parse::<f64>(), y.trim().parse::<f64>()) {
                    (true, Ok(p), Ok(q)) => p.total_cmp(&q),
                    _ => x.to_lowercase().cmp(&y.to_lowercase()),
                };
                if ascending { o } else { o.reverse() }
            }
        });
        self.order = Some(keyed.into_iter().map(|(r, _)| r).collect());
    }

    /// Sorts by the source column `col` (`None`: back to the result's order).
    pub fn set_sort(&mut self, sort: Option<(usize, bool)>) {
        self.sort = sort;
        self.page = 0;
        self.resort();
    }

    /// Highlights a column (picked in the Columns list); `None` clears it.
    pub fn set_focused(&mut self, col: Option<usize>) {
        self.focused = col;
    }

    /// "name ↑" or "name ↓" while sorted, for views without the headers.
    pub fn sort_label(&self) -> Option<String> {
        let (col, ascending) = self.sort?;
        Some(format!("{} {}", self.columns.get(col)?.name, if ascending { "↑" } else { "↓" }))
    }

    /// The source rows of the current page, in the shown order.
    pub fn page_rows(&self) -> Vec<usize> {
        (0..PAGE_SIZE).map_while(|r| self.source_row(r)).collect()
    }

    /// The display index of the source column `col`, when it is visible.
    pub fn display_col(&self, col: usize) -> Option<usize> {
        self.visible.iter().position(|&c| c == col)
    }

    pub fn set_comments(&mut self, comments: Vec<Option<String>>) {
        self.comments = comments;
    }

    fn update_visible(&mut self) {
        self.visible = (0..self.columns.len()).filter(|c| !self.hidden.contains(c)).collect();
    }

    /// Shows only the rows with a cell containing `text` (any case).
    pub fn set_filter(&mut self, text: &str) {
        let text = fold(text.trim());
        if text == self.filter {
            return;
        }
        self.filter = text;
        self.matches.clear();
        self.scanned = 0;
        self.page = 0;
        self.scan();
        self.resort();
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
        if let Some(order) = &self.order {
            return order.get(ix).copied();
        }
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

    /// Whether a cell of source column `src` has a pending change.
    fn has_pending_in(&self, src: usize) -> bool {
        self.pending.keys().any(|&(_, c)| c == src)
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
        let current = self.value(row, col).unwrap_or_default();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("NULL").default_value(current));
        let opened = input.read(cx).value().to_string();
        input.update(cx, |s, cx| {
            s.focus(window, cx);
            s.select_all(window, cx);
        });
        let sub = cx.subscribe_in(&input, window, |table: &mut TableState<Self>, _, event: &InputEvent, window, cx| {
            let entered = matches!(event, InputEvent::PressEnter { .. });
            if entered || matches!(event, InputEvent::Blur) {
                table.delegate_mut().commit_edit(cx);
                if entered {
                    // The input is gone: without this no shortcut would work.
                    table.focus_handle(cx).focus(window, cx);
                }
                cx.notify();
            }
        });
        self.editing = Some(Editing { row, col, input, opened, _sub: sub });
        true
    }

    fn commit_edit(&mut self, cx: &App) {
        let Some(e) = self.editing.take() else { return };
        let text = e.input.read(cx).value().to_string();
        if text == e.opened {
            return;
        }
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

    /// Whether the cell at display (`row`, `col`) can be edited but holds
    /// several lines, which the one-line cell editor would join.
    pub fn needs_row_editor(&self, row: usize, col: usize) -> Option<(usize, usize)> {
        let (row, col) = (self.source_row(row)?, self.source_col(col)?);
        (self.is_editable(col) && self.value(row, col)?.contains(['\n', '\r'])).then_some((row, col))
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
        let column = Column::new(format!("c{src}"), c.name.clone()).width(px(self.widths.get(src).copied().unwrap_or(120.)));
        // `column` is read again on each refresh: it must keep the sort shown.
        match self.sort {
            Some((s, true)) if s == src => column.ascending(),
            Some((s, false)) if s == src => column.descending(),
            _ => column.sortable(),
        }
    }

    fn perform_sort(&mut self, col: usize, sort: ColumnSort, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        let Some(src) = self.source_col(col) else { return };
        self.set_sort(match sort {
            ColumnSort::Ascending => Some((src, true)),
            ColumnSort::Descending => Some((src, false)),
            ColumnSort::Default => None,
        });
        cx.notify();
    }

    fn th_bg(&self, col: usize, _: &App) -> Option<Background> {
        let src = self.source_col(col)?;
        if self.focused == Some(src) {
            return Some(crate::chrome::amber().opacity(0.28).into());
        }
        // A column with a pending change stands out, as in the old grid.
        self.has_pending_in(src).then(|| crate::chrome::amber().opacity(0.14).into())
    }

    fn render_th(&mut self, col: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let src = self.visible[col];
        let c = &self.columns[src];
        let badge = type_badge(c);
        let tip: SharedString = match self.comments.get(src).cloned().flatten() {
            Some(comment) => format!("{}\n{comment}", c.data_type).into(),
            None => c.data_type.clone().into(),
        };
        h_flex()
            .w_full()
            .gap_1p5()
            .when(self.focused == Some(src), |el| el.bg(crate::chrome::amber().opacity(0.25)))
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
            .child({
                let name = div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).text_color(cx.theme().foreground).child(c.name.clone());
                match self.comments.get(src).cloned().flatten() {
                    Some(comment) => div()
                        .id(("name", src))
                        .min_w_0()
                        .child(name)
                        .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(comment.clone()).build(window, cx))
                        .into_any_element(),
                    None => name.into_any_element(),
                }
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
                .on_action(cx.listener(|table, _: &Escape, window, cx| {
                    table.delegate_mut().cancel_edit();
                    table.focus_handle(cx).focus(window, cx);
                    cx.notify();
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
                            let tip: SharedString = tr!("Open related row in {table}", table = format!("{}.{}", target.schema, target.table)).into();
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
        // Numbers line up on the right, as in the old grid.
        let numeric = self.columns.get(col).is_some_and(|c| c.numeric);
        let cell = match text {
            None => h_flex().text_color(cx.theme().muted_foreground).italic().when(numeric, |el| el.justify_end()).child("NULL"),
            text => h_flex()
                .gap_1()
                .child(div().flex_1().overflow_hidden().when(numeric, |el| el.flex().justify_end()).child(display(text)))
                .children(link),
        };
        let focused = self.focused == Some(col);
        // A pending change is marked, as in the old grid.
        cell.w_full()
            .when(focused && !changed, |el| el.bg(crate::chrome::amber().opacity(0.12)))
            .when(changed, |el| el.bg(crate::chrome::amber().opacity(0.18)).text_color(cx.theme().foreground))
    }
}

#[cfg(test)]
mod tests {
    use super::{fold, ResultTable};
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
    fn sorts_numbers_and_text_with_nulls_last_and_follows_the_filter() {
        let mut t = ResultTable::new(result(25));
        t.set_sort(Some((0, false)));
        assert_eq!(t.page_rows()[..3], [24, 23, 22], "numbers compare as numbers, not text");

        t.set_sort(Some((1, true)));
        let names: Vec<Option<String>> = t.page_rows().iter().map(|r| t.rs.cell_text(*r, 1)).collect();
        assert_eq!(names[0].as_deref(), Some("Ana"));
        assert_eq!(t.page_rows()[..2], [2, 4], "equal values keep their order");
        assert!(names[names.len() - 3..].iter().all(Option::is_none), "NULLs come last");
        t.set_sort(Some((1, false)));
        assert!(t.rs.cell_text(*t.page_rows().last().unwrap(), 1).is_none(), "NULLs stay last when descending");
        assert_eq!(t.sort_label().as_deref(), Some("name ↓"));

        t.set_filter("bob 1");
        assert_eq!(t.page_rows(), vec![19, 17, 15, 13, 11, 1], "the filter keeps the sort");
        t.set_sort(None);
        assert_eq!(t.page_rows(), vec![1, 11, 13, 15, 17, 19], "no sort is the result's order");
    }

    #[test]
    fn keeps_set_widths_only_for_the_same_columns() {
        let mut t = ResultTable::new(result(3));
        t.toggle_column(0);
        let saved = t.record_widths(&[gpui_kit::px(333.)]);
        assert_eq!(saved.0, vec!["id".to_string(), "name".to_string()]);
        assert_eq!(saved.1[1], 333., "a hidden column's width is kept, the shown one recorded");

        let again = ResultTable::new(result(3)).with_widths(Some(saved.clone()));
        assert_eq!(again.widths[1], 333.);
        let other = ResultTable::new(ResultSet::new("select")).with_widths(Some((vec!["x".into()], vec![50.])));
        assert!(other.widths.is_empty(), "no columns yet, nothing applied");
    }

    #[test]
    fn filter_text_joins_combining_accents() {
        assert_eq!(fold("Sa\u{303}o"), "são");
        assert_eq!(fold("SÃO Joa\u{303}o, c\u{327}a"), "são joão, ça");
        assert_eq!(fold("x\u{303}"), "x\u{303}", "no such letter: kept as written");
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
