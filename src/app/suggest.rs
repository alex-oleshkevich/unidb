use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::base::input::CompletionProvider;
use gpui_kit::component::input::{EditorState, Enter, Rope, RopeExt as _};
use gpui_kit::{App, Entity, Result, Task, Window};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit,
    CompletionTriggerKind, Range, TextEdit,
};

use crate::browse::Field;
use crate::catalog::{Catalog, Table};
use crate::completion::{Completions, ItemKind, complete};
use crate::db::Engine;
use crate::filter::complete_field;
use crate::settings::{Setting, Settings};

const MAX_TEXT_BYTES: usize = 256 * 1024;

pub type SharedCatalog = Rc<RefCell<Option<(Engine, Arc<Catalog>)>>>;

pub struct SqlCompletion {
    shared: SharedCatalog,
    schema: Rc<RefCell<Option<String>>>,
    settings: Entity<Settings>,
    // The shared catalog as this tab's schema sees it
    adapted: RefCell<Option<(Arc<Catalog>, Arc<Catalog>)>>,
}

impl SqlCompletion {
    pub fn new(
        shared: SharedCatalog,
        schema: Rc<RefCell<Option<String>>>,
        settings: Entity<Settings>,
    ) -> Self {
        Self {
            shared,
            schema,
            settings,
            adapted: RefCell::new(None),
        }
    }

    fn catalog(&self) -> Option<(Engine, Arc<Catalog>)> {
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
                if Arc::ptr_eq(source, &shared) && catalog.current_schema == *schema =>
            {
                Some((engine, catalog.clone()))
            }
            _ => {
                let catalog = Arc::new(Catalog {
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
        context: CompletionContext,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let items = match self.catalog() {
            Some((engine, catalog)) if text.len() <= MAX_TEXT_BYTES => {
                items(text, offset, engine, &catalog, context.trigger_kind)
            }
            _ => Vec::new(),
        };

        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, cx: &mut App) -> bool {
        let is_word = new_text
            .chars()
            .all(|next| next.is_alphanumeric() || next == '_');

        (new_text == "." || is_word) && self.settings.read(cx).is_on(Setting::CompleteWhileTyping)
    }
}

pub struct FieldCompletion {
    pub field: Field,
    pub engine: Engine,
    pub table: Table,
    pub catalog: Arc<Catalog>,
    pub was_deleted: Cell<bool>,
    pub settings: Entity<Settings>,
}

impl CompletionProvider for FieldCompletion {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        context: CompletionContext,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let is_asked = context.trigger_kind == CompletionTriggerKind::INVOKED;
        let found = Some(text.to_string())
            .filter(|sql| sql.len() <= MAX_TEXT_BYTES)
            .and_then(|sql| {
                let (engine, table) = (self.engine, &self.table);
                complete_field(
                    self.field,
                    &sql,
                    offset,
                    engine,
                    table,
                    &self.catalog,
                    is_asked,
                )
            })
            // Deleting a word is no request for the next one
            .filter(|found| is_asked || !found.replace.is_empty() || !self.was_deleted.get());
        let items = found.map(|found| list(text, found)).unwrap_or_default();

        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, cx: &mut App) -> bool {
        self.was_deleted.set(new_text.is_empty());

        self.settings.read(cx).is_on(Setting::CompleteWhileTyping)
    }
}

pub fn accept(editor: &Entity<EditorState>, window: &mut Window, cx: &mut App) -> bool {
    let enter = Enter {
        secondary: false,
        shift: false,
    };
    editor.update(cx, |editor, cx| {
        editor.route_overlay_action(Box::new(enter), window, cx)
    })
}

fn items(
    text: &Rope,
    offset: usize,
    engine: Engine,
    catalog: &Catalog,
    trigger: CompletionTriggerKind,
) -> Vec<CompletionItem> {
    let sql = text.to_string();
    let Some(found) = complete(&sql, offset, engine, catalog) else {
        return Vec::new();
    };
    // Deleting a word is no request to list everything
    let is_blank = found.replace.is_empty() && !sql[..offset].ends_with('.');
    if is_blank && trigger != CompletionTriggerKind::INVOKED {
        return Vec::new();
    }

    list(text, found)
}

fn list(text: &Rope, found: Completions) -> Vec<CompletionItem> {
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
                ItemKind::Value => CompletionItemKind::ENUM_MEMBER,
            }),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                range,
                new_text: item.insert,
            })),
            ..Default::default()
        })
        .collect()
}
