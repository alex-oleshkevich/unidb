use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::base::input::CompletionProvider;
use gpui_kit::component::input::Rope;
use gpui_kit::{App, Result, Task, Window};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit,
    Position, Range, TextEdit,
};

use crate::catalog::Catalog;
use crate::completion::{ItemKind, complete};
use crate::db::Engine;

const MAX_TEXT_BYTES: usize = 256 * 1024;

pub type SharedCatalog = Rc<RefCell<Option<(Engine, Rc<Catalog>)>>>;

pub struct SqlCompletion(pub SharedCatalog);

impl CompletionProvider for SqlCompletion {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _: CompletionContext,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let items = match &*self.0.borrow() {
            Some((engine, catalog)) if text.len() <= MAX_TEXT_BYTES => {
                items(&text.to_string(), offset, *engine, catalog)
            }
            _ => Vec::new(),
        };

        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        new_text == "."
            || new_text
                .chars()
                .all(|next| next.is_alphanumeric() || next == '_')
    }
}

fn items(text: &str, offset: usize, engine: Engine, catalog: &Catalog) -> Vec<CompletionItem> {
    let Some(found) = complete(text, offset, engine, catalog) else {
        return Vec::new();
    };

    let range = Range::new(
        position_at(text, found.replace.start),
        position_at(text, found.replace.end),
    );
    found
        .items
        .into_iter()
        .map(|item| CompletionItem {
            label: item.label,
            detail: Some(item.detail).filter(|detail| !detail.is_empty()),
            kind: Some(match item.kind {
                ItemKind::Key | ItemKind::Column => CompletionItemKind::FIELD,
                ItemKind::Table | ItemKind::View => CompletionItemKind::STRUCT,
                ItemKind::Schema => CompletionItemKind::MODULE,
                ItemKind::Alias => CompletionItemKind::VARIABLE,
                ItemKind::Function => CompletionItemKind::FUNCTION,
                ItemKind::Condition => CompletionItemKind::SNIPPET,
                ItemKind::Keyword => CompletionItemKind::KEYWORD,
            }),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                range,
                new_text: item.insert,
            })),
            ..Default::default()
        })
        .collect()
}

fn position_at(text: &str, offset: usize) -> Position {
    let before = &text[..offset];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);

    Position::new(
        before.matches('\n').count() as u32,
        before[line_start..].chars().count() as u32,
    )
}
