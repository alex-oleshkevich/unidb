use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, px, uniform_list,
};
use rever_ui::{
    Palette, Panel, Panels, Side, WorkbenchState, empty_state, icon_button, panel_head,
    panel_title, status_bar, title_bar, window_controls, workbench,
};

use super::query_tab::{QueryTab, engine_label, open};
use super::suggest::SharedCatalog;
use super::{CloseTab, NewQuery, Opened, Runtime, StopStatement, ToggleTree, starting_access};
use crate::catalog::{Catalog, ObjectKind};
use crate::completion::quoted;
use crate::db::{Access, DbError, Password, Session};
use crate::project::{Connection, ConnectionKind};

const ROW_HEIGHT: f32 = 26.;
const INDENT: f32 = 14.;

enum Schema {
    Closed,
    Loading,
    // The session stays open for the tree's next refresh
    Loaded {
        catalog: Rc<Catalog>,
        _session: Session,
    },
    Failed(DbError),
}

struct Entry {
    connection: Connection,
    access: Access,
    schema: Schema,
    shared: SharedCatalog,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Node {
    Connection(usize),
    Schema(usize, String),
    Table(usize, usize),
    Note(usize),
    Query(usize),
}

struct TreeRow {
    node: Node,
    depth: usize,
    label: SharedString,
    detail: Option<SharedString>,
}

pub struct Shell {
    name: SharedString,
    entries: Vec<Entry>,
    queries: Vec<PathBuf>,
    password: Option<Password>,
    open: HashSet<Node>,
    rows: Vec<TreeRow>,
    tabs: Vec<Entity<QueryTab>>,
    active: usize,
    untitled: usize,
    workbench: Entity<WorkbenchState>,
    focus: FocusHandle,
}

impl Shell {
    pub fn new(opened: Opened, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let panel = |open, size| Panel {
            open,
            size: px(size),
        };
        let workbench = cx.new(|cx| {
            WorkbenchState::new(
                Panels {
                    left: panel(true, 252.),
                    bottom: panel(false, 200.),
                    right: panel(false, 320.),
                },
                cx,
            )
        });

        let mut this = Self {
            name: opened.name.into(),
            entries: opened
                .connections
                .into_iter()
                .map(|connection| Entry {
                    access: starting_access(&connection),
                    connection,
                    schema: Schema::Closed,
                    shared: Rc::new(RefCell::new(None)),
                })
                .collect(),
            queries: opened.queries,
            password: opened.password,
            open: HashSet::new(),
            rows: Vec::new(),
            tabs: Vec::new(),
            active: 0,
            untitled: 0,
            workbench,
            focus: cx.focus_handle(),
        };
        this.build_rows();
        if this.entries.len() == 1 {
            this.toggle(Node::Connection(0), window, cx);
            this.new_query(window, cx);
        }

        this
    }

    fn connect(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let runtime = cx.global::<Runtime>().0.clone();
        let entry = &mut self.entries[index];
        entry.schema = Schema::Loading;
        let target = entry.connection.target.clone();
        let engine = target.engine();
        let password = self.password.clone();

        cx.spawn_in(window, async move |this, cx| {
            // The tree only reads, whatever the connection allows
            let loaded = match open(runtime, target, password, Access::ReadOnly).await {
                Ok(session) => Catalog::load(&session, engine)
                    .await
                    .map(|catalog| (session, Rc::new(catalog))),
                Err(error) => Err(error),
            };
            this.update(cx, |this, cx| {
                let entry = &mut this.entries[index];
                entry.schema = match loaded {
                    Ok((session, catalog)) => {
                        entry.shared.replace(Some((engine, catalog.clone())));
                        this.open
                            .insert(Node::Schema(index, catalog.current_schema.clone()));
                        Schema::Loaded {
                            catalog,
                            _session: session,
                        }
                    }
                    Err(error) => Schema::Failed(error),
                };
                this.build_rows();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn build_rows(&mut self) {
        let mut rows = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            let node = Node::Connection(index);
            let is_open = self.open.contains(&node);
            rows.push(TreeRow {
                node,
                depth: 0,
                label: entry.connection.name.clone().into(),
                detail: Some(engine_label(entry.connection.target.engine()).into()),
            });
            if !is_open {
                continue;
            }

            let catalog = match &entry.schema {
                Schema::Closed => continue,
                Schema::Loading => {
                    rows.push(note(index, "Connecting…".to_string()));
                    continue;
                }
                Schema::Failed(error) => {
                    rows.push(note(index, error.message.clone()));
                    continue;
                }
                Schema::Loaded { catalog, .. } => catalog,
            };
            let mut schema: Option<(&str, bool)> = None;
            for (table_index, table) in catalog.tables.iter().enumerate() {
                if schema.is_none_or(|(name, _)| name != table.schema) {
                    let node = Node::Schema(index, table.schema.clone());
                    schema = Some((&table.schema, self.open.contains(&node)));
                    rows.push(TreeRow {
                        node,
                        depth: 1,
                        label: table.schema.clone().into(),
                        detail: None,
                    });
                }
                if schema.is_some_and(|(_, is_open)| is_open) {
                    rows.push(TreeRow {
                        node: Node::Table(index, table_index),
                        depth: 2,
                        label: table.name.clone().into(),
                        detail: table.estimated_rows.map(|rows| short(rows).into()),
                    });
                }
            }
        }
        rows.extend(self.queries.iter().enumerate().map(|(index, path)| {
            TreeRow {
                node: Node::Query(index),
                depth: 0,
                label: path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
                    .into(),
                detail: None,
            }
        }));
        self.rows = rows;
    }

    fn toggle(&mut self, node: Node, window: &mut Window, cx: &mut Context<Self>) {
        if !self.open.remove(&node) {
            self.open.insert(node.clone());
            if let Node::Connection(index) = node
                && matches!(
                    self.entries[index].schema,
                    Schema::Closed | Schema::Failed(_)
                )
            {
                self.connect(index, window, cx);
            }
        }
        self.build_rows();
        cx.notify();
    }

    fn pick(&mut self, node: Node, window: &mut Window, cx: &mut Context<Self>) {
        match node {
            Node::Connection(_) | Node::Schema(..) => self.toggle(node, window, cx),
            Node::Note(index) => {
                if matches!(self.entries[index].schema, Schema::Failed(_)) {
                    self.connect(index, window, cx);
                    self.build_rows();
                    cx.notify();
                }
            }
            Node::Table(index, table_index) => {
                let entry = &self.entries[index];
                let Schema::Loaded { catalog, .. } = &entry.schema else {
                    return;
                };
                let table = &catalog.tables[table_index];
                let engine = entry.connection.target.engine();
                let sql = format!(
                    "select * from {}.{};",
                    quoted(&table.schema, engine),
                    quoted(&table.name, engine)
                );
                let title = table.name.clone();
                let tab = self.add_tab(index, title, &sql, window, cx);
                tab.update(cx, |tab, cx| tab.run(window, cx));
            }
            Node::Query(index) => {
                let path = &self.queries[index];
                let title = self
                    .rows
                    .iter()
                    .find(|row| row.node == node)
                    .map(|row| row.label.clone())
                    .unwrap_or_default();
                match std::fs::read_to_string(path) {
                    Ok(text) if !self.entries.is_empty() => {
                        self.add_tab(self.current_entry(cx), title, &text, window, cx);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        // ponytail: shown in the title only, a message strip comes with saving
                        window.set_window_title(&format!("{}: {error}", path.display()));
                    }
                }
            }
        }
    }

    fn current_entry(&self, cx: &Context<Self>) -> usize {
        self.tabs
            .get(self.active)
            .and_then(|tab| {
                let connection_id = &tab.read(cx).connection.connection_id;
                self.entries
                    .iter()
                    .position(|entry| entry.connection.connection_id == *connection_id)
            })
            .unwrap_or(0)
    }

    fn new_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            return;
        }

        self.untitled += 1;
        let title = format!("Query {}", self.untitled);
        self.add_tab(self.current_entry(cx), title, "", window, cx);
    }

    fn add_tab(
        &mut self,
        index: usize,
        title: impl Into<SharedString>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<QueryTab> {
        let entry = &self.entries[index];
        let connection = entry.connection.clone();
        let access = entry.access;
        let shared = entry.shared.clone();
        let password = self.password.clone();
        let tab = cx.new(|cx| {
            QueryTab::new(
                title, text, connection, access, password, shared, window, cx,
            )
        });
        cx.observe(&tab, |_, _, cx| cx.notify()).detach();
        self.tabs.push(tab.clone());
        self.activate(self.tabs.len() - 1, window, cx);

        tab
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = index;
        if let Some(tab) = self.tabs.get(index) {
            tab.update(cx, |tab, cx| tab.focus(window, cx));
        }
        cx.notify();
    }

    fn close(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }

        self.tabs.remove(index);
        let next = if index < self.active || self.active == self.tabs.len() {
            self.active.saturating_sub(1)
        } else {
            self.active
        };
        if self.tabs.is_empty() {
            self.focus.focus(window, cx);
        }
        self.activate(next, window, cx);
    }

    fn render_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let palette = *cx.global::<Palette>();

        range
            .filter_map(|index| self.rows.get(index).map(|row| (index, row)))
            .map(|(index, row)| {
                let node = row.node.clone();
                let is_open = self.open.contains(&row.node);
                let icon = match &row.node {
                    Node::Connection(_) | Node::Schema(..) if is_open => {
                        Some(IconName::ChevronDown)
                    }
                    Node::Connection(_) | Node::Schema(..) => Some(IconName::ChevronRight),
                    Node::Table(..) | Node::Note(_) | Node::Query(_) => None,
                };
                let is_production = matches!(row.node, Node::Connection(index)
                    if self.entries[index].connection.kind == ConnectionKind::Production);
                let is_muted = match &row.node {
                    Node::Note(_) => true,
                    Node::Table(index, table) => match &self.entries[*index].schema {
                        Schema::Loaded { catalog, .. } => {
                            catalog.tables[*table].kind == ObjectKind::View
                        }
                        _ => false,
                    },
                    _ => false,
                };

                h_flex()
                    .id(("tree-row", index))
                    .w_full()
                    .h(px(ROW_HEIGHT))
                    .pl(px(8. + row.depth as f32 * INDENT))
                    .pr(px(10.))
                    .gap(px(6.))
                    .hover(|row| row.bg(palette.hover))
                    .child(div().w(px(14.)).flex_none().children(
                        icon.map(|icon| Icon::new(icon).size(px(14.)).text_color(palette.faint)),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(is_muted, |label| label.text_color(palette.muted))
                            .child(row.label.clone()),
                    )
                    .when(is_production, |row| {
                        row.child(div().size(px(7.)).rounded_full().bg(palette.error))
                    })
                    .children(row.detail.clone().map(|detail| {
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(palette.faint)
                            .child(detail)
                    }))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.pick(node.clone(), window, cx)),
                    )
                    .into_any_element()
            })
            .collect()
    }

    fn tree(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .child(panel_head(cx).child(panel_title("Databases", cx)))
            .child(
                uniform_list(
                    "tree",
                    self.rows.len(),
                    cx.processor(|this, range, _, cx| this.render_rows(range, cx)),
                )
                .flex_1()
                .min_h_0(),
            )
    }

    fn tab_strip(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = self.tabs.iter().enumerate().map(|(index, tab)| {
            let is_active = index == self.active;
            let tab = tab.read(cx);
            let is_production = tab.connection.kind == ConnectionKind::Production;

            h_flex()
                .id(("tab", index))
                .h_full()
                .flex_none()
                .max_w(px(220.))
                .pl(px(12.))
                .pr(px(4.))
                .gap(px(6.))
                .border_r_1()
                .border_color(palette.line)
                .text_color(if is_active {
                    palette.text
                } else {
                    palette.muted
                })
                .when(is_active, |tab| tab.bg(palette.editor))
                .when(is_production, |tab| {
                    tab.child(
                        div()
                            .size(px(7.))
                            .flex_none()
                            .rounded_full()
                            .bg(palette.error),
                    )
                })
                .child(div().min_w_0().truncate().child(tab.title.clone()))
                .child(
                    icon_button(("close-tab", index), IconName::Close, false, cx)
                        .size(px(22.))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close(index, window, cx)
                        })),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.activate(index, window, cx)))
        });

        h_flex()
            .id("tabs")
            .h(px(32.))
            .flex_none()
            .overflow_x_scroll()
            .bg(palette.panel)
            .border_b_1()
            .border_color(palette.line)
            .children(tabs.collect::<Vec<_>>())
            .child(
                icon_button("new-query", IconName::Plus, false, cx)
                    .on_click(cx.listener(|this, _, window, cx| this.new_query(window, cx))),
            )
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let tree_open = self.workbench.read(cx).panels().left.open;
        let active = self.tabs.get(self.active).cloned();

        let center = v_flex()
            .size_full()
            .child(self.tab_strip(palette, cx))
            .child(match &active {
                Some(tab) => div()
                    .flex_1()
                    .min_h_0()
                    .child(tab.clone())
                    .into_any_element(),
                None => empty_state("No open queries", cx).into_any_element(),
            });
        let status = status_bar(cx)
            .child(
                icon_button("toggle-tree", IconName::PanelLeft, tree_open, cx).on_click(
                    cx.listener(|this, _, window, cx| {
                        this.workbench
                            .update(cx, |state, cx| state.toggle(Side::Left, window, cx))
                    }),
                ),
            )
            .children(active.as_ref().map(|tab| {
                div()
                    .text_color(palette.muted)
                    .child(tab.read(cx).connection.name.clone())
            }))
            .child(div().flex_1())
            .children(active.as_ref().map(|tab| {
                div()
                    .text_color(palette.muted)
                    .child(tab.read(cx).position(cx))
            }));
        let title = title_bar(cx).child(
            h_flex()
                .size_full()
                .child(div().px(px(8.)).child(self.name.clone()))
                .child(div().flex_1())
                .child(window_controls(window, cx)),
        );
        let bottom_max = window.viewport_size().height;
        let tree = self.tree(cx);

        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("Shell")
            .bg(palette.bg)
            .text_color(palette.text)
            .font_family(cx.theme().font_family.clone())
            .on_action(cx.listener(|this, _: &NewQuery, window, cx| this.new_query(window, cx)))
            .on_action(
                cx.listener(|this, _: &CloseTab, window, cx| this.close(this.active, window, cx)),
            )
            .on_action(cx.listener(|this, _: &StopStatement, _, cx| {
                if let Some(tab) = this.tabs.get(this.active) {
                    tab.update(cx, |tab, cx| tab.stop(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleTree, window, cx| {
                this.workbench
                    .update(cx, |state, cx| state.toggle(Side::Left, window, cx))
            }))
            .child(title)
            .child(div().flex_1().min_h_0().child(workbench(
                &self.workbench,
                tree,
                center,
                div(),
                div(),
                bottom_max,
                cx,
            )))
            .child(status)
    }
}

fn note(index: usize, text: String) -> TreeRow {
    TreeRow {
        node: Node::Note(index),
        depth: 1,
        label: text.into(),
        detail: None,
    }
}

fn short(rows: u64) -> String {
    match rows {
        0..1_000 => rows.to_string(),
        1_000..10_000 => format!("{:.1}K", rows as f64 / 1_000.),
        10_000..1_000_000 => format!("{}K", rows / 1_000),
        _ => format!("{:.1}M", rows as f64 / 1_000_000.),
    }
}
