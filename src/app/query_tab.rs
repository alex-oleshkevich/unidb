use std::cell::RefCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::highlighter::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{
    Editor, EditorState, InputEvent, InputState, Position, RopeExt as _,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::resizable::{resizable_panel, v_resizable};
use gpui_kit::component::table::{DataTable, TableEvent, TableState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, App, AppContext as _, ClipboardItem, Context, DismissEvent, Entity, FocusHandle,
    Focusable as _, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Pixels,
    Point, PromptButton, PromptLevel, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, WeakEntity, Window, anchored, deferred, div, px, relative,
};
use rever_ui::{Palette, icon_button, menu_entry, picker};

use super::controls::{menu_item, normal, segments, small, text_input};
use super::grid::{Grid, HEADER_HEIGHT, ROW_HEIGHT, whole};
use super::result::{ResultPane, RunState, Statement};
use super::shell::{Entry, Shell};
use super::suggest::{SharedCatalog, SqlCompletion};
use super::tree::engine_badge;
use super::{CopyCell, RunAll, RunStatement, Runtime, SaveQuery};
use crate::completion::matched;
use crate::db::{Access, DbError, End, Engine, Event, Password, Session};
use crate::project::{Connection, ConnectionKind, replace_file};
use crate::secrets::{Keyring as _, SystemKeyring};
use crate::split::{statement_at, statements};

const PAGE: usize = 1_000;
const ALL_ROWS: usize = 100_000;
const MAX_RESULTS: usize = 50;
const EDITOR_HEIGHT: f32 = 230.;
const EDITOR_MIN: f32 = 60.;
const RESULT_MIN: f32 = 100.;
const AUTOSAVE: Duration = Duration::from_millis(400);
const CLOCK: Duration = Duration::from_millis(100);

pub enum Source {
    Untitled,
    File(PathBuf),
    Scratchpad(PathBuf),
}

struct CellMenu {
    menu: Entity<PopupMenu>,
    position: Point<Pixels>,
    _closed: Subscription,
}

pub struct QueryTab {
    pub title: SharedString,
    pub source: Source,
    pub connection: Connection,
    pub access: Access,
    // What the connection allows outside this tab
    base_access: Access,
    password: Option<Password>,
    catalog: SharedCatalog,
    schema: Rc<RefCell<Option<String>>>,
    shell: WeakEntity<Shell>,
    editor: Entity<EditorState>,
    saved: SharedString,
    is_dirty: bool,
    needs_approval: bool,
    notice: Option<SharedString>,
    results: Vec<ResultPane>,
    shown: usize,
    session: Option<Rc<Session>>,
    caret: Position,
    menu: Option<CellMenu>,
    unlock_open: bool,
    unlock_name: Entity<InputState>,
    allow_focus: FocusHandle,
    _run: Option<Task<()>>,
    _clock: Option<Task<()>>,
    _autosave: Option<Task<()>>,
}

impl QueryTab {
    pub fn new(
        title: impl Into<SharedString>,
        source: Source,
        text: &str,
        entry: &Entry,
        shell: WeakEntity<Shell>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let schema = Rc::<RefCell<Option<String>>>::default();
        let provider = SqlCompletion::new(entry.shared.clone(), schema.clone());
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("sql")
                .indent_guides(false)
                .default_value(text.to_string());
            let lsp = state.lsp_mut();
            lsp.completion_provider = Some(Rc::new(provider));
            lsp.set_completion_highlighter(Rc::new(|typed, item| {
                matched(typed.rsplit('.').next().unwrap_or(typed), &item.label)
            }));
            state
        });
        cx.observe(&editor, |this, editor, cx| {
            let caret = editor.read(cx).cursor_position();
            if caret != this.caret {
                this.caret = caret;
                cx.notify();
            }
        })
        .detach();
        cx.subscribe_in(
            &editor,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.changed(window, cx);
                }
            },
        )
        .detach();
        let unlock_name = cx.new(|cx| InputState::new(window, cx));
        cx.observe(&unlock_name, |_, _, cx| cx.notify()).detach();
        cx.subscribe_in(&unlock_name, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.allow_writes(window, cx);
            }
        })
        .detach();

        Self {
            title: title.into(),
            source,
            connection: entry.connection.clone(),
            access: entry.access,
            base_access: entry.access,
            password: entry.password.clone(),
            catalog: entry.shared.clone(),
            schema,
            shell,
            saved: editor.read(cx).value(),
            editor,
            is_dirty: false,
            needs_approval: entry.is_changed(),
            notice: None,
            results: Vec::new(),
            shown: 0,
            session: None,
            caret: Position::default(),
            menu: None,
            unlock_open: false,
            unlock_name,
            allow_focus: cx.focus_handle(),
            _run: None,
            _clock: None,
            _autosave: None,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.is_dirty && !matches!(self.source, Source::Scratchpad(_))
    }

    fn notify_error(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.notice = Some(message.into());
        cx.notify();
    }

    fn changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, _| {
            if let Some(diagnostics) = editor.diagnostics_mut() {
                diagnostics.clear();
            }
        });
        let is_dirty = self.editor.read(cx).value() != self.saved;
        if is_dirty != self.is_dirty {
            self.is_dirty = is_dirty;
            cx.notify();
        }
        if is_dirty && matches!(self.source, Source::Scratchpad(_)) {
            self._autosave = Some(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(AUTOSAVE).await;
                this.update_in(cx, |this, window, cx| this.save(window, cx))
                    .ok();
            }));
        }
    }

    // False for a tab that has no file yet
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let (path, checks_disk) = match &self.source {
            Source::Untitled => return false,
            Source::File(path) => (path.clone(), true),
            Source::Scratchpad(path) => (path.clone(), false),
        };

        let text = self.editor.read(cx).value();
        let before = self.saved.clone();
        let written = text.clone();
        let work = cx.background_spawn(async move {
            if checks_disk && has_changed(&path, &before) {
                return Ok(false);
            }
            replace_file(&path, &written).map(|()| true)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(false) => this.ask_overwrite(window, cx),
                Ok(true) => {
                    this.is_dirty = this.editor.read(cx).value() != text;
                    this.saved = text;
                    this.notice = None;
                    cx.notify();
                }
                Err(error) => this.notify_error(format!("{error:#}"), cx),
            })
            .ok();
        })
        .detach();

        true
    }

    fn ask_overwrite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Source::File(path) = &self.source else {
            return;
        };

        let path = path.clone();
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("{} changed on disk", self.title),
            None,
            &[
                PromptButton::ok("Overwrite"),
                PromptButton::new("Reload"),
                PromptButton::cancel("Cancel"),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            if !matches!(answer, Ok(0 | 1)) {
                return;
            }

            let disk = cx
                .background_spawn(async move { std::fs::read_to_string(path) })
                .await;
            this.update_in(cx, |this, window, cx| match disk {
                Ok(disk) => {
                    this.saved = disk.clone().into();
                    if answer == Ok(0) {
                        this.save(window, cx);
                    } else {
                        this.editor
                            .update(cx, |editor, cx| editor.set_value(disk, window, cx));
                        this.changed(window, cx);
                    }
                }
                Err(error) => this.notify_error(error.to_string(), cx),
            })
            .ok();
        })
        .detach();
    }

    // Before the tab goes away: a late background write would be lost with the program
    pub fn flush(&mut self, cx: &App) -> anyhow::Result<()> {
        if !self.is_dirty {
            return Ok(());
        }

        let text = self.editor.read(cx).value();
        match &self.source {
            Source::Untitled => return Ok(()),
            Source::File(path) => replace_unchanged(path, &self.saved, &text)?,
            Source::Scratchpad(path) => replace_file(path, &text)?,
        }
        self.saved = text;
        self.is_dirty = false;

        Ok(())
    }

    pub fn saved_as(&mut self, path: PathBuf, text: SharedString, cx: &mut Context<Self>) {
        self.title = file_title(&path);
        self.source = Source::File(path);
        self.is_dirty = self.editor.read(cx).value() != text;
        self.saved = text;
        cx.notify();
    }

    pub fn text(&self, cx: &App) -> SharedString {
        self.editor.read(cx).value()
    }

    pub fn connect_to(&mut self, entry: &Entry, cx: &mut Context<Self>) {
        self.connection = entry.connection.clone();
        self.access = entry.access;
        self.base_access = entry.access;
        self.password = entry.password.clone();
        self.needs_approval = entry.is_changed();
        self.catalog = entry.shared.clone();
        self.schema.replace(None);
        let provider = SqlCompletion::new(self.catalog.clone(), self.schema.clone());
        self.editor.update(cx, |editor, _| {
            editor.lsp_mut().completion_provider = Some(Rc::new(provider));
        });
        self.disconnect(cx);
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.session = None;
        // Dropping the task stops its query, and a connection still opening is never stored
        self._run = None;
        self.results.retain_mut(|pane| {
            pane.control = None;
            let end = match pane.state {
                RunState::Waiting => return false,
                RunState::Running { .. } => End::Cancelled,
                RunState::AtLimit { .. } => End::Stopped,
                RunState::Finished { .. } => return true,
            };
            let millis = elapsed(&pane.state);
            pane.state = RunState::Finished { end, millis };
            true
        });
        self.shown = self.shown.min(self.results.len().saturating_sub(1));
        cx.notify();
    }

    fn choose_schema(&mut self, schema: String, cx: &mut Context<Self>) {
        self.schema.replace(Some(schema));
        self.disconnect(cx);
    }

    fn may_allow(&self, cx: &App) -> bool {
        self.connection.kind != ConnectionKind::Production
            || self.unlock_name.read(cx).value() == self.connection.name
    }

    fn allow_writes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_allow(cx) {
            return;
        }

        self.access = Access::Write;
        self.open_unlock(false, window, cx);
        self.disconnect(cx);
        self.focus(window, cx);
    }

    fn open_unlock(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.unlock_open = open;
        let label = format!("Type {}", self.connection.name);
        self.unlock_name.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.set_placeholder(label, window, cx);
        });
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.focus(window, cx));
    }

    // False when no rows are shown, or when they have the focus already
    pub fn focus_result(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(pane) = self.results.get(self.shown) else {
            return false;
        };
        let has_failed = matches!(
            pane.state,
            RunState::Finished {
                end: End::Failed(_),
                ..
            }
        );
        let focus = pane.grid.focus_handle(cx);
        if has_failed
            || pane.grid.read(cx).delegate().len() == 0
            || focus.contains_focused(window, cx)
        {
            return false;
        }

        pane.grid.update(cx, |grid, cx| {
            if grid.selected_cell().is_none() {
                // The first column numbers the rows
                grid.set_selected_cell(0, 1, cx);
            }
        });
        focus.focus(window, cx);

        true
    }

    pub fn position(&self) -> String {
        format!(
            "Ln {}, Col {}",
            self.caret.line + 1,
            self.caret.character + 1
        )
    }

    pub(super) fn on_grid_event(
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
            TableEvent::MoveColumn(..) => grid.update(cx, |grid, cx| grid.refresh(cx)),
            TableEvent::RightClickedCell(row, column) => {
                self.open_menu(*row, *column, window, cx);
            }
            _ => {}
        }
    }

    // A table that selects cells keeps the right click to itself, so no menu around it opens
    fn open_menu(
        &mut self,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.results.get(self.shown) else {
            return;
        };
        let table = pane.grid.clone();
        table.update(cx, |grid, cx| grid.set_selected_cell(row, column, cx));
        let grid = table.read(cx).delegate();
        let copies = [
            ("Copy", grid.cell(row, column).and_then(whole)),
            ("Copy row as JSON", grid.row_json(row)),
            (
                "Copy column name",
                grid.column_name(column).map(str::to_string),
            ),
        ];

        let menu = PopupMenu::build(window, cx, |menu, _, _| {
            copies.into_iter().fold(menu, |menu, (label, text)| {
                let is_disabled = text.is_none();
                let text = text.unwrap_or_default();
                menu.item(
                    menu_item(label)
                        .disabled(is_disabled)
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                        }),
                )
            })
        });
        let closed = cx.subscribe_in(
            &menu,
            window,
            move |this, _, _: &DismissEvent, window, cx| {
                this.menu = None;
                table.focus_handle(cx).focus(window, cx);
                cx.notify();
            },
        );
        menu.focus_handle(cx).focus(window, cx);
        self.menu = Some(CellMenu {
            menu,
            position: window.mouse_position(),
            _closed: closed,
        });
        cx.notify();
    }

    fn copy_cell(&mut self, cx: &mut Context<Self>) {
        let Some(pane) = self.results.get(self.shown) else {
            return;
        };
        let grid = pane.grid.read(cx);
        let text = grid
            .selected_cell()
            .and_then(|(row, column)| grid.delegate().cell(row, column))
            .and_then(whole);
        if let Some(text) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    pub fn is_running(&self) -> bool {
        self.results
            .iter()
            .any(|pane| matches!(pane.state, RunState::Running { .. } | RunState::Waiting))
    }

    pub fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let text = editor.value();
        let selected = editor.selected_range();
        let engine = self.connection.target.engine();
        let ranges = if selected.is_empty() {
            statement_at(&text, editor.cursor(), engine)
                .into_iter()
                .collect()
        } else {
            statements(&text[selected.clone()], engine)
                .into_iter()
                .map(|range| range.start + selected.start..range.end + selected.start)
                .collect()
        };
        self.start(cut(&text, ranges), window, cx);
    }

    fn run_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pane) = self.results.get(self.shown) {
            self.start(vec![pane.statement.clone()], window, cx);
        }
    }

    pub fn run_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value();
        let ranges = statements(&text, self.connection.target.engine());
        self.start(cut(&text, ranges), window, cx);
    }

    fn start(&mut self, mut queue: Vec<Statement>, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_running() || queue.is_empty() {
            return;
        }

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

        let is_cut = queue.len() > MAX_RESULTS;
        queue.truncate(MAX_RESULTS);
        let count = queue.len();
        self.results = queue
            .iter()
            .map(|statement| ResultPane::new(statement.clone(), window, cx))
            .collect();
        self.shown = 0;
        self.menu = None;
        self.notice = is_cut.then(|| format!("Only the first {count} statements run").into());
        self.editor.update(cx, |editor, cx| {
            if let Some(diagnostics) = editor.diagnostics_mut() {
                diagnostics.clear();
            }
            cx.notify();
        });
        self.begin(0);
        self._clock = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CLOCK).await;
                let is_running = this.update(cx, |this, cx| {
                    cx.notify();
                    this.is_running()
                });
                if !matches!(is_running, Ok(true)) {
                    return;
                }
            }
        }));

        let runtime = cx.global::<Runtime>().0.clone();
        let session = self.session.clone();
        let connection = self.connection.clone();
        let password = self.password.clone();
        let access = self.access;
        let schema = self.schema.borrow().clone();
        self._run = Some(cx.spawn(async move |this, cx| {
            let session = match session {
                Some(session) => session,
                None => match open(runtime, connection, password, access, schema).await {
                    Ok(session) => Rc::new(session),
                    Err(error) => {
                        this.update(cx, |this, cx| {
                            this.finished(0, End::Failed(error), cx);
                            this.results.truncate(1);
                        })
                        .ok();
                        return;
                    }
                },
            };
            let stored = this.update(cx, |this, _| this.session = Some(session.clone()));
            if stored.is_err() {
                return;
            }

            for (index, Statement { sql, .. }) in queue.into_iter().enumerate() {
                let mut run = if index + 1 < count {
                    session.run_closed(sql, PAGE)
                } else {
                    session.run(sql, PAGE)
                };
                let started = this.update(cx, |this, cx| {
                    let was_stopped = matches!(
                        this.results[index].state,
                        RunState::Running { stopping: true, .. }
                    );
                    if !was_stopped {
                        this.begin(index);
                    }
                    this.results[index].control = Some(run.control());
                    if was_stopped {
                        run.cancel();
                    }
                    cx.notify();
                });
                if started.is_err() {
                    return;
                }

                while let Some(event) = run.next().await {
                    let shown = this.update(cx, |this, cx| this.receive(index, event, cx));
                    if shown.is_err() {
                        return;
                    }
                }

                let goes_on = this.update(cx, |this, cx| {
                    let goes_on = matches!(
                        this.results[index].state,
                        RunState::Finished {
                            end: End::Complete { .. } | End::Stopped,
                            ..
                        }
                    );
                    if !goes_on {
                        this.results.truncate(index + 1);
                        cx.notify();
                    }
                    goes_on
                });
                if !matches!(goes_on, Ok(true)) {
                    return;
                }
            }
        }));
        cx.notify();
    }

    fn begin(&mut self, index: usize) {
        self.shown = index;
        self.results[index].state = RunState::Running {
            since: Instant::now(),
            stopping: false,
        };
    }

    fn receive(&mut self, index: usize, event: Event, cx: &mut Context<Self>) {
        let pane = &mut self.results[index];
        match event {
            Event::Columns(columns) => pane.grid.update(cx, |grid, cx| {
                grid.delegate_mut().set_columns(columns);
                grid.refresh(cx);
            }),
            Event::Rows(rows) => pane.grid.update(cx, |grid, cx| {
                if grid.delegate_mut().push(rows) {
                    grid.refresh(cx);
                }
                cx.notify();
            }),
            Event::LimitReached => {
                let has_room = pane.grid.read(cx).delegate().len() < ALL_ROWS;
                match &pane.control {
                    Some(control) if pane.loads_all && has_room => control.more(),
                    _ => {
                        pane.loads_all = false;
                        pane.state = RunState::AtLimit {
                            millis: elapsed(&pane.state),
                        };
                    }
                }
            }
            Event::Finished(end) => self.finished(index, end, cx),
        }
        cx.notify();
    }

    fn finished(&mut self, index: usize, end: End, cx: &mut Context<Self>) {
        let pane = &mut self.results[index];
        pane.control = None;
        pane.grid
            .update(cx, |grid, _| grid.delegate_mut().is_done = true);
        let millis = elapsed(&pane.state);
        if let End::Failed(error) = &end {
            if error.connection_lost {
                self.session = None;
            }
            if let Some(position) = error.position {
                let start = pane.statement.start + position;
                let message = error.message.clone();
                self.editor.update(cx, |editor, cx| {
                    underline(editor, start, message);
                    cx.notify();
                });
            }
        }
        self.results[index].state = RunState::Finished { end, millis };
        cx.notify();
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        for pane in &mut self.results {
            if let RunState::Running { stopping, .. } = &mut pane.state {
                *stopping = true;
            }
            if let Some(control) = &pane.control {
                control.cancel();
            }
        }
        cx.notify();
    }

    fn more(&mut self, loads_all: bool, cx: &mut Context<Self>) {
        if let Some(pane) = self.results.get_mut(self.shown)
            && let Some(control) = &pane.control
        {
            control.more();
            pane.loads_all = loads_all;
            pane.state = RunState::Running {
                since: Instant::now(),
                stopping: false,
            };
            cx.notify();
        }
    }

    fn toolbar(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let is_stopping = self
            .results
            .iter()
            .any(|pane| matches!(pane.state, RunState::Running { stopping: true, .. }));
        let button = if self.is_running() {
            small(Button::new("stop"))
                .icon(Lucide::Square)
                .label(if is_stopping { "Stopping…" } else { "Stop" })
                .disabled(is_stopping)
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
        } else {
            small(Button::new("run"))
                .primary()
                .icon(Lucide::Play)
                .label("Run")
                .on_click(cx.listener(|this, _, window, cx| this.run(window, cx)))
        };
        let more = icon_button("more-actions", IconName::Ellipsis, false, cx)
            .accessibility_label("More")
            .dropdown_menu(|menu, _, _| {
                let menu = menu_entry(menu, "Run all", Box::new(RunAll));
                menu_entry(menu, "Save", Box::new(SaveQuery))
            });

        h_flex()
            .h(px(36.))
            .flex_none()
            .px(px(8.))
            .gap(px(4.))
            .border_b_1()
            .border_color(palette.line)
            .child(button)
            .child(
                h_flex()
                    .pl(px(6.))
                    .child(engine_badge(self.connection.target.engine(), cx))
                    .child(self.connection_menu(cx)),
            )
            .children(self.schema_menu(cx))
            .child(div().flex_1())
            .children(self.write_control(palette, cx))
            .child(more)
    }

    fn connection_menu(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let shell = self.shell.clone();
        let current = self.connection.connection_id.clone();
        let tab_id = cx.entity_id();

        picker("connection", self.connection.name.clone(), cx).dropdown_menu(
            move |mut menu, _, cx| {
                let choices = shell
                    .read_with(cx, |shell, _| shell.connection_names())
                    .unwrap_or_default();
                for (index, (connection_id, name)) in choices.into_iter().enumerate() {
                    let shell = shell.clone();
                    menu = menu.item(menu_item(name).checked(connection_id == current).on_click(
                        move |_, _, cx| {
                            shell
                                .update(cx, |shell, cx| shell.connect_tab(tab_id, index, cx))
                                .ok();
                        },
                    ));
                }
                menu
            },
        )
    }

    fn schema_menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if self.connection.target.engine() == Engine::Sqlite {
            return None;
        }

        let catalog = self.catalog.borrow();
        let (_, catalog) = catalog.as_ref()?;
        let current = self
            .schema
            .borrow()
            .clone()
            .unwrap_or_else(|| catalog.current_schema.clone());
        let label = if current.is_empty() {
            "No database".to_string()
        } else {
            current.clone()
        };
        let names = catalog.schemas();
        let tab = cx.weak_entity();

        Some(
            picker("schema", label, cx).dropdown_menu(move |menu, _, _| {
                names.iter().fold(menu.scrollable(true), |menu, name| {
                    let tab = tab.clone();
                    let schema = name.clone();
                    menu.item(menu_item(name.clone()).checked(*name == current).on_click(
                        move |_, _, cx| {
                            tab.update(cx, |tab, cx| tab.choose_schema(schema.clone(), cx))
                                .ok();
                        },
                    ))
                })
            }),
        )
    }

    fn write_control(
        &self,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if self.base_access == Access::Write {
            return None;
        }
        if self.access == Access::Write {
            return Some(
                small(Button::new("lock"))
                    .icon(Lucide::LockOpen)
                    .label("Writes allowed")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.access = Access::ReadOnly;
                        this.disconnect(cx);
                    }))
                    .into_any_element(),
            );
        }

        let tab = cx.entity();
        let asks_name = self.connection.kind == ConnectionKind::Production;
        let may_allow = self.may_allow(cx);
        let name = self.unlock_name.clone();
        let label = format!("Type {}", self.connection.name);
        let allow_focus = self.allow_focus.clone();
        let focus = if asks_name {
            name.read(cx).focus_handle(cx)
        } else {
            allow_focus.clone()
        };
        let unlock = Popover::new("unlock")
            .anchor(Anchor::TopRight)
            .trigger(
                small(Button::new("read-only"))
                    .ghost()
                    .icon(Lucide::Lock)
                    .label("Read-only"),
            )
            .open(self.unlock_open)
            .on_open_change(cx.listener(|this, open: &bool, window, cx| {
                this.open_unlock(*open, window, cx);
            }))
            .track_focus(&focus)
            .content(move |_, _, _| {
                let allow = tab.clone();
                let cancel = tab.clone();

                v_flex()
                    .w(px(276.))
                    .gap(px(10.))
                    .text_color(palette.text)
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Allow writes in this tab"),
                    )
                    .when(asks_name, |content| {
                        content.child(text_input(&name).aria_label(label.clone()))
                    })
                    .child(
                        h_flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(
                                normal(Button::new("keep"))
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(move |_, window, cx| {
                                        cancel.update(cx, |tab, cx| {
                                            tab.open_unlock(false, window, cx)
                                        });
                                    }),
                            )
                            .child(
                                normal(Button::new("allow"))
                                    .track_focus(&allow_focus)
                                    .primary()
                                    .label("Allow")
                                    .disabled(!may_allow)
                                    .on_click(move |_, window, cx| {
                                        allow.update(cx, |tab, cx| tab.allow_writes(window, cx));
                                    }),
                            ),
                    )
            });

        Some(unlock.into_any_element())
    }

    fn result(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(pane) = self.results.get(self.shown) else {
            return div().size_full().into_any_element();
        };

        let mono = cx.theme().mono_font_family.clone();
        let body = match &pane.state {
            RunState::Finished {
                end: End::Failed(error),
                ..
            } => self.error(pane, error, palette, cx).into_any_element(),
            _ if pane.grid.read(cx).delegate().has_columns() => DataTable::new(&pane.grid)
                .bordered(false)
                .fixed_cols_border(false)
                .header_row_height(px(HEADER_HEIGHT))
                .with_size(px(ROW_HEIGHT))
                .into_any_element(),
            _ => div().into_any_element(),
        };
        let strip = match &pane.state {
            RunState::AtLimit { .. } => Some(
                h_flex()
                    .gap(px(8.))
                    .child(
                        normal(Button::new("more"))
                            .label("Load 1,000 more")
                            .on_click(cx.listener(|this, _, _, cx| this.more(false, cx))),
                    )
                    .child(
                        normal(Button::new("all"))
                            .ghost()
                            .label("Load all")
                            .on_click(cx.listener(|this, _, _, cx| this.more(true, cx))),
                    ),
            ),
            RunState::Finished {
                end: End::Stopped, ..
            } if self.results.len() == 1 => Some(
                h_flex()
                    .flex_1()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .text_color(palette.muted)
                            .child("Closed after 30 s"),
                    )
                    .child(
                        normal(Button::new("again"))
                            .icon(Lucide::Play)
                            .label("Run again")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.run_again(window, cx)),
                            ),
                    ),
            ),
            _ => None,
        };
        let choose = |this: &mut Self, index, cx: &mut Context<Self>| {
            this.shown = index;
            cx.notify();
        };
        let title = if self.results.len() == 1 {
            segments("results", ["Result"], 0, cx, choose).into_any_element()
        } else {
            h_flex()
                .min_w_0()
                .gap(px(8.))
                .child(segments(
                    "results",
                    (1..=self.results.len()).map(|number| number.to_string()),
                    self.shown,
                    cx,
                    choose,
                ))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(mono)
                        .text_size(px(12.))
                        .text_color(palette.muted)
                        .child(pane.label.clone()),
                )
                .into_any_element()
        };

        v_flex()
            .size_full()
            .min_h_0()
            .child(
                h_flex()
                    .h(px(36.))
                    .flex_none()
                    .pl(px(8.))
                    .pr(px(12.))
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(palette.line)
                    .child(div().flex_1().min_w_0().child(title))
                    .child(
                        div()
                            .flex_none()
                            .text_color(palette.muted)
                            .child(pane.summary(cx)),
                    ),
            )
            .child(div().flex_1().min_h_0().child(body))
            .children(strip.map(|strip| {
                h_flex()
                    .h(px(37.))
                    .flex_none()
                    .pl(px(10.))
                    .pr(px(6.))
                    .justify_end()
                    .border_t_1()
                    .border_color(palette.line)
                    .bg(palette.panel)
                    .child(strip)
            }))
            .into_any_element()
    }

    fn error(
        &self,
        pane: &ResultPane,
        error: &DbError,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let place = error.position.map(|position| {
            let text = self.editor.read(cx).text();
            let place = text.offset_to_position((pane.statement.start + position).min(text.len()));
            format!("line {}, column {}", place.line + 1, place.character + 1)
        });
        let code = error
            .code
            .as_ref()
            .map_or_else(String::new, |code| format!("{code}: "));
        let is_refused_write = self.access == Access::ReadOnly && refuses_writes(error);

        v_flex()
            .id("error")
            .size_full()
            .overflow_y_scroll()
            .p(px(20.))
            .gap(px(8.))
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(cx.theme().mono_font_size)
            .child(
                div()
                    .text_color(palette.error)
                    .child(format!("ERROR {code}{}", error.message)),
            )
            .children(
                [place, error.detail.clone(), error.hint.clone()]
                    .into_iter()
                    .flatten()
                    .map(|line| div().text_color(palette.muted).child(line)),
            )
            .when(is_refused_write, |content| {
                content.child(
                    h_flex().font_family(cx.theme().font_family.clone()).child(
                        normal(Button::new("allow-writes"))
                            .icon(Lucide::LockOpen)
                            .label("Allow writes…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_unlock(true, window, cx);
                            })),
                    ),
                )
            })
    }
}

impl Render for QueryTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();

        v_flex()
            .size_full()
            .key_context("Query")
            .on_action(cx.listener(|this, _: &RunStatement, window, cx| this.run(window, cx)))
            .on_action(cx.listener(|this, _: &RunAll, window, cx| this.run_all(window, cx)))
            .on_action(cx.listener(|this, _: &CopyCell, _, cx| this.copy_cell(cx)))
            .child(self.toolbar(palette, cx))
            .children(self.notice.clone().map(|notice| {
                h_flex()
                    .flex_none()
                    .px(px(12.))
                    .py(px(4.))
                    .gap(px(8.))
                    .bg(palette.panel)
                    .border_b_1()
                    .border_color(palette.line)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(palette.error)
                            .child(notice),
                    )
                    .child(
                        icon_button("close-notice", IconName::Close, false, cx).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.notice = None;
                                cx.notify();
                            }),
                        ),
                    )
            }))
            .child(
                div().flex_1().min_h_0().child(
                    v_resizable("query-split")
                        .child(
                            resizable_panel()
                                .size(px(EDITOR_HEIGHT))
                                .size_range(px(EDITOR_MIN)..Pixels::MAX)
                                .child(
                                    Editor::new(&self.editor)
                                        .appearance(false)
                                        .h(relative(1.))
                                        .line_height(px(22.)),
                                ),
                        )
                        .child(
                            resizable_panel()
                                .size_range(px(RESULT_MIN)..Pixels::MAX)
                                .child(self.result(palette, cx)),
                        ),
                ),
            )
            .children(self.menu.as_ref().map(|open| {
                deferred(
                    anchored()
                        .position(open.position)
                        .snap_to_window_with_margin(px(8.))
                        .child(open.menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

pub fn file_title(path: &Path) -> SharedString {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
        .into()
}

fn replace_unchanged(path: &Path, before: &str, text: &str) -> anyhow::Result<()> {
    if has_changed(path, before) {
        anyhow::bail!("{} changed on disk", file_title(path));
    }

    replace_file(path, text)
}

fn has_changed(path: &Path, before: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|now| now != before)
}

fn cut(text: &str, ranges: Vec<Range<usize>>) -> Vec<Statement> {
    ranges
        .into_iter()
        .map(|range| Statement {
            start: range.start,
            sql: text[range].to_string(),
        })
        .collect()
}

fn elapsed(state: &RunState) -> u128 {
    match state {
        RunState::Waiting => 0,
        RunState::Running { since, .. } => since.elapsed().as_millis(),
        RunState::AtLimit { millis } | RunState::Finished { millis, .. } => *millis,
    }
}

fn underline(editor: &mut EditorState, start: usize, message: String) {
    let text = editor.text().clone();
    let start = start.min(text.len());
    let word: usize = text
        .to_string()
        .get(start..)
        .unwrap_or_default()
        .chars()
        .take_while(|next| next.is_alphanumeric() || *next == '_')
        .map(char::len_utf8)
        .sum();
    // A mark on a bracket or an operator still has to be seen
    let end = (start + word.max(1)).min(text.len());
    let range = text.offset_to_position(start)..text.offset_to_position(end);

    if let Some(diagnostics) = editor.diagnostics_mut() {
        diagnostics.reset(&text);
        diagnostics.push(Diagnostic::new(range, message).with_severity(DiagnosticSeverity::Error));
    }
}

fn refuses_writes(error: &DbError) -> bool {
    match error.code.as_deref() {
        // PostgreSQL, MySQL, then SQLite: read-only file and a statement the authorizer refused
        Some("25006" | "1792" | "8" | "23") => true,
        _ => false,
    }
}

pub async fn open(
    runtime: tokio::runtime::Handle,
    connection: Connection,
    password: Option<Password>,
    access: Access,
    schema: Option<String>,
) -> Result<Session, DbError> {
    let is_file = connection.target.engine() == Engine::Sqlite;
    let (password, keyring_error) = match password {
        None if !is_file => {
            let account = connection.keyring_account();
            match runtime
                .spawn_blocking(move || SystemKeyring.get(&account))
                .await
            {
                Ok(Ok(password)) => (password, None),
                Ok(Err(error)) => (None, Some(error.to_string())),
                Err(error) => (None, Some(error.to_string())),
            }
        }
        password => (password, None),
    };

    runtime
        .spawn(Session::open_in(
            connection.target,
            password,
            access,
            schema,
        ))
        .await
        .unwrap_or_else(|error| {
            Err(DbError {
                message: error.to_string(),
                connection_lost: true,
                ..DbError::default()
            })
        })
        .map_err(|error| DbError {
            hint: error.hint.or(keyring_error),
            ..error
        })
}

pub fn engine_label(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => "PG",
        Engine::MySql => "MY",
        Engine::Sqlite => "SQ",
    }
}
