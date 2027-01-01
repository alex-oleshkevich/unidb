use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::list::ListItem;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::tree::{TreeEntry, TreeItem};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, FontWeight, InteractiveElement as _, IntoElement as _, ParentElement as _,
    Role, SharedString, StatefulInteractiveElement as _, Styled as _, div, px, relative,
    transparent_black,
};
use rever_ui::Palette;

use super::controls::SMALL_TEXT;
use super::query_tab::{engine_label, file_title};
use super::result::grouped;
use super::shell::{Entry, Schema};
use super::theme::Colors;
use crate::catalog::{Catalog, Named, ObjectKind, Table};
use crate::db::Engine;
use crate::project::ConnectionKind;
use crate::visible::{message_line, visible};

const ROW_HEIGHT: f32 = 26.;
const INDENT: f32 = 14.;
const NOTE_CHARS: usize = 300;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Node {
    Connection(usize),
    Group,
    Schema,
    Object,
    Table { entry: usize, table: usize },
    Note(usize),
    Scratchpad,
    Query(usize),
}

pub struct TreeRow {
    // As it is, for the clipboard
    pub name: SharedString,
    pub node: Node,
    icon: Option<Lucide>,
    engine: Option<Engine>,
    detail: Option<SharedString>,
    is_production: bool,
    is_offline: bool,
}

pub type TreeRows = HashMap<SharedString, TreeRow>;

struct Builder<'a> {
    open: &'a HashSet<SharedString>,
    // Lower case; every row that holds a match is shown open
    filter: String,
    has_counts: bool,
    rows: TreeRows,
}

pub fn build(
    entries: &[Entry],
    filter: &str,
    open: &HashSet<SharedString>,
    has_counts: bool,
) -> (Vec<TreeItem>, Rc<TreeRows>) {
    let mut builder = Builder {
        open,
        filter: filter.trim().to_lowercase(),
        has_counts,
        rows: TreeRows::new(),
    };
    let items = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| builder.connection(index, entry))
        .collect();

    (items, Rc::new(builder.rows))
}

pub fn build_queries(queries: &[PathBuf]) -> (Vec<TreeItem>, Rc<TreeRows>) {
    let mut builder = Builder {
        open: &HashSet::new(),
        filter: String::new(),
        has_counts: false,
        rows: TreeRows::new(),
    };
    let mut items =
        vec![builder.item("scratchpad", "Scratchpad", Node::Scratchpad, Lucide::Pencil)];
    items.extend(queries.iter().enumerate().map(|(index, path)| {
        let title = file_title(path);
        builder.item(
            format!("query {title}"),
            &title,
            Node::Query(index),
            Lucide::FileCode,
        )
    }));

    (items, Rc::new(builder.rows))
}

pub fn connection_row(index: usize) -> SharedString {
    format!("connection {index}").into()
}

pub fn schema_row(index: usize, schema: &str) -> SharedString {
    format!("schema {index} {schema}").into()
}

pub fn group_row(index: usize, schema: &str, group: &str) -> SharedString {
    format!("group {index} {group} {schema}").into()
}

pub fn table_row(index: usize, table: &Table) -> SharedString {
    format!("table {index} {:?} {:?}", table.schema, table.name).into()
}

impl Builder<'_> {
    fn item(
        &mut self,
        row_id: impl Into<SharedString>,
        label: &str,
        node: Node,
        icon: impl Into<Option<Lucide>>,
    ) -> TreeItem {
        let row_id = row_id.into();
        let is_open = self.open.contains(&row_id)
            || (!self.filter.is_empty() && matches!(node, Node::Schema | Node::Group));
        // A message of a server has lines; a name that breaks must not lose its end
        let shown = if matches!(node, Node::Note(_)) {
            label
                .lines()
                .map(message_line)
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            visible(label)
        };
        self.rows.insert(
            row_id.clone(),
            TreeRow {
                name: label.to_string().into(),
                node,
                icon: icon.into(),
                engine: None,
                detail: None,
                is_production: false,
                is_offline: false,
            },
        );

        TreeItem::new(row_id, shown).expanded(is_open)
    }

    fn detail(&mut self, row_id: &SharedString, detail: impl Into<SharedString>) {
        if let Some(row) = self.rows.get_mut(row_id) {
            row.detail = Some(detail.into());
        }
    }

    fn shows(&self, name: &str) -> bool {
        self.filter.is_empty() || name.to_lowercase().contains(&self.filter)
    }

    fn connection(&mut self, index: usize, entry: &Entry) -> TreeItem {
        let row_id = connection_row(index);
        let item = self.item(
            row_id.clone(),
            &entry.connection.name,
            Node::Connection(index),
            None,
        );
        let engine = entry.connection.target.engine();
        if let Some(row) = self.rows.get_mut(&row_id) {
            row.engine = Some(engine);
            let ssh = entry.connection.ssh.as_ref();
            row.detail = ssh
                .filter(|_| engine == Engine::Sqlite)
                .map(|ssh| visible(&ssh.host()).into());
            row.is_production = entry.connection.kind == ConnectionKind::Production;
            // A server that answers with a refusal is not offline
            row.is_offline = entry
                .offline
                .as_ref()
                .is_some_and(|error| error.code.is_none());
        }

        // Only an item with children can be opened, and opening is what connects
        match &entry.schema {
            Schema::Closed | Schema::Loading => item.child(self.note(index, "Connecting…")),
            Schema::Changed => {
                let text = if entry.is_known() {
                    "Target changed"
                } else {
                    "Not approved"
                };
                item.child(self.note(index, text))
            }
            Schema::Failed(error) => {
                let text = match &error.hint {
                    Some(hint) => format!("{}\n{hint}", error.message),
                    None => error.message.clone(),
                };
                let text: String = text.chars().take(NOTE_CHARS).collect();
                item.child(self.note(index, &text))
            }
            Schema::Loaded { catalog, .. } => {
                let children = if engine == Engine::Sqlite {
                    self.groups(index, &catalog.current_schema, catalog)
                } else {
                    self.schemas(index, catalog)
                };
                if children.is_empty() {
                    let text = if self.filter.is_empty() {
                        "No tables"
                    } else {
                        "No matches"
                    };
                    return item.child(self.note(index, text));
                }
                item.children(children)
            }
        }
    }

    fn schemas(&mut self, index: usize, catalog: &Catalog) -> Vec<TreeItem> {
        catalog
            .schemas()
            .into_iter()
            .filter_map(|schema| {
                let groups = self.groups(index, &schema, catalog);
                if groups.is_empty() && !self.filter.is_empty() {
                    return None;
                }
                let row_id = schema_row(index, &schema);
                Some(
                    self.item(row_id, &schema, Node::Schema, Lucide::Folder)
                        .children(groups),
                )
            })
            .collect()
    }

    fn groups(&mut self, index: usize, schema: &str, catalog: &Catalog) -> Vec<TreeItem> {
        let tables = |kind: ObjectKind| {
            catalog
                .tables
                .iter()
                .enumerate()
                .filter(move |(_, table)| table.kind == kind && table.schema == schema)
        };
        let tables = [
            (
                "Tables",
                Lucide::Table2,
                tables(ObjectKind::Table).collect(),
            ),
            (
                "Views",
                Lucide::Eye,
                tables(ObjectKind::View).collect::<Vec<_>>(),
            ),
        ];
        let mut groups = Vec::new();
        for (group, icon, found) in tables {
            let rows = found
                .into_iter()
                .filter(|(_, table)| self.shows(&table.name))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|(place, table)| self.table(index, place, table, icon))
                .collect();
            groups.extend(self.group(index, schema, group, icon, rows));
        }
        for (group, icon, all) in [
            ("Functions", Lucide::SquareFunction, &catalog.functions),
            ("Types", Lucide::ListTree, &catalog.types),
        ] {
            let rows = all
                .iter()
                .filter(|named| named.schema == schema && self.shows(&named.name))
                .collect::<Vec<&Named>>()
                .into_iter()
                .map(|named| {
                    let row_id = format!("object {index} {group} {schema} {}", named.name);
                    self.item(row_id, &named.name, Node::Object, icon)
                })
                .collect();
            groups.extend(self.group(index, schema, group, icon, rows));
        }

        groups
    }

    fn table(&mut self, index: usize, place: usize, table: &Table, icon: Lucide) -> TreeItem {
        let row_id = table_row(index, table);
        let node = Node::Table {
            entry: index,
            table: place,
        };
        let item = self.item(row_id.clone(), &table.name, node, icon);
        if let Some(rows) = table.estimated_rows.filter(|_| self.has_counts) {
            self.detail(&row_id, short(rows));
        }

        item
    }

    fn group(
        &mut self,
        index: usize,
        schema: &str,
        name: &str,
        icon: Lucide,
        rows: Vec<TreeItem>,
    ) -> Option<TreeItem> {
        if rows.is_empty() {
            return None;
        }

        let row_id = group_row(index, schema, name);
        let item = self.item(row_id.clone(), name, Node::Group, icon);
        if self.has_counts {
            self.detail(&row_id, grouped(rows.len()));
        }

        Some(item.children(rows))
    }

    fn note(&mut self, index: usize, text: &str) -> TreeItem {
        self.item(format!("note {index}"), text, Node::Note(index), None)
    }
}

pub fn row(index: usize, entry: &TreeEntry, row: &TreeRow, has_focus: bool, cx: &App) -> ListItem {
    let palette = *cx.global::<Palette>();
    let chevron = entry.is_folder().then(|| {
        Icon::new(if entry.is_expanded() {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        })
        .size(px(12.))
        .text_color(palette.faint)
    });
    let text = entry.item().label.clone();
    let first_line = SharedString::from(text.lines().next().unwrap_or_default().to_string());

    ListItem::new(index)
        .h(px(ROW_HEIGHT))
        .py_0()
        .pl(px(5. + entry.depth() as f32 * INDENT))
        .pr(px(7.))
        .border_1()
        .border_color(if has_focus {
            palette.accent
        } else {
            transparent_black()
        })
        .child(
            h_flex()
                .w_full()
                .gap(px(6.))
                .child(div().w(px(12.)).flex_none().children(chevron))
                .children(row.engine.map(|engine| engine_badge(engine, cx)))
                .children(
                    row.icon
                        .map(|icon| {
                            if entry.is_expanded() && row.node == Node::Schema {
                                Lucide::FolderOpen
                            } else {
                                icon
                            }
                        })
                        .map(|icon| Icon::new(icon).size(px(14.)).text_color(palette.faint)),
                )
                .child(
                    div()
                        .id(("label", index))
                        .min_w_0()
                        .truncate()
                        .when(matches!(row.node, Node::Note(_)), |label| {
                            let text = text.clone();
                            label.text_color(palette.muted).tooltip(move |window, cx| {
                                Tooltip::new(text.clone()).max_w(px(420.)).build(window, cx)
                            })
                        })
                        .child(first_line),
                )
                .when(row.is_production, |row| row.child(production_dot(palette)))
                .child(div().flex_1())
                .children(row.detail.clone().map(|detail| {
                    div()
                        .id(("detail", index))
                        .role(Role::Label)
                        .aria_label(detail.clone())
                        .flex_none()
                        .max_w(relative(0.5))
                        .truncate()
                        .text_size(SMALL_TEXT)
                        .text_color(palette.faint)
                        .child(detail)
                        .test_support()
                }))
                .when(row.is_offline, |row| {
                    row.child(
                        div()
                            .flex_none()
                            .text_size(SMALL_TEXT)
                            .text_color(palette.error)
                            .child("offline"),
                    )
                }),
        )
}

pub fn engine_badge(engine: Engine, cx: &App) -> AnyElement {
    let colors = cx.global::<Colors>();

    div()
        .flex_none()
        .w(px(16.))
        .font_weight(FontWeight::SEMIBOLD)
        .font_family(cx.theme().mono_font_family.clone())
        .text_size(px(11.))
        .text_color(match engine {
            Engine::Postgres => colors.type_name,
            Engine::MySql => colors.number,
            Engine::Sqlite => colors.string,
        })
        .child(engine_label(engine))
        .into_any_element()
}

pub fn production_dot(palette: Palette) -> AnyElement {
    div()
        .size(px(7.))
        .flex_none()
        .rounded_full()
        .bg(palette.error)
        .into_any_element()
}

fn short(rows: u64) -> String {
    match rows {
        0..1_000 => rows.to_string(),
        1_000..10_000 => format!("{:.1}K", rows as f64 / 1_000.),
        10_000..1_000_000 => format!("{}K", rows / 1_000),
        _ => format!("{:.1}M", rows as f64 / 1_000_000.),
    }
}
