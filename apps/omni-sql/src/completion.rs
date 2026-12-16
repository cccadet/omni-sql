//! Bridges the editor's completion requests to `omni_sql::complete`, with
//! the catalog of the tab's current connection. Runs synchronously: the
//! engine answers in well under a millisecond for typical catalogs.

use std::sync::Arc;

use anyhow::Result;
use gpui_kit::component::input::{CompletionProvider, RopeExt as _};
use gpui_kit::*;
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionItemLabelDetails, CompletionResponse, CompletionTextEdit,
    Documentation, TextEdit,
};
use omni_core::Dialect;
use omni_engine::Engine;
use omni_sql::ItemKind;
use parking_lot::Mutex;

/// The connection a tab completes against; shared with the tab.
pub type ConnSlot = Arc<Mutex<Option<String>>>;

pub struct SqlCompletion {
    pub engine: Engine,
    pub conn: ConnSlot,
}

fn lsp_kind(kind: ItemKind) -> CompletionItemKind {
    match kind {
        ItemKind::Keyword | ItemKind::JoinCondition => CompletionItemKind::KEYWORD,
        ItemKind::Snippet => CompletionItemKind::SNIPPET,
        ItemKind::Schema => CompletionItemKind::MODULE,
        ItemKind::Table | ItemKind::Cte => CompletionItemKind::CLASS,
        ItemKind::View => CompletionItemKind::INTERFACE,
        ItemKind::Column => CompletionItemKind::FIELD,
        ItemKind::Function => CompletionItemKind::FUNCTION,
        ItemKind::Star | ItemKind::AllColumns => CompletionItemKind::VALUE,
    }
}

impl CompletionProvider for SqlCompletion {
    fn completions(
        &self,
        rope: &ropey::Rope,
        offset: usize,
        _: CompletionContext,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let text = rope.to_string();
        let conn = self.conn.lock().clone();
        let (dialect, catalog) = match &conn {
            Some(id) => (
                self.engine.connection(id).map_or(Dialect::Postgres, |c| c.dialect),
                self.engine.catalog(id),
            ),
            None => (Dialect::Postgres, Default::default()),
        };
        let result = omni_sql::complete(&text, offset.min(text.len()), dialect, &catalog);
        let range = lsp_types::Range {
            start: rope.offset_to_position(result.replace.start),
            end: rope.offset_to_position(result.replace.end),
        };
        let typed = text.get(result.replace.clone()).unwrap_or("").to_string();
        let items = result
            .items
            .into_iter()
            .enumerate()
            .map(|(i, item)| CompletionItem {
                label: item.label.clone(),
                kind: Some(lsp_kind(item.kind)),
                detail: item.detail.clone(),
                label_details: item.tag.as_ref().map(|t| CompletionItemLabelDetails { detail: None, description: Some(t.clone()) }),
                documentation: item.documentation.map(Documentation::String),
                sort_text: Some(format!("{i:05}")),
                // Keep matches inside names (`at` → `created_at`) visible.
                filter_text: Some(if typed.is_empty() { item.label.clone() } else { format!("{typed} {}", item.label) }),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: item.insert })),
                ..Default::default()
            })
            .collect();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        // Letters, `_` and qualifiers open the menu; digits (literals) do not.
        new_text.chars().last().is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '.' | '"' | '`' | '['))
            && new_text.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '"' | '`' | '['))
    }
}
