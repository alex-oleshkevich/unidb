use std::rc::Rc;
use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::table::{DataTable, TableState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Task, Window, div, px, relative,
};
use rever_ui::Palette;

use super::grid::Grid;
use super::suggest::{SharedCatalog, SqlCompletion};
use super::{RunStatement, Runtime};
use crate::db::{Access, Control, DbError, End, Engine, Event, Password, Session, Target};
use crate::project::Connection;
use crate::split::statement_at;

const PAGE: usize = 1000;
const EDITOR_HEIGHT: f32 = 230.;

enum RunState {
    Idle,
    Running { since: Instant, stopping: bool },
    AtLimit,
    Finished { end: End, millis: u128 },
}

pub struct QueryTab {
    pub title: SharedString,
    pub connection: Connection,
    pub access: Access,
    password: Option<Password>,
    editor: Entity<EditorState>,
    grid: Entity<TableState<Grid>>,
    session: Option<Rc<Session>>,
    control: Option<Control>,
    state: RunState,
    // Where the statement that ran starts in the text, to place an error
    ran_at: usize,
    _task: Option<Task<()>>,
}

impl QueryTab {
    pub fn new(
        title: impl Into<SharedString>,
        text: &str,
        connection: Connection,
        access: Access,
        password: Option<Password>,
        catalog: SharedCatalog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("sql")
                .default_value(text.to_string());
            state.lsp_mut().completion_provider = Some(Rc::new(SqlCompletion(catalog)));
            state
        });
        let grid = cx.new(|cx| {
            TableState::new(Grid::default(), window, cx)
                .cell_selectable(true)
                .sortable(false)
        });

        Self {
            title: title.into(),
            connection,
            access,
            password,
            editor,
            grid,
            session: None,
            control: None,
            state: RunState::Idle,
            ran_at: 0,
            _task: None,
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.focus(window, cx));
    }

    pub fn position(&self, cx: &gpui_kit::App) -> String {
        let position = self.editor.read(cx).cursor_position();
        format!("Ln {}, Col {}", position.line + 1, position.character + 1)
    }

    pub fn is_running(&self) -> bool {
        matches!(self.state, RunState::Running { .. })
    }

    pub fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_running() {
            return;
        }

        let editor = self.editor.read(cx);
        let text = editor.value();
        let selected = editor.selected_range();
        let engine = self.connection.target.engine();
        let range = if selected.is_empty() {
            statement_at(&text, editor.cursor(), engine)
        } else {
            Some(selected)
        };
        let Some(range) = range else {
            return;
        };
        self.ran_at = range.start;
        self.start(text[range].to_string(), window, cx);
    }

    fn start(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let started = Instant::now();
        self.state = RunState::Running {
            since: started,
            stopping: false,
        };
        self.grid.update(cx, |grid, cx| {
            grid.delegate_mut().set_columns(Vec::new());
            grid.refresh(cx);
        });

        let runtime = cx.global::<Runtime>().0.clone();
        let session = self.session.clone();
        let target = self.connection.target.clone();
        let password = self.password.clone();
        let access = self.access;
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let session = match session {
                Some(session) => session,
                None => match open(runtime, target, password, access).await {
                    Ok(session) => Rc::new(session),
                    Err(error) => {
                        this.update(cx, |this, cx| {
                            this.finished(End::Failed(error), started, cx)
                        })
                        .ok();
                        return;
                    }
                },
            };

            let mut run = session.run(sql, PAGE);
            let stored = this.update(cx, |this, cx| {
                this.session = Some(session);
                this.control = Some(run.control());
                if matches!(this.state, RunState::Running { stopping: true, .. }) {
                    run.control().cancel();
                }
                cx.notify();
            });
            if stored.is_err() {
                return;
            }

            while let Some(event) = run.next().await {
                let shown = this.update(cx, |this, cx| this.receive(event, started, cx));
                if shown.is_err() {
                    return;
                }
            }
        }));
        cx.notify();
    }

    fn receive(&mut self, event: Event, started: Instant, cx: &mut Context<Self>) {
        match event {
            Event::Columns(columns) => self.grid.update(cx, |grid, cx| {
                grid.delegate_mut().set_columns(columns);
                grid.refresh(cx);
            }),
            Event::Rows(rows) => self.grid.update(cx, |grid, cx| {
                grid.delegate_mut().push(rows);
                grid.refresh(cx);
            }),
            Event::LimitReached => self.state = RunState::AtLimit,
            Event::Finished(end) => self.finished(end, started, cx),
        }
        cx.notify();
    }

    fn finished(&mut self, end: End, started: Instant, cx: &mut Context<Self>) {
        if let End::Failed(error) = &end
            && error.connection_lost
        {
            self.session = None;
        }
        self.control = None;
        self.state = RunState::Finished {
            end,
            millis: started.elapsed().as_millis(),
        };
        cx.notify();
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if let RunState::Running { stopping, .. } = &mut self.state {
            *stopping = true;
        }
        if let Some(control) = &self.control {
            control.cancel();
        }
        cx.notify();
    }

    fn more(&mut self, cx: &mut Context<Self>) {
        if let Some(control) = &self.control {
            control.more();
            self.state = RunState::Running {
                since: Instant::now(),
                stopping: false,
            };
            cx.notify();
        }
    }

    fn summary(&self, cx: &gpui_kit::App) -> String {
        let rows = self.grid.read(cx).delegate().len();
        match &self.state {
            RunState::Idle => String::new(),
            RunState::Running { .. } if rows == 0 => String::new(),
            RunState::Running { .. } | RunState::AtLimit => format!("first {}", count(rows)),
            RunState::Finished { end, millis } => match end {
                End::Complete {
                    affected: Some(affected),
                } => format!("{} changed, {millis} ms", count(*affected as usize)),
                End::Complete { affected: None } => format!("{}, {millis} ms", count(rows)),
                End::Stopped => format!("first {}", count(rows)),
                End::Cancelled => format!("Stopped, {}", count(rows)),
                End::Failed(_) => format!("{millis} ms"),
            },
        }
    }

    fn toolbar(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let button = match &self.state {
            RunState::Running { stopping, .. } => Button::new("stop")
                .outline()
                .small()
                .label(if *stopping { "Stopping…" } else { "Stop" })
                .disabled(*stopping)
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
            _ => Button::new("run")
                .primary()
                .small()
                .label("Run")
                .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
        };

        h_flex()
            .h(px(36.))
            .flex_none()
            .px(px(8.))
            .gap(px(8.))
            .border_b_1()
            .border_color(palette.line)
            .child(button)
            .child(
                div()
                    .text_color(palette.muted)
                    .child(self.connection.name.clone()),
            )
            .child(div().flex_1())
            .when(self.access == Access::ReadOnly, |row| {
                row.child(div().text_color(palette.muted).child("Read-only"))
            })
    }

    fn result(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mono = cx.theme().mono_font_family.clone();
        let body = match &self.state {
            RunState::Finished {
                end: End::Failed(error),
                ..
            } => self.error(error, palette, cx).into_any_element(),
            _ if self.grid.read(cx).delegate().has_columns() => DataTable::new(&self.grid)
                .bordered(false)
                .xsmall()
                .into_any_element(),
            _ => div().into_any_element(),
        };
        let strip = match &self.state {
            RunState::AtLimit => Some(
                Button::new("more")
                    .outline()
                    .small()
                    .label(format!("Load {PAGE} more"))
                    .on_click(cx.listener(|this, _, _, cx| this.more(cx)))
                    .into_any_element(),
            ),
            RunState::Finished {
                end: End::Stopped, ..
            } => Some(
                h_flex()
                    .gap(px(8.))
                    .child(div().text_color(palette.muted).child("Closed after 30 s"))
                    .child(
                        Button::new("again")
                            .outline()
                            .small()
                            .label("Run again")
                            .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
                    )
                    .into_any_element(),
            ),
            _ => None,
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                h_flex()
                    .h(px(32.))
                    .flex_none()
                    .px(px(12.))
                    .border_y_1()
                    .border_color(palette.line)
                    .bg(palette.panel)
                    .child("Result")
                    .child(div().flex_1())
                    .child(
                        div()
                            .font_family(mono)
                            .text_color(palette.muted)
                            .child(self.summary(cx)),
                    ),
            )
            .child(div().flex_1().min_h_0().child(body))
            .children(strip.map(|strip| {
                h_flex()
                    .h(px(40.))
                    .flex_none()
                    .px(px(12.))
                    .justify_end()
                    .border_t_1()
                    .border_color(palette.line)
                    .bg(palette.panel)
                    .child(strip)
            }))
    }

    fn error(&self, error: &DbError, palette: Palette, cx: &Context<Self>) -> impl IntoElement {
        let place = error.position.map(|position| {
            let text = self.editor.read(cx).value();
            let offset = text.floor_char_boundary(self.ran_at + position);
            let before = &text[..offset];
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            format!("line {line}, column {column}")
        });
        let code = error
            .code
            .as_ref()
            .map_or_else(String::new, |code| format!("{code}: "));

        v_flex()
            .id("error")
            .size_full()
            .p(px(12.))
            .gap(px(6.))
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(cx.theme().mono_font_size)
            .child(
                div()
                    .text_color(palette.error)
                    .child(format!("{code}{}", error.message)),
            )
            .children(
                [place, error.detail.clone(), error.hint.clone()]
                    .into_iter()
                    .flatten()
                    .map(|line| div().text_color(palette.muted).child(line)),
            )
    }
}

impl Render for QueryTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();

        v_flex()
            .size_full()
            .key_context("Query")
            .on_action(cx.listener(|this, _: &RunStatement, window, cx| this.run(window, cx)))
            .child(self.toolbar(palette, cx))
            .child(
                div()
                    .h(px(EDITOR_HEIGHT))
                    .flex_none()
                    .child(Editor::new(&self.editor).appearance(false).h(relative(1.))),
            )
            .child(self.result(palette, cx))
    }
}

pub async fn open(
    runtime: tokio::runtime::Handle,
    target: Target,
    password: Option<Password>,
    access: Access,
) -> Result<Session, DbError> {
    runtime
        .spawn(Session::open(target, password, access))
        .await
        .unwrap_or_else(|error| {
            Err(DbError {
                message: error.to_string(),
                connection_lost: true,
                ..DbError::default()
            })
        })
}

pub fn engine_label(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => "PG",
        Engine::MySql => "MY",
        Engine::Sqlite => "SQ",
    }
}

fn count(rows: usize) -> String {
    if rows == 1 {
        "1 row".to_string()
    } else {
        format!("{rows} rows")
    }
}
