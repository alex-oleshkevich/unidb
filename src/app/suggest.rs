use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::base::input::CompletionProvider;
use gpui_kit::component::input::{Rope, RopeExt as _};
use gpui_kit::{App, Result, Task, Window};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit,
    Range, TextEdit,
};

use crate::catalog::Catalog;
use crate::completion::{ItemKind, complete};
use crate::db::Engine;

const MAX_TEXT_BYTES: usize = 256 * 1024;

pub type SharedCatalog = Rc<RefCell<Option<(Engine, Rc<Catalog>)>>>;

pub struct SqlCompletion {
    shared: SharedCatalog,
    schema: Rc<RefCell<Option<String>>>,
    // The shared catalog as this tab's schema sees it
    adapted: RefCell<Option<(Rc<Catalog>, Rc<Catalog>)>>,
}

impl SqlCompletion {
    pub fn new(shared: SharedCatalog, schema: Rc<RefCell<Option<String>>>) -> Self {
        Self {
            shared,
            schema,
            adapted: RefCell::new(None),
        }
    }

    fn catalog(&self) -> Option<(Engine, Rc<Catalog>)> {
        let (engine, shared) = self.shared.borrow().clone()?;
        let schema = self.schema.borrow();
        let Some(schema) = schema
            .as_ref()
            .filter(|name| **name != shared.current_schema)
        else {
            return Some((engine, shared));
        };

        let mut adapted = self.adapted.borrow_mut();
        match &*adapted {
            Some((source, catalog))
                if Rc::ptr_eq(source, &shared) && catalog.current_schema == *schema =>
            {
                Some((engine, catalog.clone()))
            }
            _ => {
                let catalog = Rc::new(Catalog {
                    current_schema: schema.clone(),
                    ..(*shared).clone()
                });
                adapted.replace((shared, catalog.clone()));
                Some((engine, catalog))
            }
        }
    }
}

impl CompletionProvider for SqlCompletion {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _: CompletionContext,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let items = match self.catalog() {
            Some((engine, catalog)) if text.len() <= MAX_TEXT_BYTES => {
                items(text, offset, engine, &catalog)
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

fn items(text: &Rope, offset: usize, engine: Engine, catalog: &Catalog) -> Vec<CompletionItem> {
    let Some(found) = complete(&text.to_string(), offset, engine, catalog) else {
        return Vec::new();
    };

    let range = Range::new(
        text.offset_to_position(found.replace.start),
        text.offset_to_position(found.replace.end),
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
