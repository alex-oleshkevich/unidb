use std::path::PathBuf;
use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::InputState;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Div, Entity, EventEmitter,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render,
    SharedString, Styled as _, Task, Window, div, px,
};
use rever_ui::{Palette, icon_button};
use secrecy::ExposeSecret as _;

use super::controls::{form_row, normal, segments, small, text_input};
use super::dialogs::{dialog_foot, dialog_frame};
use super::query_tab::{file_title, open};
use super::{CloseForm, Runtime};
use crate::completion::quoted;
use crate::db::{
    Access, CaFile, Cell, DbError, End, Engine, Event, Password, Server, Session, Target, Tls,
};
use crate::project::{Connection, ConnectionKind};

const WIDTH: f32 = 680.;
const MESSAGE_CHARS: usize = 300;
const VERSION_CHARS: usize = 60;

// The mode decides who can read the password, so it shows without opening the page
const TLS_PAGES: [&str; 3] = ["TLS off", "TLS not verified", "TLS"];
const ENGINES: [Engine; 3] = [Engine::Postgres, Engine::MySql, Engine::Sqlite];
const KINDS: [ConnectionKind; 3] = [
    ConnectionKind::Local,
    ConnectionKind::Staging,
    ConnectionKind::Production,
];

pub enum FormEvent {
    Closed,
    Save {
        connection: Box<Connection>,
        password: Option<Password>,
        access: Access,
    },
}

enum Check {
    None,
    Running,
    Passed { version: String, millis: u128 },
    Failed(String),
}

struct Inputs {
    name: Entity<InputState>,
    path: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    database: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    ca: Entity<InputState>,
}

pub struct ConnectionForm {
    root: PathBuf,
    connection_id: String,
    engine: Engine,
    kind: ConnectionKind,
    tls: usize,
    access: Access,
    inputs: Inputs,
    shows_tls: bool,
    check: Check,
    _task: Option<Task<()>>,
}

impl EventEmitter<FormEvent> for ConnectionForm {}

impl ConnectionForm {
    pub fn new(
        root: PathBuf,
        connection: Option<(Connection, Access)>,
        password: Option<Password>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (connection, access) = connection.unwrap_or_else(|| {
            let connection = Connection {
                connection_id: uuid::Uuid::new_v4().to_string(),
                name: String::new(),
                kind: ConnectionKind::Local,
                target: Target::Postgres(Server {
                    host: "localhost".to_string(),
                    port: 5432,
                    user: String::new(),
                    database: None,
                    tls: Tls::Off,
                }),
            };
            (connection, ConnectionKind::Local.default_access())
        });
        let (path, server) = match &connection.target {
            Target::Sqlite(path) => (path.display().to_string(), None),
            Target::Postgres(server) | Target::MySql(server) => {
                (String::new(), Some(server.clone()))
            }
        };
        let tls = server.as_ref().map_or(&Tls::Off, |server| &server.tls);
        let ca = match tls {
            Tls::Verified { ca: Some(ca) } => ca.path.display().to_string(),
            _ => String::new(),
        };
        let mut input = |value: String| {
            cx.new(|cx| InputState::new(window, cx).default_value(SharedString::from(value)))
        };

        let inputs = Inputs {
            name: input(connection.name),
            path: input(path),
            host: input(
                server
                    .as_ref()
                    .map_or("localhost".into(), |server| server.host.clone()),
            ),
            port: input(
                server
                    .as_ref()
                    .map_or(String::new(), |server| server.port.to_string()),
            ),
            database: input(
                server
                    .as_ref()
                    .and_then(|server| server.database.clone())
                    .unwrap_or_default(),
            ),
            user: input(
                server
                    .as_ref()
                    .map_or(String::new(), |server| server.user.clone()),
            ),
            password: input(password.map_or(String::new(), |password| {
                password.expose_secret().to_string()
            })),
            ca: input(ca),
        };
        inputs
            .password
            .update(cx, |input, cx| input.set_masked(true, window, cx));
        inputs.name.update(cx, |input, cx| input.focus(window, cx));

        Self {
            root,
            connection_id: connection.connection_id,
            engine: connection.target.engine(),
            kind: connection.kind,
            tls: match tls {
                Tls::Off => 0,
                Tls::Unverified => 1,
                Tls::Verified { .. } => 2,
            },
            access,
            inputs,
            shows_tls: false,
            check: Check::None,
            _task: None,
        }
    }

    fn connection(&self, cx: &App) -> Result<Connection, &'static str> {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let required = |input, message| {
            Some(text(input))
                .filter(|text| !text.is_empty())
                .ok_or(message)
        };

        let target = if self.engine == Engine::Sqlite {
            Target::Sqlite(
                self.root
                    .join(required(&self.inputs.path, "Choose a file")?),
            )
        } else {
            let ca = Some(text(&self.inputs.ca))
                .filter(|ca| !ca.is_empty())
                .map(|ca| CaFile::new(self.root.join(ca)));
            let port = text(&self.inputs.port);
            let server = Server {
                host: required(&self.inputs.host, "Enter a host")?,
                port: match port.as_str() {
                    "" => default_port(self.engine),
                    port => port
                        .parse()
                        .map_err(|_| "The port is not a number up to 65535")?,
                },
                user: required(&self.inputs.user, "Enter a user")?,
                database: Some(text(&self.inputs.database)).filter(|name| !name.is_empty()),
                tls: match self.tls {
                    0 => Tls::Off,
                    1 => Tls::Unverified,
                    _ => Tls::Verified { ca },
                },
            };
            match self.engine {
                Engine::MySql => Target::MySql(server),
                Engine::Postgres | Engine::Sqlite => Target::Postgres(server),
            }
        };

        Ok(Connection {
            connection_id: self.connection_id.clone(),
            name: required(&self.inputs.name, "Enter a name")?,
            kind: self.kind,
            target,
        })
    }

    fn password(&self, cx: &App) -> Option<Password> {
        let password = self.inputs.password.read(cx).value();
        (!password.is_empty() && self.engine != Engine::Sqlite)
            .then(|| Password::from(password.to_string()))
    }

    fn checked(&mut self, cx: &mut Context<Self>) -> Option<Connection> {
        match self.connection(cx) {
            Ok(connection) => Some(connection),
            Err(message) => {
                self.fail(message.to_string(), cx);
                None
            }
        }
    }

    pub fn fail(&mut self, message: String, cx: &mut Context<Self>) {
        self.check = Check::Failed(message.chars().take(MESSAGE_CHARS).collect());
        cx.notify();
    }

    fn test(&mut self, cx: &mut Context<Self>) {
        let Some(connection) = self.checked(cx) else {
            return;
        };

        self.check = Check::Running;
        let password = self.password(cx);
        let runtime = cx.global::<Runtime>().0.clone();
        let started = Instant::now();
        self._task = Some(cx.spawn(async move |this, cx| {
            let engine = connection.target.engine();
            let opened = open(runtime, connection, password, Access::ReadOnly, None).await;
            let checked = match opened {
                Ok(session) => version(&session, engine).await,
                Err(error) => Err(error),
            };
            this.update(cx, |this, cx| match checked {
                Ok(version) => {
                    this.check = Check::Passed {
                        version,
                        millis: started.elapsed().as_millis(),
                    };
                    cx.notify();
                }
                Err(error) => this.fail(error.message, cx),
            })
            .ok();
        }));
        cx.notify();
    }

    pub fn focus_password(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.inputs
            .password
            .update(cx, |input, cx| input.focus(window, cx));
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if let Some(connection) = self.checked(cx) {
            let password = self.password(cx);
            cx.emit(FormEvent::Save {
                connection: Box::new(connection),
                password,
                access: self.access,
            });
        }
    }

    fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                this.inputs.path.update(cx, |input, cx| {
                    input.set_value(path.display().to_string(), window, cx);
                });
                this.inputs.name.update(cx, |input, cx| {
                    if input.value().is_empty() {
                        input.set_value(file_title(&path), window, cx);
                    }
                });
            })
            .ok();
        }));
    }

    fn choice(
        &self,
        id: &'static str,
        labels: [&'static str; 3],
        selected: usize,
        cx: &mut Context<Self>,
        choose: fn(&mut Self, usize),
    ) -> Div {
        segments(
            id,
            labels,
            selected,
            cx,
            move |this: &mut Self, index, _, cx| {
                choose(this, index);
                this.check = Check::None;
                cx.notify();
            },
        )
    }

    fn tls_fields(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mode = self.choice(
            "tls",
            ["Off", "Not verified", "Verified"],
            self.tls,
            cx,
            |this, index| this.tls = index,
        );
        let mut fields = vec![form_row("TLS", mode, cx).into_any_element()];
        if self.tls == 2 {
            fields.push(form_row("CA file", text_input(&self.inputs.ca), cx).into_any_element());
        }

        fields
    }

    fn fields(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let palette = *cx.global::<Palette>();
        let engine = self.choice(
            "engine",
            ["PostgreSQL", "MySQL", "SQLite"],
            place(&ENGINES, &self.engine),
            cx,
            |this, index| this.engine = ENGINES[index],
        );
        let kind = self.choice(
            "kind",
            ["Local", "Staging", "Production"],
            place(&KINDS, &self.kind),
            cx,
            |this, index| {
                this.kind = KINDS[index];
                this.access = this.kind.default_access();
            },
        );
        let mut fields = vec![
            form_row("Database", engine, cx),
            form_row("Name", text_input(&self.inputs.name), cx),
            form_row("Kind", kind, cx),
        ];

        if self.engine == Engine::Sqlite {
            let file = h_flex()
                .gap(px(8.))
                .child(text_input(&self.inputs.path))
                .child(
                    normal(Button::new("choose-file"))
                        .label("Choose…")
                        .on_click(cx.listener(|this, _, window, cx| this.choose_file(window, cx))),
                );
            fields.push(form_row("File", file, cx));
        } else {
            let host = h_flex()
                .gap(px(8.))
                .child(text_input(&self.inputs.host))
                .child(
                    div()
                        .w(px(84.))
                        .flex_none()
                        .child(text_input(&self.inputs.port).aria_label("Port")),
                );
            let password = text_input(&self.inputs.password)
                .suffix(div().text_color(palette.muted).child("Keyring"));
            fields.extend([
                form_row("Host", host, cx),
                form_row("Database", text_input(&self.inputs.database), cx),
                form_row("User", text_input(&self.inputs.user), cx),
                form_row("Password", password, cx),
            ]);
        }
        fields.push(div().h(px(1.)).w_full().my(px(4.)).bg(palette.line));
        fields.push(self.read_only(cx));

        fields.into_iter().map(Div::into_any_element).collect()
    }

    fn read_only(&self, cx: &mut Context<Self>) -> Div {
        let is_server = self.engine != Engine::Sqlite;
        let switch = Switch::new("read-only")
            .small()
            .checked(self.access == Access::ReadOnly)
            .accessibility_label("Read-only")
            .on_click(cx.listener(|this, is_on: &bool, _, cx| {
                this.access = if *is_on {
                    Access::ReadOnly
                } else {
                    Access::Write
                };
                cx.notify();
            }));
        let copy = is_server.then(|| {
            small(Button::new("copy-role"))
                .ghost()
                .icon(IconName::Copy)
                .label("Copy SQL for a read-only role")
                .on_click(cx.listener(|this, _, _, cx| {
                    let database = this.inputs.database.read(cx).value();
                    let sql = read_only_role(this.engine, database.trim());
                    cx.write_to_clipboard(ClipboardItem::new_string(sql));
                }))
        });
        let control = h_flex()
            .gap(px(8.))
            .child(switch)
            .child(div().flex_1())
            .children(copy);

        form_row("Read-only", control, cx)
    }
}

impl Render for ConnectionForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let (message, color) = match &self.check {
            Check::None => (String::new(), palette.muted),
            Check::Running => ("Connecting…".to_string(), palette.muted),
            Check::Passed { version, millis } => (format!("{version}, {millis} ms"), palette.add),
            Check::Failed(message) => (message.clone(), palette.error),
        };
        let is_running = matches!(self.check, Check::Running);
        let has_tls = self.engine != Engine::Sqlite;
        let shows_tls = self.shows_tls && has_tls;
        let pages = if has_tls {
            vec!["Connection", TLS_PAGES[self.tls]]
        } else {
            vec!["Connection"]
        };

        dialog_frame(WIDTH, cx)
            .key_context("ConnectionForm")
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(FormEvent::Closed)))
            .child(
                h_flex()
                    .h(px(36.))
                    .flex_none()
                    .pl(px(8.))
                    .pr(px(6.))
                    .border_b_1()
                    .border_color(palette.line)
                    .child(segments(
                        "form-page",
                        pages,
                        usize::from(shows_tls),
                        cx,
                        |this: &mut Self, index, _, cx| {
                            this.shows_tls = index == 1;
                            cx.notify();
                        },
                    ))
                    .child(div().flex_1())
                    .child(
                        icon_button("close-form", IconName::Close, false, cx)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Closed))),
                    ),
            )
            .child(
                v_flex()
                    // The longest page, so the dialog keeps its place when the page changes
                    .min_h(px(341.))
                    .px(px(16.))
                    .py(px(14.))
                    .gap(px(10.))
                    .children(if shows_tls {
                        self.tls_fields(cx)
                    } else {
                        self.fields(cx)
                    }),
            )
            .child(
                dialog_foot(palette)
                    .child(
                        normal(Button::new("test"))
                            .label("Test")
                            .disabled(is_running)
                            .on_click(cx.listener(|this, _, _, cx| this.test(cx))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(color)
                            .when(!message.is_empty(), |text| text.child(message)),
                    )
                    .child(
                        normal(Button::new("cancel"))
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Closed))),
                    )
                    .child(
                        normal(Button::new("save"))
                            .primary()
                            .label("Save and connect")
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    ),
            )
    }
}

fn place<T: PartialEq>(all: &[T; 3], value: &T) -> usize {
    all.iter().position(|other| other == value).unwrap_or(0)
}

fn default_port(engine: Engine) -> u16 {
    if engine == Engine::MySql { 3306 } else { 5432 }
}

async fn version(session: &Session, engine: Engine) -> Result<String, DbError> {
    let (name, sql) = match engine {
        Engine::Postgres => ("PostgreSQL", "show server_version"),
        Engine::MySql => ("MySQL", "select version()"),
        Engine::Sqlite => ("SQLite", "select sqlite_version()"),
    };

    let mut run = session.run(sql, 1);
    let mut version = String::new();
    while let Some(event) = run.next().await {
        match event {
            Event::Rows(rows) => {
                if let Some(Cell::Text(text)) = rows.into_iter().flatten().next() {
                    version = text.chars().take(VERSION_CHARS).collect();
                }
            }
            Event::Finished(End::Failed(error)) => return Err(error),
            _ => {}
        }
    }
    // MariaDB answers in the same dialect and names itself in the version
    let name = if version.contains("MariaDB") {
        "MariaDB"
    } else {
        name
    };
    let number = version.split(['-', ' ']).next().unwrap_or_default();

    Ok(format!("{name} {number}"))
}

// The password is left for the user to fill in: a made-up one would end up in the clipboard history
fn read_only_role(engine: Engine, database: &str) -> String {
    let database = quoted(
        if database.is_empty() {
            "mydb"
        } else {
            database
        },
        engine,
    );

    match engine {
        Engine::MySql => format!(
            "create user 'unidb_read'@'%' identified by '...';
grant select, show view on {database}.* to 'unidb_read'@'%';
"
        ),
        Engine::Postgres | Engine::Sqlite => format!(
            "create role unidb_read login password '...';
grant connect on database {database} to unidb_read;
grant pg_read_all_data to unidb_read;
"
        ),
    }
}
