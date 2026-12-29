use std::path::PathBuf;
use std::time::Instant;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::form::{Field, field, h_form};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::TabBar;
use gpui_kit::component::{Disableable as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, InteractiveElement as _,
    IntoElement, ParentElement as _, PathPromptOptions, Render, SharedString, Styled as _, Task,
    Window, div, px,
};
use rever_ui::{Palette, icon_button};
use secrecy::ExposeSecret as _;

use super::query_tab::open;
use super::{CloseForm, Runtime};
use crate::completion::quoted;
use crate::db::{
    Access, CaFile, Cell, DbError, End, Engine, Event, Password, Server, Session, Target, Tls,
};
use crate::project::{Connection, ConnectionKind};

const WIDTH: f32 = 560.;
const LABEL_WIDTH: f32 = 100.;
const MESSAGE_CHARS: usize = 300;
const VERSION_CHARS: usize = 60;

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
    ) -> impl IntoElement {
        h_flex().child(
            TabBar::new(id)
                .segmented()
                .small()
                .children(labels)
                .selected_index(selected)
                .on_click(cx.listener(move |this, index: &usize, _, cx| {
                    choose(this, *index);
                    this.check = Check::None;
                    cx.notify();
                })),
        )
    }

    fn fields(&self, cx: &mut Context<Self>) -> Vec<Field> {
        let palette = *cx.global::<Palette>();
        let engine = place(&ENGINES, &self.engine);
        let kind = place(&KINDS, &self.kind);
        let mut fields = vec![
            field().label("Database").child(self.choice(
                "engine",
                ["PostgreSQL", "MySQL", "SQLite"],
                engine,
                cx,
                |this, index| this.engine = ENGINES[index],
            )),
            field().label("Name").child(Input::new(&self.inputs.name)),
            field().label("Kind").child(self.choice(
                "kind",
                ["Local", "Staging", "Production"],
                kind,
                cx,
                |this, index| {
                    this.kind = KINDS[index];
                    this.access = this.kind.default_access();
                },
            )),
        ];
        if self.engine == Engine::Sqlite {
            fields.push(
                field().label("File").child(
                    h_flex()
                        .gap(px(8.))
                        .child(Input::new(&self.inputs.path))
                        .child(
                            Button::new("choose-file")
                                .outline()
                                .label("Choose…")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.choose_file(window, cx);
                                })),
                        ),
                ),
            );
            fields.push(self.read_only(cx));
            return fields;
        }

        fields.extend([
            field().label("Host").child(
                h_flex()
                    .gap(px(8.))
                    .child(Input::new(&self.inputs.host))
                    .child(
                        div()
                            .w(px(84.))
                            .flex_none()
                            .child(Input::new(&self.inputs.port).aria_label("Port")),
                    ),
            ),
            field()
                .label("Database")
                .child(Input::new(&self.inputs.database)),
            field().label("User").child(Input::new(&self.inputs.user)),
            field().label("Password").child(
                Input::new(&self.inputs.password)
                    .mask_toggle()
                    .suffix(div().text_color(palette.muted).child("Keyring")),
            ),
            field().label("TLS").child(self.choice(
                "tls",
                ["Off", "Not verified", "Verified"],
                self.tls,
                cx,
                |this, index| this.tls = index,
            )),
        ]);
        if self.tls == 2 {
            fields.push(field().label("CA file").child(Input::new(&self.inputs.ca)));
        }
        fields.push(self.read_only(cx));

        fields
    }

    fn read_only(&self, cx: &mut Context<Self>) -> Field {
        let is_server = self.engine != Engine::Sqlite;
        let switch = Switch::new("read-only")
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

        field().label("Read-only").child(
            h_flex()
                .gap(px(8.))
                .child(switch)
                .child(div().flex_1())
                .when(is_server, |row| {
                    row.child(
                        Button::new("copy-role")
                            .ghost()
                            .small()
                            .icon(IconName::Copy)
                            .label("Copy SQL for a read-only role")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let database = this.inputs.database.read(cx).value();
                                let sql = read_only_role(this.engine, database.trim());
                                cx.write_to_clipboard(ClipboardItem::new_string(sql));
                            })),
                    )
                }),
        )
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

        v_flex()
            .key_context("ConnectionForm")
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(FormEvent::Closed)))
            .w(px(WIDTH))
            .max_w_full()
            .bg(palette.panel)
            .text_color(palette.text)
            .border_1()
            .border_color(palette.line)
            .rounded(px(8.))
            .shadow_lg()
            .child(
                h_flex()
                    .h(px(36.))
                    .flex_none()
                    .px(px(12.))
                    .border_b_1()
                    .border_color(palette.line)
                    .child(div().flex_1().child("Connection"))
                    .child(
                        icon_button("close-form", IconName::Close, false, cx)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Closed))),
                    ),
            )
            .child(
                div().p(px(16.)).child(
                    h_form()
                        .label_width(px(LABEL_WIDTH))
                        .children(self.fields(cx)),
                ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .p(px(12.))
                    .gap(px(8.))
                    .border_t_1()
                    .border_color(palette.line)
                    .child(
                        Button::new("test")
                            .outline()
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
                        Button::new("cancel")
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Closed))),
                    )
                    .child(
                        Button::new("save")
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
