//! Spike 5: native omni-sql UI prototype on GPUI + GPUI Kit.
//! Top: SQL code editor (tree-sitter SQL) with a catalog-driven completion
//! provider. Bottom: virtualized grid of 1,000,000 rows x 40 columns whose
//! cells are produced on demand (the "core keeps results, UI reads the
//! viewport" model; no data crosses a process or IPC boundary).
extern crate gpui_kit as gpui;

use std::rc::Rc;

use anyhow::Result;
use gpui_kit::component::{
    input::{CompletionProvider, Editor, EditorState, InputEvent, RopeExt as _},
    table::{Column, DataTable, TableDelegate, TableState},
    v_flex, ActiveTheme as _,
};
use gpui_kit::*;
use lsp_types::{CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, TextEdit};

const ROWS: usize = 1_000_000;
const COLS: usize = 40;

const CATALOG: &[(&str, &[&str])] = &[
    ("customers", &["customer_id", "name", "email", "created_at", "região"]),
    ("orders", &["order_id", "customer_id", "total", "status", "ordered_at"]),
    ("order_items", &["order_id", "product_id", "quantity", "unit_price"]),
];
const KEYWORDS: &[&str] = &["SELECT", "FROM", "WHERE", "JOIN", "GROUP BY", "ORDER BY", "LIMIT", "WITH", "AS", "ON"];

struct CatalogCompletion;

impl CompletionProvider for CatalogCompletion {
    fn completions(
        &self,
        rope: &ropey::Rope,
        offset: usize,
        _: CompletionContext,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let before = rope.slice(0..offset).to_string();
        let start = before
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_alphanumeric() || *c == '_')
            .last()
            .map_or(offset, |(i, _)| i);
        let prefix = before[start..].to_lowercase();
        if prefix.is_empty() {
            return Task::ready(Ok(CompletionResponse::Array(vec![])));
        }
        let range = lsp_types::Range { start: rope.offset_to_position(start), end: rope.offset_to_position(offset) };
        let mut items = vec![];
        let mut push = |label: &str, kind, detail: String| {
            if label.to_lowercase().starts_with(&prefix) {
                items.push(CompletionItem {
                    label: label.into(),
                    kind: Some(kind),
                    detail: Some(detail),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: label.into() })),
                    ..Default::default()
                });
            }
        };
        for kw in KEYWORDS {
            push(kw, CompletionItemKind::KEYWORD, "keyword".into());
        }
        for (table, cols) in CATALOG {
            push(table, CompletionItemKind::CLASS, "table".into());
            for col in *cols {
                push(col, CompletionItemKind::FIELD, format!("{table}.{col}"));
            }
        }
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        new_text.chars().all(|c| c.is_alphanumeric() || c == '_')
    }
}

struct Results;

impl TableDelegate for Results {
    fn columns_count(&self, _: &App) -> usize {
        COLS
    }
    fn rows_count(&self, _: &App) -> usize {
        ROWS
    }
    fn column(&self, col: usize, _: &App) -> Column {
        Column::new(format!("c{col}"), format!("coluna_{col}")).width(px(120.))
    }
    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        Some(cell(row, col))
    }
    fn render_td(&mut self, row: usize, col: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        cell(row, col)
    }
}

fn cell(row: usize, col: usize) -> SharedString {
    match col % 4 {
        0 => format!("{row}").into(),
        1 => format!("cliente_{}", (row * 31 + col) % 9973).into(),
        2 => format!("{:.2}", (row as f64 * 1.37 + col as f64) % 10_000.0).into(),
        _ => format!("2026-{:02}-{:02}", row % 12 + 1, row % 28 + 1).into(),
    }
}

struct Prototype {
    editor: Entity<EditorState>,
    table: Entity<TableState<Results>>,
    chars_typed: usize,
    _sub: Subscription,
}

impl Prototype {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .default_value("-- Spike 5: digite aqui (acentos, teclas mortas, IME)\nSELECT c.name, o.total\nFROM customers c\nJOIN orders o ON o.customer_id = c.customer_id\nWHERE c.região = 'São Paulo'\n")
        });
        editor.update(cx, |state, cx| {
            state.lsp_mut().completion_provider = Some(Rc::new(CatalogCompletion));
            cx.notify();
        });
        let _sub = cx.subscribe(&editor, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.chars_typed += 1;
                // Test hook: dump the editor text so a script can verify what
                // dead keys / IME actually produced.
                if let Ok(path) = std::env::var("SPIKE_DUMP") {
                    let _ = std::fs::write(path, this.editor.read(cx).value().as_bytes());
                }
                cx.notify();
            }
        });
        let table = cx.new(|cx| TableState::new(Results, window, cx).cell_selectable(true));
        Self { editor, table, chars_typed: 0, _sub }
    }
}

impl Render for Prototype {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let value = self.editor.read(cx).value();
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(div().h(px(260.)).p_2().child(Editor::new(&self.editor).h_full()))
            .child(
                div()
                    .px_2()
                    .text_sm()
                    .child(format!(
                        "{ROWS} linhas x {COLS} colunas (virtualizado) | edições: {} | último trecho: {:?}",
                        self.chars_typed,
                        value.chars().rev().take(30).collect::<String>().chars().rev().collect::<String>()
                    )),
            )
            .child(div().flex_1().p_2().child(DataTable::new(&self.table).stripe(true)))
    }
}

fn main() {
    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(|cx| {
        gpui_kit::init(cx);
        let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
        gpui_kit::open_window(
            WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
            cx,
            |window, cx| cx.new(|cx| Prototype::new(window, cx)),
        )
        .detach_and_log_err(cx);
    });
}
