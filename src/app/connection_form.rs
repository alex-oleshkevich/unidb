use std::path::{Path, PathBuf};
use std::time::Instant;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Div, Entity, EventEmitter, FocusHandle,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render, Role,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Task, Window, div,
    px,
};
use rever_ui::{Palette, icon_button};
use secrecy::ExposeSecret as _;

use super::controls::{form_row, normal, segments, small, text_input};
use super::dialogs::{dialog_foot, dialog_frame, dialog_head};
use super::query_tab::{file_title, open};
use super::{CloseForm, Draft, Runtime, connection_at};
use crate::completion::quoted;
use crate::db::{
    Access, Cell, CertFile, ClientCert, DbError, End, Engine, Event, Password, Server, Session,
    Target, Tls, TlsMode, names_tls,
};
use crate::project::{Connection, ConnectionKind};
use crate::secrets::Login;

const WIDTH: f32 = 680.;
const MESSAGE_CHARS: usize = 300;
const VERSION_CHARS: usize = 60;
// Verified TLS shows the most rows; the dialog hangs from their top edge, so it keeps its place
const MAX_ROWS: usize = 13;
// With an error of two lines
const MAX_HEIGHT: f32 = 590.;

const ENGINES: [Engine; 3] = [Engine::Postgres, Engine::MySql, Engine::Sqlite];
const KINDS: [ConnectionKind; 3] = [
    ConnectionKind::Local,
    ConnectionKind::Staging,
    ConnectionKind::Production,
];

const TLS_MODES: [TlsMode; 3] = [TlsMode::Off, TlsMode::Unverified, TlsMode::Verified];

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
    cert: Entity<InputState>,
    key: Entity<InputState>,
}

impl Inputs {
    fn files(&self) -> [&Entity<InputState>; 3] {
        [&self.ca, &self.cert, &self.key]
    }

    // Everything but the name
    fn of_target(&self) -> [&Entity<InputState>; 9] {
        [
            &self.path,
            &self.host,
            &self.port,
            &self.database,
            &self.user,
            &self.password,
            &self.ca,
            &self.cert,
            &self.key,
        ]
    }
}

pub struct ConnectionForm {
    root: PathBuf,
    connection_id: String,
    engine: Engine,
    draft: Draft,
    // Taken from an address or a file, and replaced by the next one unless the user edits it
    suggested_name: String,
    // CA, certificate and key of the server filled in last
    filled_files: [String; 3],
    inputs: Inputs,
    check: Check,
    scroll: ScrollHandle,
    rows: Vec<FocusHandle>,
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
        let mut input = |placeholder: &'static str| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let inputs = Inputs {
            name: input(""),
            path: input(""),
            host: input(""),
            port: input(""),
            database: input(""),
            user: input(""),
            password: input(""),
            ca: input("System certificates"),
            cert: input("None"),
            key: input("None"),
        };
        inputs
            .password
            .update(cx, |input, cx| input.set_masked(true, window, cx));
        inputs.name.update(cx, |input, cx| input.focus(window, cx));
        cx.subscribe(&inputs.host, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.follow_host(cx);
            }
        })
        .detach();
        for input in inputs.of_target() {
            cx.subscribe(input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.reset_check();
                    cx.notify();
                }
            })
            .detach();
        }

        let rows: Vec<FocusHandle> = (0..MAX_ROWS).map(|_| cx.focus_handle()).collect();
        for (index, row) in rows.iter().enumerate() {
            cx.on_focus_in(row, window, move |this, _, cx| {
                this.scroll.scroll_to_item(index);
                cx.notify();
            })
            .detach();
        }

        let (connection_id, name, kind, access, target) = match connection {
            Some((connection, access)) => (
                connection.connection_id,
                connection.name,
                connection.kind,
                access,
                connection.target,
            ),
            None => (
                uuid::Uuid::new_v4().to_string(),
                String::new(),
                ConnectionKind::Local,
                ConnectionKind::Local.default_access(),
                Target::Postgres(Server {
                    host: "localhost".to_string(),
                    port: 5432,
                    user: String::new(),
                    database: None,
                    tls: Tls::Off,
                    client_cert: None,
                }),
            ),
        };
        let (host, tls) = target.server().map_or(("", TlsMode::Off), |server| {
            (server.host.as_str(), server.tls.mode())
        });
        let mut this = Self {
            root,
            connection_id,
            engine: target.engine(),
            draft: Draft::new(host, tls, kind, access),
            suggested_name: String::new(),
            filled_files: Default::default(),
            inputs,
            check: Check::None,
            scroll: ScrollHandle::new(),
            rows,
            _task: None,
        };
        set(&this.inputs.name, name, window, cx);
        this.fill(&target, window, cx);
        this.fill_files(&target, window, cx);
        this.fill_password(password.as_ref(), window, cx);

        this
    }

    fn fill(&mut self, target: &Target, window: &mut Window, cx: &mut App) {
        self.engine = target.engine();
        let server = match target {
            Target::Sqlite(path) => {
                set(&self.inputs.path, path.display(), window, cx);
                return;
            }
            Target::Postgres(server) | Target::MySql(server) => server,
        };

        set(&self.inputs.host, &server.host, window, cx);
        set(&self.inputs.port, server.port, window, cx);
        set(&self.inputs.user, &server.user, window, cx);
        let database = server.database.as_deref().unwrap_or_default();
        set(&self.inputs.database, database, window, cx);
    }

    fn fill_files(&mut self, target: &Target, window: &mut Window, cx: &mut App) {
        self.filled_files = files_of(target);
        for (input, path) in self.inputs.files().into_iter().zip(&self.filled_files) {
            set(input, path, window, cx);
        }
    }

    fn fill_password(&self, password: Option<&Password>, window: &mut Window, cx: &mut App) {
        let password = password.map_or("", |password| password.expose_secret());
        set(&self.inputs.password, password, window, cx);
    }

    pub fn paste(&mut self, address: &str, window: &mut Window, cx: &mut Context<Self>) {
        let pasted = connection_at(address);
        self.take(address, pasted, window, cx);
    }

    fn take(
        &mut self,
        address: &str,
        pasted: anyhow::Result<(Connection, Option<Password>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (connection, password) = match pasted {
            Ok(pasted) => pasted,
            Err(error) => {
                self.fail(format!("{error:#}"), cx);
                return;
            }
        };

        self.reset_check();
        let target = &connection.target;
        let (host, tls) = target.server().map_or(("", TlsMode::Off), |server| {
            (server.host.as_str(), server.tls.mode())
        });
        let is_saved = self.draft.is_saved(host);
        self.draft.paste(host, names_tls(address).then_some(tls));
        self.fill(target, window, cx);
        self.replace_files(target, is_saved, window, cx);
        // The password typed before belongs to another address
        self.fill_password(password.as_ref(), window, cx);
        self.suggest_name(connection.name, window, cx);
        cx.notify();
    }

    // Certificates of one server say nothing about the next one, unless the user typed them here
    fn replace_files(
        &mut self,
        target: &Target,
        is_saved: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let named = files_of(target);
        for (index, input) in self.inputs.files().into_iter().enumerate() {
            let is_filled = input.read(cx).value() == self.filled_files[index].as_str();
            if !named[index].is_empty() || is_filled && !is_saved {
                set(input, &named[index], window, cx);
                self.filled_files[index] = named[index].clone();
            }
        }
    }

    fn suggest_name(&mut self, name: String, window: &mut Window, cx: &mut App) {
        let current = self.inputs.name.read(cx).value();
        if current.is_empty() || current == self.suggested_name {
            set(&self.inputs.name, &name, window, cx);
            self.suggested_name = name;
        }
    }

    fn choose_engine(&mut self, engine: Engine, window: &mut Window, cx: &mut Context<Self>) {
        let is_default = self.inputs.port.read(cx).value().parse() == Ok(default_port(self.engine));
        self.engine = engine;
        if is_default {
            set(&self.inputs.port, default_port(engine), window, cx);
        }
        self.follow_host(cx);
    }

    // A file has no host and counts as local
    fn host(&self, cx: &App) -> String {
        if self.engine == Engine::Sqlite {
            return String::new();
        }

        self.inputs.host.read(cx).value().trim().to_string()
    }

    fn follow_host(&mut self, cx: &mut Context<Self>) {
        let has_files = self
            .inputs
            .files()
            .iter()
            .any(|input| !input.read(cx).value().is_empty());
        let host = self.host(cx);
        self.draft.follow(&host, has_files);
        cx.notify();
    }

    // A test of the old values must not answer for the new ones
    fn reset_check(&mut self) {
        self.check = Check::None;
        self._task = None;
    }

    // Names the certificate files without reading them: whoever uses the target hashes them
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
            let file = |input| {
                Some(text(input))
                    .filter(|path| !path.is_empty())
                    .map(|path| self.root.join(path))
            };
            let tls = match self.draft.tls {
                TlsMode::Off => Tls::Off,
                TlsMode::Unverified => Tls::Unverified,
                TlsMode::Verified => Tls::Verified {
                    ca: file(&self.inputs.ca).map(CertFile::named),
                },
            };
            let client_cert = match (file(&self.inputs.cert), file(&self.inputs.key)) {
                _ if tls == Tls::Off => None,
                (None, None) => None,
                (Some(cert), Some(key)) => Some(ClientCert {
                    cert: CertFile::named(cert),
                    key,
                }),
                (Some(_), None) => return Err("Choose the key of the client certificate"),
                (None, Some(_)) => return Err("Choose the certificate of the client key"),
            };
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
                tls,
                client_cert,
            };
            match self.engine {
                Engine::MySql => Target::MySql(server),
                Engine::Postgres | Engine::Sqlite => Target::Postgres(server),
            }
        };

        Ok(Connection {
            connection_id: self.connection_id.clone(),
            name: required(&self.inputs.name, "Enter a name")?,
            kind: self.draft.kind,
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
        let Some(mut connection) = self.checked(cx) else {
            return;
        };

        self.check = Check::Running;
        let password = self.password(cx);
        let runtime = cx.global::<Runtime>().clone();
        let started = Instant::now();
        self._task = Some(cx.spawn(async move |this, cx| {
            let engine = connection.target.engine();
            let connection = cx
                .background_spawn(async move {
                    connection.target.hash_certificates();
                    connection
                })
                .await;
            // The account holds the hashes
            let login = Login::of(&connection, password);
            let opened = open(runtime, connection, login, Access::ReadOnly, None).await;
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
                access: self.draft.access,
            });
        }
    }

    fn choose_file(
        &mut self,
        input: Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = chosen.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| match result {
                Ok(paths) => {
                    let Some(path) = paths.into_iter().flatten().next() else {
                        return;
                    };
                    this.reset_check();
                    set(&input, path.display(), window, cx);
                    if input == this.inputs.path {
                        this.suggest_name(file_title(&path).to_string(), window, cx);
                    }
                    cx.notify();
                }
                Err(error) => this.fail(format!("{error:#}"), cx),
            })
            .ok();
        })
        .detach();
    }

    // An address goes into the fields it names, whichever field it is pasted into
    fn input(&self, state: &Entity<InputState>, cx: &mut Context<Self>) -> Input {
        let form = cx.weak_entity();
        let is_password = *state == self.inputs.password;

        text_input(state).on_paste(move |item, window, cx| {
            let text = item.text().unwrap_or_default();
            let address = text.trim();
            if !address.contains("://") {
                return false;
            }
            let pasted = connection_at(address);
            // A password may hold "://" too
            if is_password && pasted.is_err() {
                return false;
            }

            form.update(cx, |form, cx| form.take(address, pasted, window, cx))
                .is_ok()
        })
    }

    fn file_row(
        &self,
        label: &'static str,
        id: &'static str,
        state: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> Div {
        let input = state.clone();
        let control = h_flex()
            .gap(px(8.))
            .child(self.input(state, cx).aria_label(label))
            .child(
                normal(Button::new(id))
                    .label("Choose…")
                    .accessibility_label(format!("Choose {label}"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_file(input.clone(), window, cx);
                    })),
            );

        form_row(label, control, cx)
    }

    fn choice(
        &self,
        id: &'static str,
        labels: [&'static str; 3],
        selected: usize,
        cx: &mut Context<Self>,
        choose: fn(&mut Self, usize, &mut Window, &mut Context<Self>),
    ) -> Div {
        segments(
            id,
            labels,
            selected,
            cx,
            move |this: &mut Self, index, window, cx| {
                choose(this, index, window, cx);
                this.reset_check();
                cx.notify();
            },
        )
    }

    fn fields(&self, cx: &mut Context<Self>) -> Vec<Div> {
        let palette = *cx.global::<Palette>();
        let engine = self.choice(
            "engine",
            ["PostgreSQL", "MySQL", "SQLite"],
            position(&ENGINES, &self.engine),
            cx,
            |this, index, window, cx| this.choose_engine(ENGINES[index], window, cx),
        );
        let kind = self.choice(
            "kind",
            ["Local", "Staging", "Production"],
            position(&KINDS, &self.draft.kind),
            cx,
            |this, index, _, cx| {
                let host = this.host(cx);
                this.draft.choose_kind(&host, KINDS[index]);
            },
        );
        let mut fields = vec![
            form_row("Database", engine, cx),
            form_row(
                "Name",
                self.input(&self.inputs.name, cx).aria_label("Name"),
                cx,
            ),
            form_row("Kind", kind, cx),
        ];

        if self.engine == Engine::Sqlite {
            fields.push(self.file_row("File", "choose-file", &self.inputs.path, cx));
        } else {
            let host = h_flex()
                .gap(px(8.))
                .child(self.input(&self.inputs.host, cx).aria_label("Host"))
                .child(
                    div()
                        .w(px(84.))
                        .flex_none()
                        .child(self.input(&self.inputs.port, cx).aria_label("Port")),
                );
            let password = self
                .input(&self.inputs.password, cx)
                .aria_label("Password")
                .suffix(div().text_color(palette.muted).child("Keyring"));
            let tls = self.choice(
                "tls",
                ["Off", "Not verified", "Verified"],
                position(&TLS_MODES, &self.draft.tls),
                cx,
                |this, index, _, cx| {
                    let host = this.host(cx);
                    this.draft.choose_tls(&host, TLS_MODES[index]);
                },
            );
            fields.extend([
                form_row("Host", host, cx),
                form_row(
                    "Database",
                    self.input(&self.inputs.database, cx).aria_label("Database"),
                    cx,
                ),
                form_row(
                    "User",
                    self.input(&self.inputs.user, cx).aria_label("User"),
                    cx,
                ),
                form_row("Password", password, cx),
                form_row("TLS", tls, cx),
            ]);
            if self.draft.tls == TlsMode::Verified {
                fields.push(self.file_row("CA file", "choose-ca", &self.inputs.ca, cx));
            }
            if self.draft.tls != TlsMode::Off {
                fields.extend([
                    self.file_row("Client cert", "choose-cert", &self.inputs.cert, cx),
                    self.file_row("Client key", "choose-key", &self.inputs.key, cx),
                ]);
            }
        }
        fields.push(div().h(px(1.)).w_full().my(px(4.)).bg(palette.line));
        fields.push(self.read_only(cx));

        fields
    }

    fn read_only(&self, cx: &mut Context<Self>) -> Div {
        let is_server = self.engine != Engine::Sqlite;
        let switch = Switch::new("read-only")
            .small()
            .checked(self.draft.access == Access::ReadOnly)
            .accessibility_label("Read-only")
            .on_click(cx.listener(|this, is_on: &bool, _, cx| {
                let access = if *is_on {
                    Access::ReadOnly
                } else {
                    Access::Write
                };
                let host = this.host(cx);
                this.draft.choose_access(&host, access);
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
        let fields = self.fields(cx);
        let rows = fields
            .into_iter()
            .zip(&self.rows)
            .map(|(field, focus)| field.flex_none().track_focus(focus));

        let dialog = dialog_frame(WIDTH, cx)
            .max_h_full()
            .key_context("ConnectionForm")
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(FormEvent::Closed)))
            .child(
                dialog_head(palette)
                    .child("Connection")
                    .child(div().flex_1())
                    .child(
                        icon_button("close-form", IconName::Close, false, cx)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(FormEvent::Closed))),
                    ),
            )
            .child(
                v_flex()
                    .id("form-fields")
                    .track_scroll(&self.scroll)
                    .overflow_y_scroll()
                    .min_h_0()
                    .px(px(16.))
                    .py(px(14.))
                    .gap(px(10.))
                    .children(rows),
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
                            .id("check")
                            .role(Role::Status)
                            .aria_label(message.clone())
                            .test_support()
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
            );

        h_flex()
            .items_start()
            .max_w_full()
            .h(px(MAX_HEIGHT))
            .max_h_full()
            .child(dialog)
    }
}

fn set(
    input: &Entity<InputState>,
    value: impl std::fmt::Display,
    window: &mut Window,
    cx: &mut App,
) {
    let value = SharedString::from(value.to_string());
    input.update(cx, |input, cx| input.set_value(value, window, cx));
}

fn position<T: PartialEq>(all: &[T; 3], value: &T) -> usize {
    all.iter().position(|other| other == value).unwrap_or(0)
}

fn files_of(target: &Target) -> [String; 3] {
    let Some(server) = target.server() else {
        return Default::default();
    };

    let text = |path: &Path| path.display().to_string();
    let ca = match &server.tls {
        Tls::Verified { ca: Some(ca) } => text(&ca.path),
        _ => String::new(),
    };
    let (cert, key) = server
        .client_cert
        .as_ref()
        .map(|client| (text(&client.cert.path), text(&client.key)))
        .unwrap_or_default();

    [ca, cert, key]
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
