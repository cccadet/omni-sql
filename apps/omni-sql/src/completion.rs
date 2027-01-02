//! Bridges the editor's completion requests to `omni_sql::complete`, with
//! the catalog of the tab's current connection. Runs synchronously: the
//! engine answers in well under a millisecond for typical catalogs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
use crate::i18n::t;


/// The connection a tab completes against; shared with the tab.
pub type ConnSlot = Arc<Mutex<Option<String>>>;

pub struct SqlCompletion {
    pub engine: Engine,
    pub conn: ConnSlot,
    /// MongoDB's SQL mode, whose `/catalog` offers SQL instead of JSON.
    pub mongo_sql: Arc<AtomicBool>,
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

const CATALOG: &str = "/catalog";

/// `/catalog` on the line before the cursor: how many bytes back the chosen
/// item replaces, and the items as (label, detail, insert). A partial `/cat`
/// offers the command itself; `/catalog <words>` offers the matching SQL
/// commands. None anywhere else.
fn catalog_items(line: &str, dialect: Dialect) -> Option<(usize, Vec<crate::commands::CatalogCommand>)> {
    let invocation = line.trim_start();
    let lower = invocation.to_ascii_lowercase();
    if lower.len() > 1 && lower.len() < CATALOG.len() && CATALOG.starts_with(&lower) {
        return Some((invocation.len(), vec![(CATALOG, t("SQL command catalog"), CATALOG)]));
    }
    let rest = lower.strip_prefix(CATALOG)?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some((invocation.len(), crate::commands::catalog(dialect, rest.trim())))
}

/// Words of the text longer than the typed prefix that start with it (any
/// case), in the order they appear, once each, skipping the word being
/// typed, numbers and the words in `taken` (lowercase).
fn document_words(text: &str, typed: std::ops::Range<usize>, taken: &std::collections::HashSet<String>) -> Vec<String> {
    let prefix = text.get(typed.clone()).unwrap_or("").to_lowercase();
    if prefix.is_empty() {
        return Vec::new();
    }
    let mut seen = std::collections::HashSet::new();
    let mut words = Vec::new();
    let mut start = None;
    for (i, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
        if c.is_alphanumeric() || c == '_' {
            start.get_or_insert(i);
            continue;
        }
        let Some(s) = start.take() else { continue };
        let word = &text[s..i];
        let lower = word.to_lowercase();
        let current = s <= typed.start && typed.end <= i;
        if current || lower.len() <= prefix.len() || !lower.starts_with(&prefix) || word.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if !taken.contains(&lower) && seen.insert(lower) {
            words.push(word.to_string());
            if words.len() == 20 {
                break;
            }
        }
    }
    words
}

impl CompletionProvider for SqlCompletion {
    fn completions(
        &self,
        rope: &ropey::Rope,
        offset: usize,
        context: CompletionContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let text = rope.to_string();
        let offset = offset.min(text.len());
        let conn = self.conn.lock().clone();
        let (dialect, catalog) = match &conn {
            Some(id) => (
                self.engine.connection(id).map_or(Dialect::Postgres, |c| c.dialect),
                self.engine.catalog(id),
            ),
            None => (Dialect::Postgres, Default::default()),
        };
        let line_start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let catalog_dialect = crate::commands::catalog_dialect(dialect, self.mongo_sql.load(Ordering::Relaxed));
        if let Some((back, commands)) = catalog_items(&text[line_start..offset], catalog_dialect) {
            let range = lsp_types::Range { start: rope.offset_to_position(offset - back), end: rope.offset_to_position(offset) };
            let items = commands
                .into_iter()
                .enumerate()
                .map(|(i, (label, detail, insert))| CompletionItem {
                    label: label.to_string(),
                    kind: Some(CompletionItemKind::SNIPPET),
                    detail: Some(detail.to_string()),
                    documentation: (insert != CATALOG).then(|| Documentation::String(insert.to_string())),
                    sort_text: Some(format!("{i:05}")),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: insert.to_string() })),
                    ..Default::default()
                })
                .collect();
            return Task::ready(Ok(CompletionResponse::Array(items)));
        }
        // A space or `/` opens the menu only for `/catalog`; elsewhere the
        // menu waits for a word, unless asked for with Ctrl+Space.
        let typed_by_hand = context.trigger_kind != lsp_types::CompletionTriggerKind::INVOKED;
        if typed_by_hand && text[..offset].ends_with(|c: char| c.is_whitespace() || c == '/') {
            return Task::ready(Ok(CompletionResponse::Array(Vec::new())));
        }
        let result = omni_sql::complete(&text, offset, dialect, &catalog);
        let range = lsp_types::Range {
            start: rope.offset_to_position(result.replace.start),
            end: rope.offset_to_position(result.replace.end),
        };
        let typed = text.get(result.replace.clone()).unwrap_or("").to_string();
        let words = if crate::settings::Settings::get(cx).word_suggestions {
            let taken = result.items.iter().map(|i| i.label.to_lowercase()).collect();
            document_words(&text, result.replace.clone(), &taken)
        } else {
            Vec::new()
        };
        let first_word = result.items.len();
        let words = words.into_iter().enumerate().map(|(i, word)| CompletionItem {
            label: word.clone(),
            kind: Some(CompletionItemKind::TEXT),
            sort_text: Some(format!("{:05}", first_word + i)),
            filter_text: Some(format!("{typed} {word}")),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: word })),
            ..Default::default()
        });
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
            .chain(words)
            .collect();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        // `/` and a space only for `/catalog`, which `completions` checks.
        if new_text == "/" || new_text == " " {
            return true;
        }
        // Letters, `_` and qualifiers open the menu; digits (literals) do not.
        new_text.chars().last().is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '.' | '"' | '`' | '['))
            && new_text.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '"' | '`' | '['))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use omni_core::Dialect;

    use super::{catalog_items, document_words};

    #[test]
    fn catalog_offers_the_command_then_the_matching_sql() {
        let (back, items) = catalog_items("/cat", Dialect::Postgres).unwrap();
        assert_eq!((back, items.iter().map(|i| i.0).collect::<Vec<_>>()), (4, vec!["/catalog"]));

        let (_, all) = catalog_items("/catalog", Dialect::Postgres).unwrap();
        for title in ["Create table", "Add column", "Upsert"] {
            assert!(all.iter().any(|i| i.0 == title), "{title}");
        }

        let (back, filtered) = catalog_items("  /catalog add col", Dialect::Postgres).unwrap();
        assert_eq!(back, "/catalog add col".len());
        assert_eq!(filtered.iter().map(|i| (i.0, i.2)).collect::<Vec<_>>(), vec![("Add column", "ALTER TABLE table_name\nADD COLUMN column_name VARCHAR(255);")]);

        for other in ["select 1 /", "/catalogs", "a / b", "/"] {
            assert!(catalog_items(other, Dialect::Postgres).is_none(), "{other}");
        }
    }

    #[test]
    fn document_words_complete_the_typed_prefix_once_without_known_items() {
        let text = "select customer_name, Customer_id, cust from orders where cu";
        let typed = text.len() - 2..text.len();
        let taken: HashSet<String> = ["customer_id".to_string()].into();
        assert_eq!(document_words(text, typed, &taken), vec!["customer_name", "cust"]);
        assert!(document_words(text, text.len()..text.len(), &HashSet::new()).is_empty());
    }
}
