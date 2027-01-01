use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{
    Editor, EditorState, Enter, IndentInline, InputEvent, OutdentInline,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu};
use gpui_kit::component::table::{TableDelegate as _, TableEvent, TableState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable as _, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, Task, WeakEntity, Window, div, px, transparent_black,
};
use rever_ui::{Palette, icon_button};

use super::cell_menu::{
    CellMenu, copy_items, copy_marked, focus_rows, follow, menu_position, open_value, reselect,
    select_clicked,
};
use super::clipboard::copy as copy_text;
use super::controls::{menu_item, normal, segments, small};
use super::exporter::{Answered, Asked, Exporter, NOTHING_MARKED, Scope, Wanted};
use super::fragment::highlighter;
use super::grid::{Grid, GridEvent, GridView, Header, grid_state, short};
use super::offline::Offline;
use super::query_tab::{CLOCK, mark};
use super::reader::{Heard, SharedReader};
use super::result::{duration, grouped};
use super::shell::{Entry, Shell};
use super::suggest::{FieldCompletion, SharedCatalog, accept};
use super::{CopyCell, NextPage, PreviousPage, ReloadRows, Runtime};
use crate::browse::{Field, Page, PageSql, identity, next_order, sorted};
use crate::catalog::{Catalog, ObjectKind, Table};
use crate::completion::matched;
use crate::db::{
    Access, Cell as Value, Column, DbError, End, Engine, Event, Limits, Row, Run, Session,
};
use crate::filter::{Mistake, misread_name, mistake, pasted};
use crate::layout::SavedTable;
use crate::project::Connection;
use crate::secrets::Login;
use crate::settings::{Setting, Settings};
use crate::text::CellStyle;
use crate::value::{Link, Relations, links, relations, value_sql};

const MESSAGE_CHARS: usize = 2_000;
// A page that comes sooner shows no Stop button, which would only flash
const STOP_AFTER: Duration = Duration::from_millis(300);

// How far a page got. The first two are read again without the user asking
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    // It is wrong for the table as the tree knows it
    Refused,
    Unsent,
    // The connection was lost, and the page may be what took the server down
    Sent,
    // Or stopped by the timeout
    Answered,
}

enum Load {
    Idle,
    // Back from the last run, or not approved yet: only the user sends its query
    Restored {
        // Pressed before the connection was approved
        is_asked: bool,
    },
    Running {
        since: Instant,
        reach: Rc<Cell<Reach>>,
    },
    Ready,
    Failed {
        message: SharedString,
        fix: Option<(Page, Mistake)>,
        reach: Reach,
    },
    Stopped,
}

struct Shown {
    page: Page,
    // As it was when the rows were read; the tree can know a newer one
    table: Table,
    // The tree it was read with
    catalog: Weak<Catalog>,
    // The cells of `identity`, for each row
    identities: Vec<Row>,
    rows: usize,
    has_next: bool,
    millis: u128,
}

pub struct TableTab {
    pub table: Table,
    pub connection: Connection,
    pub access: Access,
    login: Login,
    needs_approval: bool,
    catalog: SharedCatalog,
    reader: SharedReader,
    settings: Entity<Settings>,
    shell: WeakEntity<Shell>,
    pub grid: Entity<TableState<Grid>>,
    pub exporter: Entity<Exporter>,
    // The foreign keys of this table in the catalog they come from
    links: Option<(Arc<Catalog>, Vec<Link>)>,
    filter: Entity<EditorState>,
    order: Entity<EditorState>,
    focus: FocusHandle,
    load: Load,
    // The page the user asked for last, whatever became of it; text in the fields is not asked for
    asked: Page,
    shown: Option<Shown>,
    menu: Option<CellMenu>,
    _load: Option<Task<()>>,
    _clock: Option<Task<()>>,
}

impl TableTab {
    pub fn new(
        table: Table,
        first: Page,
        entry: &Entry,
        shell: WeakEntity<Shell>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let grid = cx.new(|cx| grid_state(Grid::for_table(), window, cx));
        cx.subscribe_in(&grid, window, Self::on_table_event)
            .detach();
        cx.subscribe_in(&grid, window, Self::on_grid_event).detach();
        let fields = [Field::Filter, Field::Order].map(|field| {
            let text = first.text(field).to_string();
            let field = cx.new(|cx| {
                let mut state = line_editor(field, window, cx);
                state.set_value(text, window, cx);
                state
            });
            cx.subscribe_in(
                &field,
                window,
                |this, field, event, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.apply(window, cx),
                    InputEvent::Change => this.edited(cx),
                    // The keyboard or a click came to a field that has nothing to read yet
                    InputEvent::Focus => field.clone().update(cx, |field, cx| {
                        if field.value().is_empty() {
                            field.show_completions(window, cx);
                        }
                    }),
                    _ => {}
                },
            )
            .detach();
            field
        });
        let [filter, order] = fields;
        let settings = entry.settings.clone();
        let style = CellStyle::of(settings.read(cx));
        grid.update(cx, |grid, _| grid.delegate_mut().set_style(style));
        cx.observe(&settings, |this, settings, cx| {
            let style = CellStyle::of(settings.read(cx));
            this.grid.update(cx, |grid, cx| {
                if grid.delegate_mut().set_style(style) {
                    grid.refresh(cx);
                }
            });
        })
        .detach();
        let exporter = cx.new(|cx| {
            let engine = entry.connection.target.engine();
            let scopes = &[Scope::Filtered, Scope::Loaded, Scope::Marked];
            let saves = entry.saves.clone();
            Exporter::new(engine, table.name.clone(), scopes, saves, window, cx)
        });
        cx.subscribe(&exporter, Self::export).detach();
        cx.subscribe_in(&exporter, window, |this, _, _: &Answered, window, cx| {
            this.recheck(Heard::Answer, window, cx);
        })
        .detach();
        cx.observe(&exporter, |_, _, cx| cx.notify()).detach();

        Self {
            table,
            connection: entry.connection.clone(),
            access: entry.access,
            login: entry.login.clone(),
            needs_approval: entry.is_changed(),
            catalog: entry.shared.clone(),
            reader: entry.reader.clone(),
            settings,
            shell,
            grid,
            exporter,
            links: None,
            filter,
            order,
            focus: cx.focus_handle(),
            load: Load::Idle,
            asked: first,
            shown: None,
            menu: None,
            _load: None,
            _clock: None,
        }
    }

    pub fn title(&self) -> SharedString {
        self.table.name.clone().into()
    }

    pub fn shows(&self, connection_id: &str, table: &Table) -> bool {
        self.connection.connection_id == connection_id
            && self.table.schema == table.schema
            && self.table.name == table.name
    }

    pub fn has_filter(&self, filter: &str) -> bool {
        !matches!(self.load, Load::Failed { .. } | Load::Stopped) && self.asked.filter == filter
    }

    pub fn restored(
        saved: SavedTable,
        entry: &Entry,
        shell: WeakEntity<Shell>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // The tree tells the rest of it before the rows are read
        let table = Table {
            schema: saved.schema,
            name: saved.name,
            kind: if saved.is_view {
                ObjectKind::View
            } else {
                ObjectKind::Table
            },
            estimated_rows: None,
            has_rowid: false,
            columns: Vec::new(),
            has_hidden_columns: false,
        };
        let first = Page {
            filter: saved.filter,
            order: saved.order,
            ..Page::default()
        };
        let mut this = Self::new(table, first, entry, shell, window, cx);
        this.load = Load::Restored { is_asked: false };

        this
    }

    pub fn saved(&self) -> SavedTable {
        SavedTable {
            connection_id: self.connection.connection_id.clone(),
            schema: self.table.schema.clone(),
            name: self.table.name.clone(),
            is_view: self.table.kind == ObjectKind::View,
            filter: self.asked.filter.clone(),
            order: self.asked.order.clone(),
        }
    }

    pub fn open(&mut self) {
        if matches!(self.load, Load::Restored { .. }) {
            self.load = Load::Idle;
        }
    }

    pub fn refused(&mut self) {
        if let Load::Restored { is_asked } = &mut self.load {
            *is_asked = false;
        }
    }

    pub fn catalog(&self) -> Option<Arc<Catalog>> {
        self.catalog
            .borrow()
            .as_ref()
            .map(|(_, catalog)| catalog.clone())
    }

    pub fn relations(&mut self, row: usize, cx: &App) -> Relations {
        let Some((engine, catalog)) = self.catalog.borrow().clone() else {
            return Relations::default();
        };
        let Some(table) = catalog.table(engine, &self.table.schema, &self.table.name) else {
            return Relations::default();
        };
        let known = self.links.take();
        let known = known.filter(|(from, _)| Arc::ptr_eq(from, &catalog));
        let (_, links) = self.links.insert(known.unwrap_or_else(|| {
            let links = links(&catalog, table, engine);
            (catalog.clone(), links)
        }));

        let grid = self.grid.read(cx).delegate();
        relations(links, engine, |name| grid.cell_named(row, name))
    }

    pub fn home(&self) -> (WeakEntity<Shell>, String) {
        (self.shell.clone(), self.connection.connection_id.clone())
    }

    // The whole value of a cell the grid holds the head of; none when nothing finds its row again
    pub fn read_value(
        &self,
        row: usize,
        column: usize,
        cx: &App,
    ) -> Option<impl Future<Output = Result<(Value, usize), DbError>> + use<>> {
        let engine = self.connection.target.engine();
        let grid = self.grid.read(cx).delegate();
        let cells = grid.row(row)?;
        let head = cells.get(column)?.clone();
        let Shown {
            table, identities, ..
        } = self.shown.as_ref()?;
        let hidden = identities.get(row).map_or(&[][..], Vec::as_slice);
        let sql = value_sql(table, engine, grid.columns(), cells, hidden, column)?;
        let runtime = cx.global::<Runtime>().clone();
        let reader = self.reader.clone();
        let connection = self.connection.clone();
        let login = self.login.clone();

        Some(async move {
            let run = |session: &Session| session.run_value(sql);
            // The value panel tells of its own answer
            let (_, rows) = read(reader, runtime, connection, login, run, || {}).await?;
            if rows.len() > 1 {
                return Err(DbError::new(
                    "Another row looks the same, so the rest is not shown",
                ));
            }
            let row = rows.into_iter().next();
            let [value, len] = row
                .and_then(|row| <[Value; 2]>::try_from(row).ok())
                .filter(|[value, _]| is_same(&head, value))
                .ok_or_else(|| DbError::new("The row has changed since it was read"))?;
            let len = match (&len, &value) {
                (Value::Number(len), _) => len.parse().ok(),
                (_, Value::Text(text)) => Some(text.len()),
                (_, Value::CutText { len, .. } | Value::Bytes { len, .. }) => Some(*len),
                _ => None,
            };
            let len = len.ok_or_else(|| DbError::new("The server did not tell the length"))?;

            Ok((value, len))
        })
    }

    pub fn status(&self) -> Vec<String> {
        if let Load::Running { since, .. } = &self.load {
            return vec![format!("{:.1} s", since.elapsed().as_secs_f32())];
        }

        let Some(shown) = &self.shown else {
            return Vec::new();
        };
        let first = shown.page.first_row();
        let range = if shown.rows == 0 {
            "0 rows".to_string()
        } else {
            format!("{}–{}", grouped(first + 1), grouped(first + shown.rows))
        };

        vec![range, duration(shown.millis)]
    }

    pub fn connect_to(&mut self, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(window, cx);
        self.shown = None;
        // A condition written for one server is not sent to another
        let is_same_server = self.connection.target == entry.connection.target
            && self.connection.ssh == entry.connection.ssh;
        if !is_same_server {
            self.asked = Page::default();
            for field in [&self.filter, &self.order] {
                field.update(cx, |field, cx| field.set_value("", window, cx));
            }
        }
        self.connection = entry.connection.clone();
        let engine = self.connection.target.engine();
        self.exporter
            .update(cx, |exporter, _| exporter.engine = engine);
        self.access = entry.access;
        self.login = entry.login.clone();
        self.needs_approval = entry.is_changed();
        self.catalog = entry.shared.clone();
        self.reader = entry.reader.clone();
        // Rows of the old address must not stand under the new one
        self._load = None;
        let waits = match &self.load {
            Load::Restored { is_asked } => !is_asked || self.needs_approval,
            Load::Failed { reach, .. } => {
                is_same_server && matches!(reach, Reach::Sent | Reach::Answered)
            }
            Load::Running { reach, .. } => is_same_server && reach.get() == Reach::Sent,
            Load::Stopped => is_same_server,
            Load::Idle | Load::Ready => false,
        };
        if !waits {
            self.load = Load::Idle;
        } else if matches!(self.load, Load::Running { .. }) {
            self.load = Load::Stopped;
        }
        self.grid.update(cx, |grid, cx| {
            grid.delegate_mut().set_columns(Vec::new());
            grid.refresh(cx);
            cx.notify();
        });
        cx.notify();
    }

    // The rows stay, but the fields offer the columns of the new tree
    pub fn catalog_loaded(&mut self, cx: &mut Context<Self>) {
        let engine = self.connection.target.engine();
        let Some(catalog) = self.catalog() else {
            return;
        };
        if let Some(table) = catalog.table(engine, &self.table.schema, &self.table.name) {
            self.suggest(table, &catalog, cx);
        }
    }

    pub fn load_first(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.load, Load::Idle) {
            self.load(self.asked.clone(), window, cx);
        }
    }

    pub fn fail_first(&mut self, error: &DbError, cx: &mut Context<Self>) {
        let waits = matches!(
            self.load,
            Load::Idle
                | Load::Failed {
                    reach: Reach::Unsent,
                    ..
                }
        );
        if waits {
            self.fail(error.message.clone(), Reach::Unsent, cx);
        }
    }

    // The tree has read the server, so a page that never left can go
    pub fn back_online(&mut self, cx: &mut Context<Self>) {
        if let Load::Failed {
            reach: Reach::Refused | Reach::Unsent,
            ..
        } = self.load
        {
            self.load = Load::Idle;
            cx.notify();
        }
    }

    // The user asks for the lost page once more, so it waits like one that was never sent
    pub fn ask_lost(&mut self) {
        if let Load::Failed { reach, .. } = &mut self.load
            && *reach == Reach::Sent
        {
            *reach = Reach::Unsent;
        }
    }

    fn offline(&self, cx: &App) -> Option<Offline> {
        self.shell
            .read_with(cx, |shell, _| {
                shell.offline(&self.connection.connection_id, self.shell.clone())
            })
            .ok()?
    }

    pub fn recheck(&self, heard: Heard, window: &mut Window, cx: &mut Context<Self>) {
        let shell = self.shell.clone();
        let connection_id = self.connection.connection_id.clone();
        window.defer(cx, move |window, cx| {
            shell
                .update(cx, |shell, cx| {
                    shell.recheck(&connection_id, heard, window, cx);
                })
                .ok();
        });
    }

    // The first look at a table is what loads it
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load_first(window, cx);
        if !self.focus_rows(window, cx) && !self.grid.focus_handle(cx).is_focused(window) {
            self.focus.focus(window, cx);
        }
    }

    pub fn focus_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        focus_rows(&self.grid, window, cx)
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.load, Load::Running { .. }) {
            self.exporter.update(cx, Exporter::stop);
            return;
        }

        // Dropping the task drops its run, which cancels the query on the server
        self._load = None;
        self.load = if let Some(shown) = &self.shown {
            self.asked = shown.page.clone();
            Load::Ready
        } else {
            Load::Stopped
        };
        cx.notify();
    }

    fn field(&self, field: Field) -> &Entity<EditorState> {
        match field {
            Field::Filter => &self.filter,
            Field::Order => &self.order,
        }
    }

    fn edited(&mut self, cx: &mut Context<Self>) {
        self.clear_marks(cx);
        // Its place in the text is gone
        if let Load::Failed { fix, .. } = &mut self.load {
            *fix = None;
        }
        cx.notify();
    }

    fn clear_marks(&self, cx: &mut Context<Self>) {
        for field in [&self.filter, &self.order] {
            field.update(cx, |field, cx| {
                if let Some(marks) = field.diagnostics_mut() {
                    marks.clear();
                }
                cx.notify();
            });
        }
    }

    fn suggest(&self, table: &Table, catalog: &Arc<Catalog>, cx: &mut Context<Self>) {
        for field in [Field::Filter, Field::Order] {
            let provider = FieldCompletion {
                field,
                engine: self.connection.target.engine(),
                table: table.clone(),
                catalog: catalog.clone(),
                was_deleted: Cell::new(false),
                settings: self.settings.clone(),
            };
            self.field(field).update(cx, |field, _| {
                field.lsp_mut().completion_provider = Some(Rc::new(provider));
            });
        }
    }

    fn refuse(
        &mut self,
        error: DbError,
        reach: Reach,
        sql: &PageSql,
        page: Page,
        cx: &mut Context<Self>,
    ) {
        let engine = self.connection.target.engine();
        // Text typed since the request has its own places
        let is_same = self.page(page.number, cx) == page;
        let found = mistake(&error, sql, &page, engine, &self.table).filter(|_| is_same);
        if let Some(found) = &found {
            let message = error.message.chars().take(MESSAGE_CHARS).collect();
            self.field(found.field).update(cx, |field, cx| {
                mark(field, found.range.clone(), message);
                cx.notify();
            });
        }
        self.fail(error.message, reach, cx);
        if let Load::Failed { fix, .. } = &mut self.load {
            *fix = found
                .filter(|found| found.column.is_some())
                .map(|found| (page, found));
        }
    }

    fn fix(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Load::Failed {
            fix: Some((page, mistake)),
            ..
        } = &self.load
        else {
            return;
        };
        let Some(text) = mistake.fixed(page, self.connection.target.engine()) else {
            return;
        };

        self.field(mistake.field)
            .update(cx, |field, cx| field.replace_all(text, window, cx));
        self.apply(window, cx);
    }

    fn page(&self, number: usize, cx: &Context<Self>) -> Page {
        Page {
            filter: self.filter.read(cx).value().to_string(),
            order: self.order.read(cx).value().to_string(),
            number,
            rows: self.asked.rows,
        }
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load(self.page(0, cx), window, cx);
    }

    // Shows the same page again; text typed since then waits for Enter
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(link) = &self.login.link {
            link.retry();
        }
        self.load(self.asked.clone(), window, cx);
    }

    fn turn(&mut self, is_next: bool, window: &mut Window, cx: &mut Context<Self>) {
        // The page on its way may answer a new filter, and this one would replace it
        let is_running = matches!(self.load, Load::Running { .. });
        let Some(shown) = self
            .shown
            .as_ref()
            .filter(|_| self.can_turn(is_next) && !is_running)
        else {
            return;
        };

        let mut page = shown.page.clone();
        if is_next {
            page.number += 1;
        } else {
            page.number -= 1;
        }
        self.load(page, window, cx);
    }

    fn can_turn(&self, is_next: bool) -> bool {
        self.shown.as_ref().is_some_and(|shown| {
            if is_next {
                shown.has_next
            } else {
                shown.page.number > 0
            }
        })
    }

    fn sort(&mut self, shown_column: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self
            .grid
            .read(cx)
            .delegate()
            .column_name(shown_column)
            .map(str::to_string)
        else {
            return;
        };
        if !self.can_sort(&name) {
            return;
        }

        let current = self.order.read(cx).value();
        let order = next_order(&current, &name, self.connection.target.engine());
        self.set_order(order, window, cx);
    }

    // Of a column newer than the tree nothing is known, and only PostgreSQL can refuse
    fn can_sort(&self, name: &str) -> bool {
        let engine = self.connection.target.engine();
        let catalog = self.catalog();
        // The tree can be newer than the rows
        let table = catalog
            .as_ref()
            .and_then(|catalog| catalog.table(engine, &self.table.schema, &self.table.name))
            .unwrap_or(&self.table);

        table
            .columns
            .iter()
            .find(|column| column.name == name)
            .map_or(engine != Engine::Postgres, |column| column.has_order)
    }

    fn set_order(&mut self, order: String, window: &mut Window, cx: &mut Context<Self>) {
        self.order
            .update(cx, |field, cx| field.set_value(order.clone(), window, cx));

        // A condition being typed waits for Enter
        let page = Page {
            filter: self.asked.filter.clone(),
            order,
            ..Page::default()
        };
        self.load(page, window, cx);
    }

    fn load(&mut self, mut page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.asked = page.clone();
        self.exporter.update(cx, Exporter::close);
        if self.needs_approval {
            self.load = Load::Restored { is_asked: true };
            cx.notify();
            let shell = self.shell.clone();
            let connection_id = self.connection.connection_id.clone();
            window.defer(cx, move |window, cx| {
                shell
                    .update(cx, |shell, cx| {
                        shell.ask_approval(&connection_id, window, cx)
                    })
                    .ok();
            });
            return;
        }

        // The same rows stay on the screen when the size of a page has changed
        let settings = self.settings.read(cx);
        let rows = settings.number(Setting::PageRows) as usize;
        page.number = page.first_row() / rows;
        page.rows = rows;
        self.asked = page.clone();
        let limits = Limits {
            timeout: settings.seconds(Setting::StatementTimeout),
            ..Limits::of(page.rows + 1).closed()
        };

        // Its rows must not replace what this request shows, not even an error
        self._load = None;
        let engine = self.connection.target.engine();
        let catalog = self
            .catalog
            .borrow()
            .as_ref()
            .map(|(_, catalog)| catalog.clone());
        let Some(catalog) = catalog else {
            self.load = Load::Idle;
            let shell = self.shell.clone();
            let connection_id = self.connection.connection_id.clone();
            window.defer(cx, move |window, cx| {
                shell
                    .update(cx, |shell, cx| shell.load_tree(&connection_id, window, cx))
                    .ok();
            });
            cx.notify();
            return;
        };
        let found = catalog.table(engine, &self.table.schema, &self.table.name);
        let Some(table) = found.cloned() else {
            let message = format!(
                "The tree has no table {}.{}",
                self.table.schema, self.table.name
            );
            self.fail(message, Reach::Refused, cx);
            return;
        };
        self.table = table;
        self.suggest(&self.table, &catalog, cx);
        self.clear_marks(cx);
        let sql = match PageSql::new(&self.table, engine, &page) {
            Ok(sql) => sql,
            Err(error) => {
                self.fail(error.to_string(), Reach::Refused, cx);
                return;
            }
        };

        if engine == Engine::Sqlite {
            // A column of rows older than the tree can be gone by now
            let is_current = self
                .shown
                .as_ref()
                .is_some_and(|shown| shown.catalog.as_ptr() == Arc::as_ptr(&catalog));
            let grid = self.grid.read(cx).delegate();
            let columns = if is_current { grid.columns() } else { &[] };
            let shown: Vec<String> = columns.iter().map(|column| column.name.clone()).collect();
            if let Some(error) = misread_name(&sql, &page, &self.table, &shown) {
                self.refuse(error, Reach::Refused, &sql, page, cx);
                return;
            }
        }

        let since = Instant::now();
        let reach = Rc::new(Cell::new(Reach::Unsent));
        self.load = Load::Running {
            since,
            reach: reach.clone(),
        };
        self._clock = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CLOCK).await;
                let is_running = this.update(cx, |this, cx| {
                    cx.notify();
                    matches!(this.load, Load::Running { .. })
                });
                if !matches!(is_running, Ok(true)) {
                    return;
                }
            }
        }));
        let runtime = cx.global::<Runtime>().clone();
        let reader = self.reader.clone();
        let connection = self.connection.clone();
        let login = self.login.clone();
        let catalog = Arc::downgrade(&catalog);
        self._load = Some(cx.spawn_in(window, async move |this, cx| {
            let (tab, mut told) = (this.clone(), cx.clone());
            // Told as the page begins to come: Stop gives up the rest
            let answered = move || {
                tab.update_in(&mut told, |tab, window, cx| {
                    tab.recheck(Heard::Answer, window, cx);
                })
                .ok();
            };
            let text = sql.text.clone();
            let run = |session: &Session| {
                reach.set(Reach::Sent);
                session.run_page(text, limits)
            };
            let result = read(reader, runtime, connection, login, run, answered).await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(read) => {
                    this.recheck(Heard::Answer, window, cx);
                    this.show(page, read, catalog, since.elapsed().as_millis(), window, cx);
                }
                Err(error) => {
                    this.recheck(Heard::of(&error), window, cx);
                    let reach = match reach.get() {
                        Reach::Sent if !error.connection_lost => Reach::Answered,
                        reach => reach,
                    };
                    this.refuse(error, reach, &sql, page, cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn fail(&mut self, message: String, reach: Reach, cx: &mut Context<Self>) {
        let message: String = message.chars().take(MESSAGE_CHARS).collect();
        self.load = Load::Failed {
            message: message.into(),
            fix: None,
            reach,
        };
        cx.notify();
    }

    fn show(
        &mut self,
        page: Page,
        (mut columns, mut rows): (Vec<Column>, Vec<Row>),
        catalog: Weak<Catalog>,
        millis: u128,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The menu and the export form are about the rows that go away
        self.close_menu(window, cx);
        let has_next = rows.len() > page.rows;
        rows.truncate(page.rows);
        let hidden = identity(&self.table, self.connection.target.engine()).len();
        let own = columns.len().saturating_sub(hidden);
        columns.truncate(own);
        let identities = if hidden == 0 {
            Vec::new()
        } else {
            rows.iter_mut().map(|row| row.split_off(own)).collect()
        };
        let count = rows.len();
        let is_same_page = self.shown.as_ref().is_some_and(|shown| shown.page == page);
        let is_same_order = self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.page.order == page.order);
        let headers = self.headers();
        self.exporter
            .update(cx, |exporter, _| exporter.know(&self.table.columns));
        let sorted = sorted(&page.order, self.connection.target.engine());

        self.grid.update(cx, |grid, cx| {
            let selected = grid.delegate().selected;
            let delegate = grid.delegate_mut();
            delegate.headers = headers;
            delegate.sorted = sorted;
            delegate.first_row = page.first_row();
            delegate.set_columns(columns);
            delegate.push(rows);
            delegate.is_done = true;
            grid.refresh(cx);
            if count == 0 {
                grid.clear_selection(cx);
            } else {
                let (row, column) = selected.unwrap_or((0, 1));
                let delegate = grid.delegate();
                let ordered = delegate.sorted.first().filter(|_| !is_same_order);
                let column = ordered
                    .and_then(|(name, _)| delegate.place_of(name))
                    .unwrap_or(column)
                    .min(delegate.columns_count(cx).saturating_sub(1));
                let row = if is_same_page { row.min(count - 1) } else { 0 };
                grid.set_selected_cell(row, column, cx);
                if !is_same_page {
                    grid.scroll_to_row(0, cx);
                }
            }
            cx.notify();
        });
        self.load = Load::Ready;
        self.shown = Some(Shown {
            page,
            table: self.table.clone(),
            catalog,
            identities,
            rows: count,
            has_next,
            millis,
        });
        if self.focus.is_focused(window) {
            self.focus_rows(window, cx);
        }
        cx.notify();
    }

    fn headers(&self) -> HashMap<String, Header> {
        let catalog = self.catalog.borrow();
        let links = catalog
            .iter()
            .flat_map(|(_, catalog)| &catalog.foreign_keys);
        let linked: Vec<&str> = links
            .filter(|link| link.schema == self.table.schema && link.table == self.table.name)
            .map(|link| link.column.as_str())
            .collect();

        self.table
            .columns
            .iter()
            .map(|column| {
                let icon = if column.key_place.is_some() {
                    Some(Lucide::KeyRound)
                } else if linked.contains(&column.name.as_str()) {
                    Some(Lucide::Link2)
                } else {
                    None
                };
                let header = Header {
                    icon,
                    type_name: column.type_name.clone(),
                };
                (column.name.clone(), header)
            })
            .collect()
    }

    fn on_table_event(
        &mut self,
        grid: &Entity<TableState<Grid>>,
        event: &TableEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        follow(grid, event, window, cx);
        if let TableEvent::RightClickedCell(row, column) = event {
            self.open_menu(Some(*row), *column, window, cx);
        }
    }

    fn on_grid_event(
        &mut self,
        _: &Entity<TableState<Grid>>,
        event: &GridEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            GridEvent::Sort(column) => self.sort(*column, window, cx),
            GridEvent::Menu(column) => self.open_menu(None, *column, window, cx),
        }
    }

    // A header has no row
    fn open_menu(
        &mut self,
        row: Option<usize>,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let table = self.grid.clone();
        if let Some(row) = row {
            select_clicked(&table, row, column, cx);
        }
        let grid = table.read(cx).delegate();
        let Some(name) = grid.column_name(column).map(str::to_string) else {
            return;
        };
        let is_pinned = grid.is_pinned(column);
        let can_sort = self.can_sort(&name);
        let engine = self.connection.target.engine();
        let this = cx.weak_entity();
        let exporter = self.exporter.clone();

        let menu = PopupMenu::build(window, cx, |menu, _, cx| {
            let act = |label: &'static str, change: fn(&mut Grid, &str)| {
                let this = this.clone();
                let name = name.clone();
                menu_item(label).on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.change_columns(cx, |grid| change(grid, &name));
                    })
                    .ok();
                })
            };
            let order = |label: &'static str, order: String| {
                let this = this.clone();
                let name = name.clone();
                let item = menu_item(label).disabled(!can_sort);
                item.on_click(move |_, window, cx| {
                    this.update(cx, |this, cx| {
                        // The tree can have come while the menu was open
                        if this.can_sort(&name) {
                            this.set_order(order.clone(), window, cx);
                        }
                    })
                    .ok();
                })
            };
            let ascending = next_order("", &name, engine);
            let descending = next_order(&ascending, &name, engine);
            let menu = match row {
                Some(row) => copy_items(open_value(menu), &table, &exporter, row, column, cx),
                None => {
                    let name = name.clone();
                    menu.item(menu_item("Copy column name").on_click(move |_, _, cx| {
                        copy_text(name.clone(), cx);
                    }))
                }
            };

            menu.separator()
                .item(order("Sort ascending", ascending))
                .item(order("Sort descending", descending))
                .separator()
                .item(act(
                    if is_pinned {
                        "Unpin column"
                    } else {
                        "Pin column"
                    },
                    Grid::toggle_pin,
                ))
                .item(act("Hide column", Grid::toggle))
        });
        self.set_menu_open(true, cx);
        let focus = table.focus_handle(cx);
        let position = menu_position(&table, window, cx);
        self.menu = Some(CellMenu::open(
            focus,
            position,
            menu,
            window,
            cx,
            |this, cx| {
                this.menu = None;
                this.set_menu_open(false, cx);
            },
        ));
    }

    fn export(&mut self, exporter: Entity<Exporter>, asked: &Asked, cx: &mut Context<Self>) {
        let Some(shown) = &self.shown else {
            return;
        };
        let grid = self.grid.read(cx).delegate();
        if asked.scope == Scope::Marked && grid.marked().is_none() {
            exporter.update(cx, |exporter, cx| exporter.fail(NOTHING_MARKED, cx));
            return;
        }
        let (columns, order, rows) = match asked.scope {
            Scope::Filtered => grid.snapshot(0),
            Scope::Loaded => grid.snapshot(usize::MAX),
            Scope::Marked => grid.marked_rows(false),
        };
        let wanted = match asked.scope {
            Scope::Filtered => {
                let engine = self.connection.target.engine();
                // Text typed since the rows were read is not on the screen yet
                match PageSql::all(&shown.table, engine, &shown.page) {
                    Ok(sql) => Wanted::Table {
                        connection: Box::new(self.connection.clone()),
                        login: self.login.clone(),
                        sql: sql.text,
                    },
                    Err(error) => {
                        exporter.update(cx, |exporter, cx| exporter.fail(&error.to_string(), cx));
                        return;
                    }
                }
            }
            Scope::Loaded | Scope::Marked => Wanted::Rows(rows),
        };

        exporter.update(cx, |exporter, cx| {
            exporter.start(asked.goal, columns, order, wanted, cx);
        });
    }

    pub fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.exporter.update(cx, Exporter::close);
        if let Some(menu) = self.menu.take() {
            menu.close(window, cx);
            self.set_menu_open(false, cx);
            cx.notify();
        }
    }

    // The tooltip of a header would cover the menu
    fn set_menu_open(&mut self, is_open: bool, cx: &mut Context<Self>) {
        self.grid.update(cx, |grid, cx| {
            grid.delegate_mut().hides_types = is_open;
            cx.notify();
        });
    }

    pub fn change_columns(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Grid)) {
        self.grid.update(cx, |grid, cx| {
            change(grid.delegate_mut());
            grid.refresh(cx);
            reselect(grid, cx);
            cx.notify();
        });
        cx.notify();
    }

    fn toolbar(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let is_slow =
            matches!(self.load, Load::Running { since, .. } if since.elapsed() >= STOP_AFTER);
        let can_export = self.shown.is_some() && self.grid.read(cx).delegate().has_columns();
        let grid = self.grid.clone();
        let this = cx.weak_entity();
        let columns_menu = icon_button("columns", Lucide::Columns3, false, cx)
            .tooltip("Columns")
            .dropdown_menu(move |menu, _, cx| {
                let columns = grid.read(cx).delegate().all_columns();
                columns
                    .into_iter()
                    .fold(menu.scrollable(true), |menu, (name, is_shown)| {
                        let this = this.clone();
                        let item = menu_item(short(&name)).checked(is_shown);
                        menu.item(item.on_click(move |_, _, cx| {
                            this.update(cx, |this, cx| {
                                this.change_columns(cx, |grid| grid.toggle(&name));
                            })
                            .ok();
                        }))
                    })
            });

        h_flex()
            .h(px(36.))
            .flex_none()
            .px(px(8.))
            .gap(px(4.))
            .border_b_1()
            .border_color(palette.line)
            .child(segments("table-view", ["Data"], 0, cx, |_, _, _, _| {}))
            .child(div().flex_1())
            .child(self.exporter.update(cx, |exporter, cx| exporter.status(cx)))
            .when(is_slow, |bar| {
                bar.child(
                    small(Button::new("stop"))
                        .icon(Lucide::Square)
                        .label("Stop")
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
            })
            .child(
                icon_button("previous-page", Lucide::ChevronLeft, false, cx)
                    .tooltip_with_action("Previous page", &PreviousPage, Some("Table"))
                    .disabled(!self.can_turn(false))
                    .on_click(cx.listener(|this, _, window, cx| this.turn(false, window, cx))),
            )
            .child(
                icon_button("next-page", Lucide::ChevronRight, false, cx)
                    .tooltip_with_action("Next page", &NextPage, Some("Table"))
                    .disabled(!self.can_turn(true))
                    .on_click(cx.listener(|this, _, window, cx| this.turn(true, window, cx))),
            )
            .child(columns_menu)
            .child(
                self.exporter
                    .update(cx, |exporter, cx| exporter.button(can_export, cx)),
            )
            .child(
                icon_button("reload", Lucide::RefreshCw, false, cx)
                    .tooltip_with_action("Reload", &ReloadRows, Some("Table"))
                    .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
            )
    }

    fn fields(
        &self,
        palette: Palette,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let mono = cx.theme().mono_font_family.clone();
        let size = cx.theme().mono_font_size;
        let engine = self.connection.target.engine();
        let field = |label: &'static str, state: &Entity<EditorState>| {
            let has_focus = state.focus_handle(cx).is_focused(window);
            h_flex()
                .h(px(30.))
                .min_w_0()
                // An editor would indent with Tab
                // The editor would start a second line, which the field cannot show
                .capture_action(|enter: &Enter, _, cx| {
                    if enter.shift {
                        cx.stop_propagation();
                    }
                })
                .capture_action({
                    let state = state.clone();
                    move |_: &IndentInline, window, cx| {
                        // The list of an empty field opened by itself, and Tab only passes by
                        let is_empty = state.read(cx).value().is_empty();
                        if is_empty || !accept(&state, window, cx) {
                            state.update(cx, |state, cx| state.dismiss_lsp_overlays(cx));
                            window.focus_next(cx);
                        }
                        cx.stop_propagation();
                    }
                })
                .capture_action({
                    let state = state.clone();
                    move |_: &OutdentInline, window, cx| {
                        state.update(cx, |state, cx| state.dismiss_lsp_overlays(cx));
                        window.focus_prev(cx);
                        cx.stop_propagation();
                    }
                })
                .pl(px(9.))
                .font_family(mono.clone())
                .border_1()
                .border_color(if has_focus {
                    palette.accent
                } else {
                    transparent_black()
                })
                .child(
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(palette.faint)
                        .child(label),
                )
                .child(
                    div().flex_1().min_w_0().child(
                        Editor::new(state)
                            .appearance(false)
                            .h(px(28.))
                            .line_height(px(28.))
                            .xsmall()
                            .text_size(size)
                            .on_paste({
                                let state = state.clone();
                                move |item, window, cx| {
                                    let text = item.text().unwrap_or_default();
                                    // The editor pastes at every caret by itself
                                    let is_plain = !text.contains(['\n', '\r']);
                                    if is_plain || state.read(cx).selections().len() > 1 {
                                        return false;
                                    }
                                    state.update(cx, |state, cx| {
                                        let (line, caret) = pasted(
                                            &state.value(),
                                            state.selected_range(),
                                            &text,
                                            engine,
                                        );
                                        state.replace_all(line, window, cx);
                                        state.set_selected_range(caret..caret, cx);
                                    });

                                    true
                                }
                            })
                            .aria_label(label),
                    ),
                )
        };

        h_flex()
            .flex_none()
            .border_b_1()
            .border_color(palette.line)
            .child(
                field("WHERE", &self.filter)
                    .flex_basis(px(0.))
                    .flex_grow(3.),
            )
            .child(div().w(px(1.)).h(px(30.)).flex_none().bg(palette.line))
            .child(
                field("ORDER BY", &self.order)
                    .flex_basis(px(0.))
                    .flex_grow(2.),
            )
    }

    fn fix_button(&self, cx: &Context<Self>) -> Option<Button> {
        let Load::Failed {
            fix: Some((_, mistake)),
            ..
        } = &self.load
        else {
            return None;
        };
        let column = mistake.column.as_ref()?;

        Some(
            normal(Button::new("fix"))
                .label(format!("Use {}", short(column)))
                .font_family(cx.theme().font_family.clone())
                .on_click(cx.listener(|this, _, window, cx| this.fix(window, cx))),
        )
    }

    fn body(
        &self,
        offline: Option<&Offline>,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mono = cx.theme().mono_font_family.clone();
        if self.grid.read(cx).delegate().has_columns() {
            return GridView(self.grid.clone()).into_any_element();
        }
        if let Some(offline) = offline {
            return offline.page(cx).into_any_element();
        }
        let (message, color) = match &self.load {
            Load::Failed { message, .. } => (Some(message.clone()), palette.error),
            Load::Stopped => (Some("Stopped".into()), palette.muted),
            Load::Restored { .. } => (None, palette.muted),
            Load::Idle | Load::Running { .. } | Load::Ready => {
                return div().into_any_element();
            }
        };

        v_flex()
            .id("failed")
            .size_full()
            .overflow_y_scroll()
            .items_center()
            .justify_center()
            .p(px(20.))
            .gap(px(12.))
            .children(message.map(|message| {
                div()
                    .max_w(px(560.))
                    .font_family(mono)
                    .text_color(color)
                    .child(message)
            }))
            .children(self.fix_button(cx))
            .child(
                normal(Button::new("again"))
                    .icon(Lucide::RefreshCw)
                    .label(if matches!(self.load, Load::Restored { .. }) {
                        "Load rows"
                    } else {
                        "Reload"
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
            )
            .into_any_element()
    }
}

impl Render for TableTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let mono = cx.theme().mono_font_family.clone();
        let offline = self.offline(cx);
        let has_rows = self.grid.read(cx).delegate().has_columns();
        let strip = match &self.load {
            // The strip of the connection says it
            Load::Failed {
                reach: Reach::Unsent | Reach::Sent,
                ..
            } if offline.is_some() => None,
            Load::Failed { message, .. } if self.shown.is_some() => Some(message.clone()),
            _ => None,
        };

        v_flex()
            .size_full()
            .key_context("Table")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &CopyCell, _, cx| {
                copy_marked(&this.grid, &this.exporter, cx);
            }))
            .on_action(cx.listener(|this, _: &NextPage, window, cx| this.turn(true, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousPage, window, cx| {
                this.turn(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ReloadRows, window, cx| this.reload(window, cx)))
            .child(self.toolbar(palette, cx))
            .child(self.fields(palette, window, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(self.body(offline.as_ref(), palette, cx)),
            )
            .children(self.exporter.update(cx, |exporter, cx| exporter.strip(cx)))
            .children(
                offline
                    .filter(|_| has_rows)
                    .map(|offline| offline.strip(cx)),
            )
            .children(strip.map(|message| {
                h_flex()
                    .id("table-error")
                    .role(Role::Status)
                    .test_support()
                    .gap(px(10.))
                    .min_h(px(36.))
                    .max_h(px(120.))
                    .flex_none()
                    .overflow_y_scroll()
                    .px(px(10.))
                    .py(px(8.))
                    .border_t_1()
                    .border_color(palette.line)
                    .bg(palette.panel)
                    .font_family(mono)
                    .text_size(cx.theme().mono_font_size)
                    .text_color(palette.error)
                    .child(div().flex_1().min_w_0().child(message))
                    .children(self.fix_button(cx))
            }))
            .children(self.menu.as_ref().map(CellMenu::layer))
    }
}

fn line_editor(field: Field, window: &mut Window, cx: &mut Context<EditorState>) -> EditorState {
    let mut state = EditorState::new(window, cx)
        .language("sql")
        .line_number(false)
        .folding(false)
        .indent_guides(false)
        .soft_wrap(false)
        .submit_on_enter(true)
        .searchable(false)
        .active_line_only_when_focused(true)
        .scroll_beyond_last_line(Some(0))
        .cursor_surrounding_lines(Some(0));
    state.set_highlighter_factory(highlighter(field), cx);
    state
        .lsp_mut()
        .set_completion_highlighter(Rc::new(|typed, item| {
            let typed = typed.rsplit('.').next().unwrap_or(typed);
            matched(typed.trim_start_matches('\''), &item.label)
        }));

    state
}

// Another row can have taken the place of one without a key
fn is_same(head: &Value, value: &Value) -> bool {
    match (head, value) {
        (Value::CutText { head, .. }, Value::Text(text) | Value::CutText { head: text, .. }) => {
            text.starts_with(head)
        }
        (Value::Bytes { head, .. }, Value::Bytes { head: bytes, .. }) => bytes.starts_with(head),
        _ => false,
    }
}

async fn read(
    reader: SharedReader,
    runtime: Runtime,
    connection: Connection,
    login: Login,
    start: impl FnOnce(&Session) -> Run,
    mut answered: impl FnMut(),
) -> Result<(Vec<Column>, Vec<Row>), DbError> {
    // Nothing is sent yet, so a new session cannot make it run twice
    reader.drop_dead().await;
    let session = reader.session(runtime, connection, login).await?;

    let mut run = start(&session);
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    let given_up = reader.given_up();
    tokio::pin!(given_up);
    loop {
        let event = tokio::select! {
            event = run.next() => event,
            () = &mut given_up => return Err(DbError::lost("the server did not answer in time")),
        };
        let Some(event) = event else {
            break;
        };
        match event {
            Event::Columns(found) => {
                columns = found;
                answered();
            }
            Event::Rows(batch) => rows.extend(batch),
            Event::LimitReached | Event::Messages(_) => {}
            Event::Finished(End::Failed(error)) => {
                if error.connection_lost {
                    reader.forget(&session).await;
                }
                return Err(error);
            }
            Event::Finished(_) => {}
        }
    }

    Ok((columns, rows))
}
