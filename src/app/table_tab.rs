use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{
    Editor, EditorState, Enter, IndentInline, InputEvent, OutdentInline,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu};
use gpui_kit::component::table::{DataTable, TableDelegate as _, TableEvent, TableState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, ClipboardItem, Context, Entity, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, WeakEntity, Window, div, px,
    transparent_black,
};
use rever_ui::{Palette, icon_button};

use super::cell_menu::{CellMenu, column_moved, copies, copy_items, copy_selected, focus_rows};
use super::controls::{menu_item, normal, segments, small};
use super::fragment::highlighter;
use super::grid::{Grid, GridEvent, HEADER_HEIGHT, Header, ROW_HEIGHT, short};
use super::query_tab::{CLOCK, mark};
use super::reader::SharedReader;
use super::result::{duration, grouped};
use super::shell::{Entry, Shell};
use super::suggest::{FieldCompletion, SharedCatalog, accept};
use super::{CopyCell, NextPage, PreviousPage, ReloadRows, Runtime};
use crate::browse::{Field, PAGE_ROWS, Page, PageSql, next_order, sorted};
use crate::catalog::{Catalog, Table};
use crate::completion::matched;
use crate::db::{Access, Column, DbError, End, Event, Password, Row};
use crate::filter::{Mistake, mistake, pasted};
use crate::project::Connection;

const MESSAGE_CHARS: usize = 2_000;
// A page that comes sooner shows no Stop button, which would only flash
const STOP_AFTER: Duration = Duration::from_millis(300);

enum Load {
    Idle,
    Running {
        since: Instant,
        filter: String,
    },
    Ready,
    Failed {
        message: SharedString,
        fix: Option<(Page, Mistake)>,
    },
    Stopped,
}

struct Shown {
    page: Page,
    rows: usize,
    has_next: bool,
    millis: u128,
}

pub struct TableTab {
    pub table: Table,
    pub connection: Connection,
    pub access: Access,
    password: Option<Password>,
    needs_approval: bool,
    catalog: SharedCatalog,
    reader: SharedReader,
    shell: WeakEntity<Shell>,
    grid: Entity<TableState<Grid>>,
    filter: Entity<EditorState>,
    order: Entity<EditorState>,
    focus: FocusHandle,
    load: Load,
    // What an idle tab reads: only text the user has sent before
    first: Page,
    shown: Option<Shown>,
    menu: Option<CellMenu>,
    _load: Option<Task<()>>,
    _clock: Option<Task<()>>,
}

impl TableTab {
    pub fn new(
        table: Table,
        entry: &Entry,
        shell: WeakEntity<Shell>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let grid = cx.new(|cx| {
            TableState::new(Grid::for_table(), window, cx)
                .cell_selectable(true)
                .col_selectable(false)
                .row_header(false)
                .sortable(false)
        });
        cx.subscribe_in(&grid, window, Self::on_table_event)
            .detach();
        cx.subscribe_in(&grid, window, Self::on_grid_event).detach();
        let [filter, order] = [Field::Filter, Field::Order].map(|field| {
            let field = cx.new(|cx| line_editor(field, window, cx));
            cx.subscribe_in(&field, window, |this, _, event, window, cx| match event {
                InputEvent::PressEnter { .. } => this.apply(window, cx),
                InputEvent::Change => this.edited(cx),
                _ => {}
            })
            .detach();
            field
        });

        Self {
            table,
            connection: entry.connection.clone(),
            access: entry.access,
            password: entry.password.clone(),
            needs_approval: entry.is_changed(),
            catalog: entry.shared.clone(),
            reader: entry.reader.clone(),
            shell,
            grid,
            filter,
            order,
            focus: cx.focus_handle(),
            load: Load::Idle,
            first: Page::default(),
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

    pub fn status(&self) -> Vec<String> {
        if let Load::Running { since, .. } = self.load {
            return vec![format!("{:.1} s", since.elapsed().as_secs_f32())];
        }

        let Some(shown) = &self.shown else {
            return Vec::new();
        };
        let first = shown.page.number * PAGE_ROWS;
        let range = if shown.rows == 0 {
            "0 rows".to_string()
        } else {
            format!("{}–{}", grouped(first + 1), grouped(first + shown.rows))
        };

        vec![range, duration(shown.millis)]
    }

    pub fn connect_to(&mut self, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(shown) = self.shown.take() {
            self.first = shown.page;
        }
        // A condition written for one server is not sent to another
        if self.connection.target != entry.connection.target {
            self.first = Page::default();
            for field in [&self.filter, &self.order] {
                field.update(cx, |field, cx| field.set_value("", window, cx));
            }
        }
        self.connection = entry.connection.clone();
        self.access = entry.access;
        self.password = entry.password.clone();
        self.needs_approval = entry.is_changed();
        self.catalog = entry.shared.clone();
        self.reader = entry.reader.clone();
        // Rows of the old address must not stand under the new one
        self._load = None;
        self.load = Load::Idle;
        self.grid.update(cx, |grid, cx| {
            grid.delegate_mut().set_columns(Vec::new());
            grid.refresh(cx);
            cx.notify();
        });
        cx.notify();
    }

    pub fn load_first(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.load, Load::Idle) {
            self.load(self.first.clone(), window, cx);
        }
    }

    pub fn fail_first(&mut self, message: String, cx: &mut Context<Self>) {
        if matches!(self.load, Load::Idle) {
            self.fail(message, cx);
        }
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
            return;
        }

        // Dropping the task drops its run, which cancels the query on the server
        self._load = None;
        self.load = if self.shown.is_some() {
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

    fn suggest(&self, catalog: &Rc<Catalog>, cx: &mut Context<Self>) {
        for field in [Field::Filter, Field::Order] {
            let provider = FieldCompletion {
                field,
                engine: self.connection.target.engine(),
                table: self.table.clone(),
                catalog: catalog.clone(),
                was_deleted: Cell::new(false),
            };
            self.field(field).update(cx, |field, _| {
                field.lsp_mut().completion_provider = Some(Rc::new(provider));
            });
        }
    }

    fn refuse(&mut self, error: DbError, sql: &PageSql, page: Page, cx: &mut Context<Self>) {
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
        self.fail(error.message, cx);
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
        }
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load(self.page(0, cx), window, cx);
    }

    // Shows the same page again; text typed since then waits for Enter
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = match &self.shown {
            Some(shown) if !matches!(self.load, Load::Failed { .. }) => shown.page.clone(),
            _ => self.page(0, cx),
        };
        self.load(page, window, cx);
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

        let current = self.order.read(cx).value();
        let order = next_order(&current, &name, self.connection.target.engine());
        self.set_order(order, window, cx);
    }

    fn set_order(&mut self, order: String, window: &mut Window, cx: &mut Context<Self>) {
        self.order
            .update(cx, |field, cx| field.set_value(order.clone(), window, cx));

        // A condition being typed waits for Enter
        let filter = match (&self.load, &self.shown) {
            (Load::Running { filter, .. }, _) => filter,
            (Load::Idle, _) | (_, None) => &self.first.filter,
            (_, Some(shown)) => &shown.page.filter,
        };
        let page = Page {
            filter: filter.clone(),
            order,
            number: 0,
        };
        self.load(page, window, cx);
    }

    fn load(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.needs_approval {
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

        // Its rows must not replace what this request shows, not even an error
        self._load = None;
        let engine = self.connection.target.engine();
        let catalog = self
            .catalog
            .borrow()
            .as_ref()
            .map(|(_, catalog)| catalog.clone());
        let Some(catalog) = catalog else {
            self.first = page;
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
            self.fail(message, cx);
            return;
        };
        self.table = table;
        self.suggest(&catalog, cx);
        self.clear_marks(cx);
        let sql = match PageSql::new(&self.table, engine, &page) {
            Ok(sql) => sql,
            Err(error) => {
                self.fail(error.to_string(), cx);
                return;
            }
        };

        let since = Instant::now();
        self.load = Load::Running {
            since,
            filter: page.filter.clone(),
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
        let runtime = cx.global::<Runtime>().0.clone();
        let reader = self.reader.clone();
        let connection = self.connection.clone();
        let password = self.password.clone();
        self._load = Some(cx.spawn_in(window, async move |this, cx| {
            let result = read(reader, runtime, connection, password, sql.text.clone()).await;
            this.update_in(cx, |this, window, cx| match result {
                Ok((columns, rows)) => {
                    this.show(page, columns, rows, since.elapsed().as_millis(), window, cx);
                }
                Err(error) => this.refuse(error, &sql, page, cx),
            })
            .ok();
        }));
        cx.notify();
    }

    fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        let message: String = message.chars().take(MESSAGE_CHARS).collect();
        self.load = Load::Failed {
            message: message.into(),
            fix: None,
        };
        cx.notify();
    }

    fn show(
        &mut self,
        page: Page,
        columns: Vec<Column>,
        mut rows: Vec<Row>,
        millis: u128,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let has_next = rows.len() > PAGE_ROWS;
        rows.truncate(PAGE_ROWS);
        let count = rows.len();
        let is_same_page = self.shown.as_ref().is_some_and(|shown| shown.page == page);
        let is_same_order = self
            .shown
            .as_ref()
            .is_some_and(|shown| shown.page.order == page.order);
        let headers = self.headers();
        let sorted = sorted(&page.order, self.connection.target.engine());

        self.grid.update(cx, |grid, cx| {
            let selected = grid.delegate().selected;
            let delegate = grid.delegate_mut();
            delegate.headers = headers;
            delegate.sorted = sorted;
            delegate.first_row = page.number * PAGE_ROWS;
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
        match event {
            TableEvent::ColumnWidthsChanged(widths) => {
                grid.update(cx, |grid, _| grid.delegate_mut().resized(widths));
            }
            TableEvent::SelectCell(row, column) => grid.update(cx, |grid, cx| {
                grid.delegate_mut().selected = Some((*row, *column));
                cx.notify();
            }),
            // The kit can drop a column before the row numbers, which stay first
            TableEvent::MoveColumn(..) => column_moved(grid, cx),
            TableEvent::RightClickedCell(row, column) => {
                self.open_menu(Some(*row), *column, window, cx);
            }
            _ => {}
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
            table.update(cx, |grid, cx| grid.set_selected_cell(row, column, cx));
        }
        let grid = table.read(cx).delegate();
        let Some(name) = grid.column_name(column).map(str::to_string) else {
            return;
        };
        let copies = row.map(|row| copies(grid, row, column));
        let is_pinned = grid.is_pinned(column);
        let engine = self.connection.target.engine();
        let this = cx.weak_entity();

        let menu = PopupMenu::build(window, cx, |menu, _, _| {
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
                menu_item(label).on_click(move |_, window, cx| {
                    this.update(cx, |this, cx| {
                        this.set_order(order.clone(), window, cx);
                    })
                    .ok();
                })
            };
            let ascending = next_order("", &name, engine);
            let descending = next_order(&ascending, &name, engine);
            let menu = match copies {
                Some(copies) => copy_items(menu, copies),
                None => {
                    let name = name.clone();
                    menu.item(menu_item("Copy column name").on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(name.clone()));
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
        self.menu = Some(CellMenu::open(table, menu, window, cx, |this, cx| {
            this.menu = None;
            this.set_menu_open(false, cx);
        }));
    }

    // The tooltip of a header would cover the menu
    fn set_menu_open(&mut self, is_open: bool, cx: &mut Context<Self>) {
        self.grid.update(cx, |grid, cx| {
            grid.delegate_mut().hides_types = is_open;
            cx.notify();
        });
    }

    fn change_columns(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Grid)) {
        self.grid.update(cx, |grid, cx| {
            grid.clear_selection(cx);
            change(grid.delegate_mut());
            grid.refresh(cx);
            cx.notify();
        });
        cx.notify();
    }

    fn toolbar(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let is_slow =
            matches!(self.load, Load::Running { since, .. } if since.elapsed() >= STOP_AFTER);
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
            .child(segments("table-view", ["Data"], 0, cx, |_, _, _| {}))
            .child(div().flex_1())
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
                        if !accept(&state, window, cx) {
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

    fn body(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mono = cx.theme().mono_font_family.clone();
        if self.grid.read(cx).delegate().has_columns() {
            return DataTable::new(&self.grid)
                .bordered(false)
                .fixed_cols_border(false)
                .header_row_height(px(HEADER_HEIGHT))
                .with_size(px(ROW_HEIGHT))
                .into_any_element();
        }
        let (message, color) = match &self.load {
            Load::Failed { message, .. } => (message.clone(), palette.error),
            Load::Stopped => ("Stopped".into(), palette.muted),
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
            .child(
                div()
                    .max_w(px(560.))
                    .font_family(mono)
                    .text_color(color)
                    .child(message),
            )
            .children(self.fix_button(cx))
            .child(
                normal(Button::new("again"))
                    .icon(Lucide::RefreshCw)
                    .label("Reload")
                    .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
            )
            .into_any_element()
    }
}

impl Render for TableTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let mono = cx.theme().mono_font_family.clone();
        let strip = match &self.load {
            Load::Failed { message, .. } if self.shown.is_some() => Some(message.clone()),
            _ => None,
        };

        v_flex()
            .size_full()
            .key_context("Table")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &CopyCell, _, cx| copy_selected(&this.grid, cx)))
            .on_action(cx.listener(|this, _: &NextPage, window, cx| this.turn(true, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousPage, window, cx| {
                this.turn(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ReloadRows, window, cx| this.reload(window, cx)))
            .child(self.toolbar(palette, cx))
            .child(self.fields(palette, window, cx))
            .child(div().flex_1().min_h_0().child(self.body(palette, cx)))
            .children(strip.map(|message| {
                h_flex()
                    .id("table-error")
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

async fn read(
    reader: SharedReader,
    runtime: tokio::runtime::Handle,
    connection: Connection,
    password: Option<Password>,
    sql: String,
) -> Result<(Vec<Column>, Vec<Row>), DbError> {
    let session = reader.session(runtime, connection, password).await?;

    let mut run = session.run_closed(sql, PAGE_ROWS + 1);
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    while let Some(event) = run.next().await {
        match event {
            Event::Columns(found) => columns = found,
            Event::Rows(batch) => rows.extend(batch),
            Event::LimitReached => {}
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
