use std::path::{Path, PathBuf};
use std::time::Instant;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, PathPromptOptions,
    Render, Role, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Task,
    Window, div, px,
};
use rever_ui::{Palette, icon_button};
use secrecy::ExposeSecret as _;

use super::clipboard::copy as copy_text;
use super::controls::{form_row, menu_item, normal, segments, small, text_input};
use super::dialogs::{dialog_foot, dialog_frame, dialog_head, is_enter};
use super::exporter::save_folder;
use super::query_tab::{CLOCK, abandonable, file_title, open, ssh_lost, tunnel};
use super::remote_files::{FilesEvent, RemoteFiles};
use super::{CloseForm, Draft, Place, Runtime, connection_at};
use crate::completion::quoted;
use crate::db::{
    Access, Cell, CertFile, ClientCert, CopyProgress, DbError, End, Engine, Event, Password,
    Server, Session, Target, Tls, TlsMode, copy_remote, names_tls, remote_folder,
};
use crate::project::{Connection, ConnectionKind, remote_path, ssh_key};
use crate::secrets::Login;
use crate::ssh::{Asks, Link, SignIn, Ssh, SshError, Step, Tunnel};
use crate::visible::visible;

const WIDTH: f32 = 680.;
const MESSAGE_CHARS: usize = 300;
// The warning of ssh about a changed host key is long, and its end says what to do
const STEP_CHARS: usize = 2_000;
const VERSION_CHARS: usize = 60;
// Verified TLS shows the most rows; the dialog hangs from their top edge, so it keeps its place
const MAX_ROWS: usize = 13;
// With an error of two lines
const MAX_HEIGHT: f32 = 590.;
const MENU_HEIGHT: f32 = 320.;
const STEPS_HEIGHT: f32 = 200.;

const ENGINES: [Engine; 3] = [Engine::Postgres, Engine::MySql, Engine::Sqlite];
const KINDS: [ConnectionKind; 3] = [
    ConnectionKind::Local,
    ConnectionKind::Staging,
    ConnectionKind::Production,
];

const TLS_MODES: [TlsMode; 3] = [TlsMode::Off, TlsMode::Unverified, TlsMode::Verified];

const SIGN_INS: [SignInKind; 3] = [SignInKind::Agent, SignInKind::Key, SignInKind::Password];
const FROM_CONFIG: &str = "From the SSH config";

#[derive(Clone, Copy, PartialEq, Eq)]
enum SignInKind {
    Agent,
    Key,
    Password,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Connection,
    Ssh,
}

pub enum FormEvent {
    Closed,
    Save {
        connection: Box<Connection>,
        password: Option<Password>,
        ssh_secret: Option<Password>,
        access: Access,
    },
}

enum Check {
    None,
    Running,
    Passed { version: String, millis: u128 },
    Failed(String),
    // Through SSH: the host key, the sign in and the database, up to the one that failed
    Steps(Vec<StepLine>),
    Copying(CopyProgress),
}

struct StepLine {
    is_passed: bool,
    text: String,
}

impl StepLine {
    fn passed(text: String) -> Self {
        Self {
            is_passed: true,
            text,
        }
    }

    fn failed(text: &str) -> Self {
        Self {
            is_passed: false,
            text: text.chars().take(STEP_CHARS).collect(),
        }
    }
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
    ssh_host: Entity<InputState>,
    ssh_user: Entity<InputState>,
    ssh_key: Entity<InputState>,
    ssh_secret: Entity<InputState>,
    ssh_jump: Entity<InputState>,
}

impl Inputs {
    fn files(&self) -> [&Entity<InputState>; 3] {
        [&self.ca, &self.cert, &self.key]
    }

    fn is_focused(&self, window: &Window, cx: &App) -> bool {
        std::iter::once(&self.name)
            .chain(self.of_target())
            .any(|input| input.focus_handle(cx).is_focused(window))
    }

    // Everything but the name
    fn of_target(&self) -> [&Entity<InputState>; 14] {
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
            &self.ssh_host,
            &self.ssh_user,
            &self.ssh_key,
            &self.ssh_secret,
            &self.ssh_jump,
        ]
    }
}

pub struct ConnectionForm {
    root: PathBuf,
    connection_id: String,
    engine: Engine,
    page: Page,
    is_through_ssh: bool,
    sign_in: SignInKind,
    // The names in the SSH config of the user
    ssh_hosts: Vec<SharedString>,
    asks: Asks,
    draft: Draft,
    // Taken from an address or a file, and replaced by the next one unless the user edits it
    suggested_name: String,
    // CA, certificate and key of the server filled in last
    filled_files: [String; 3],
    inputs: Inputs,
    check: Check,
    // The last test has found no python3 on the server
    is_copy_only: bool,
    // The SSH host, user and jump host that the secret in the form is for, and no others get it
    secret_place: [SharedString; 3],
    // The way to the server of a file, kept while the form is open: nobody signs in twice
    file_link: Option<(Ssh, Option<Password>, Link)>,
    files: Option<Entity<RemoteFiles>>,
    _listing: Option<Task<()>>,
    scroll: ScrollHandle,
    rows: Vec<FocusHandle>,
    focus: FocusHandle,
    _task: Option<Task<()>>,
}

impl EventEmitter<FormEvent> for ConnectionForm {}

impl ConnectionForm {
    pub fn new(
        root: PathBuf,
        connection: Option<(Connection, Access)>,
        password: Option<Password>,
        ssh_secret: Option<Password>,
        asks: Asks,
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
            ssh_host: input(""),
            ssh_user: input(FROM_CONFIG),
            ssh_key: input(""),
            ssh_secret: input(""),
            ssh_jump: input(FROM_CONFIG),
        };
        for secret in [&inputs.password, &inputs.ssh_secret] {
            secret.update(cx, |input, cx| input.set_masked(true, window, cx));
        }
        inputs.name.update(cx, |input, cx| input.focus(window, cx));
        for host in [&inputs.host, &inputs.ssh_host] {
            cx.subscribe(host, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.follow_host(cx);
                }
            })
            .detach();
        }
        for input in [&inputs.ssh_host, &inputs.ssh_user, &inputs.ssh_jump] {
            cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.forget_strange_secret(window, cx);
                }
            })
            .detach();
        }
        cx.subscribe(&inputs.ssh_secret, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.secret_place = this.ssh_place(cx);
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

        cx.on_focus_lost(window, Self::restore_focus).detach();

        let tool = cx.global::<Runtime>().ssh.clone();
        let hosts = cx.background_spawn(async move { tool.hosts() });
        cx.spawn(async move |this, cx| {
            let hosts = hosts.await;
            this.update(cx, |this, cx| {
                this.ssh_hosts = hosts.into_iter().map(SharedString::from).collect();
                cx.notify();
            })
            .ok();
        })
        .detach();

        let (connection_id, name, kind, access, target, ssh) = match connection {
            Some((connection, access)) => (
                connection.connection_id,
                connection.name,
                connection.kind,
                access,
                connection.target,
                connection.ssh,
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
                None,
            ),
        };
        let (host, tls) = target.server().map_or(("", TlsMode::Off), |server| {
            (server.host.as_str(), server.tls.mode())
        });
        let ssh_host = ssh.as_ref().map(Ssh::host);
        let place = Place::new(host, ssh_host.as_deref());
        let mut this = Self {
            root,
            connection_id,
            engine: target.engine(),
            page: Page::Connection,
            is_through_ssh: ssh.is_some(),
            sign_in: SignInKind::Agent,
            ssh_hosts: Vec::new(),
            asks,
            draft: Draft::new(place, tls, kind, access),
            suggested_name: String::new(),
            filled_files: Default::default(),
            inputs,
            check: Check::None,
            is_copy_only: false,
            secret_place: Default::default(),
            file_link: None,
            files: None,
            _listing: None,
            scroll: ScrollHandle::new(),
            rows,
            focus: cx.focus_handle(),
            _task: None,
        };
        set(&this.inputs.name, name, window, cx);
        this.fill(&target, window, cx);
        this.fill_files(&target, window, cx);
        this.fill_password(password.as_ref(), window, cx);
        if let Some(ssh) = &ssh {
            this.fill_ssh(ssh, ssh_secret.as_ref(), window, cx);
        }

        this
    }

    // A field can leave the screen with the caret in it, and a running test turns its button off
    fn restore_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let field = match self.page {
            Page::Connection => Some(&self.inputs.name),
            Page::Ssh => self.is_through_ssh.then_some(&self.inputs.ssh_host),
        };
        // After a button, another field would take an Enter that was meant for it and save
        match field.filter(|_| self.inputs.is_focused(window, cx)) {
            Some(field) => field.update(cx, |field, cx| field.focus(window, cx)),
            None => self.focus.focus(window, cx),
        }
        // GPUI draws no frame for focus moved here, and a field takes no text without one
        window.defer(cx, |window, _| window.refresh());
    }

    fn fill_ssh(
        &mut self,
        ssh: &Ssh,
        secret: Option<&Password>,
        window: &mut Window,
        cx: &mut App,
    ) {
        set(&self.inputs.ssh_host, ssh.host(), window, cx);
        let user = ssh.user().unwrap_or_default();
        set(&self.inputs.ssh_user, user, window, cx);
        let jump = ssh.jump().unwrap_or_default();
        set(&self.inputs.ssh_jump, jump, window, cx);
        self.sign_in = match ssh.sign_in() {
            SignIn::Agent => SignInKind::Agent,
            SignIn::Password => SignInKind::Password,
            SignIn::Key(path) => {
                set(&self.inputs.ssh_key, path.display(), window, cx);
                SignInKind::Key
            }
        };
        // Without a field of its own it would be kept unseen
        if self.sign_in != SignInKind::Agent {
            let secret = secret.map_or("", |secret| secret.expose_secret());
            set(&self.inputs.ssh_secret, secret, window, cx);
            self.secret_place = self.ssh_place(cx);
        }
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
        let place = Place::new(host, self.ssh_name(cx).as_deref());
        let is_saved = self.draft.is_saved(place.clone());
        self.page = Page::Connection;
        self.draft.paste(place, names_tls(address).then_some(tls));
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

    // A file has no host, and without SSH it counts as local
    fn place(&self, cx: &App) -> Place {
        let host = if self.engine == Engine::Sqlite {
            SharedString::default()
        } else {
            self.inputs.host.read(cx).value()
        };
        Place::new(host.trim(), self.ssh_name(cx).as_deref())
    }

    fn ssh_name(&self, cx: &App) -> Option<String> {
        let host = self.inputs.ssh_host.read(cx).value();
        self.is_through_ssh.then(|| host.trim().to_string())
    }

    fn follow_host(&mut self, cx: &mut Context<Self>) {
        let has_files = self
            .inputs
            .files()
            .iter()
            .any(|input| !input.read(cx).value().is_empty());
        let place = self.place(cx);
        self.draft.follow(place, has_files);
        cx.notify();
    }

    // A test of the old values must not answer for the new ones
    fn reset_check(&mut self) {
        self.is_copy_only = false;
        // A copy goes on with what it has started with
        if matches!(self.check, Check::Copying(_)) {
            return;
        }
        self.check = Check::None;
        self._task = None;
    }

    // Names the certificate files without reading them: whoever uses the target hashes them
    fn connection(&self, cx: &App) -> Result<Connection, String> {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let required = |input, message| {
            Some(text(input))
                .filter(|text| !text.is_empty())
                .ok_or(message)
        };

        let target = if self.engine == Engine::Sqlite {
            let path = required(&self.inputs.path, "Choose a file")?;
            Target::Sqlite(if self.is_through_ssh {
                remote_path(Path::new(&path)).map_err(|error| error.to_string())?
            } else {
                self.root.join(path)
            })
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
                (Some(_), None) => {
                    return Err("Choose the key of the client certificate".to_string());
                }
                (None, Some(_)) => {
                    return Err("Choose the certificate of the client key".to_string());
                }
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
            ssh: self.is_through_ssh.then(|| self.ssh(cx)).transpose()?,
        })
    }

    fn ssh(&self, cx: &App) -> Result<Ssh, String> {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let required = |input, message| {
            Some(text(input))
                .filter(|text| !text.is_empty())
                .ok_or(message)
        };

        let sign_in = match self.sign_in {
            SignInKind::Agent => SignIn::Agent,
            SignInKind::Password => SignIn::Password,
            SignInKind::Key => {
                let path = required(&self.inputs.ssh_key, "Choose the SSH key")?;
                SignIn::Key(ssh_key(Path::new(&path), &self.root))
            }
        };
        let user = text(&self.inputs.ssh_user);
        let jump = text(&self.inputs.ssh_jump);
        let ssh = Ssh::new(
            &required(&self.inputs.ssh_host, "Enter an SSH host")?,
            Some(user.as_str()).filter(|user| !user.is_empty()),
            Some(jump.as_str()).filter(|jump| !jump.is_empty()),
            sign_in,
        );

        ssh.map_err(|error| error.to_string())
    }

    fn is_remote_file(&self) -> bool {
        self.engine == Engine::Sqlite && self.is_through_ssh
    }

    fn file_link(&mut self, ssh: &Ssh, cx: &App) -> Link {
        let secret = self.ssh_secret(cx);
        fn text(secret: &Option<Password>) -> Option<&str> {
            secret.as_ref().map(|secret| secret.expose_secret())
        }
        if let Some((before, before_secret, link)) = &self.file_link
            && before == ssh
            && text(before_secret) == text(&secret)
        {
            link.retry();
            return link.clone();
        }

        let about = file_title(Path::new(self.inputs.path.read(cx).value().as_ref()));
        let about = if about.is_empty() {
            ssh.host()
        } else {
            about.to_string()
        };
        let link = Link::new(ssh.clone(), about, secret.clone(), Some(self.asks.clone()));
        self.file_link = Some((ssh.clone(), secret, link.clone()));

        link
    }

    fn password(&self, cx: &App) -> Option<Password> {
        let password = self.inputs.password.read(cx).value();
        (!password.is_empty() && self.engine != Engine::Sqlite)
            .then(|| Password::from(password.to_string()))
    }

    fn ssh_place(&self, cx: &App) -> [SharedString; 3] {
        let inputs = &self.inputs;

        [&inputs.ssh_host, &inputs.ssh_user, &inputs.ssh_jump].map(|input| input.read(cx).value())
    }

    fn forget_strange_secret(&mut self, window: &mut Window, cx: &mut App) {
        if self.secret_place != self.ssh_place(cx) {
            self.secret_place = self.ssh_place(cx);
            set(&self.inputs.ssh_secret, "", window, cx);
        }
    }

    fn ssh_secret(&self, cx: &App) -> Option<Password> {
        let secret = self.inputs.ssh_secret.read(cx).value();
        let is_used = self.is_through_ssh
            && self.sign_in != SignInKind::Agent
            && self.secret_place == self.ssh_place(cx);

        (is_used && !secret.is_empty()).then(|| Password::from(secret.to_string()))
    }

    fn checked(&mut self, cx: &mut Context<Self>) -> Option<Connection> {
        match self.connection(cx) {
            Ok(connection) => Some(connection),
            Err(message) => {
                self.fail(message, cx);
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

        self.is_copy_only = false;
        self.check = Check::Running;
        let link = connection
            .ssh
            .as_ref()
            .filter(|_| self.is_remote_file())
            .cloned()
            .map(|ssh| self.file_link(&ssh, cx));
        let password = self.password(cx);
        let ssh_secret = self.ssh_secret(cx);
        let asks = Some(self.asks.clone());
        let runtime = cx.global::<Runtime>().clone();
        self._task = Some(cx.spawn(async move |this, cx| {
            let connection = cx
                .background_spawn(async move {
                    connection.target.hash_certificates();
                    connection
                })
                .await;
            // The account holds the hashes
            let mut login = Login::through(&connection, password, ssh_secret, asks);
            if link.is_some() {
                login.link = link;
            }
            let mut steps = Vec::new();
            if let (Some(ssh), Some(link)) = (&connection.ssh, &login.link) {
                match tunnel(&runtime, link.clone()).await {
                    Ok(tunnel) => steps = passed_steps(ssh, &tunnel),
                    Err(error) => {
                        this.update(cx, |this, cx| {
                            this.check = Check::Steps(failed_steps(ssh, &error));
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                }
            }

            let started = Instant::now();
            let engine = connection.target.engine();
            let opened = open(runtime, connection, login, Access::ReadOnly, None).await;
            let checked = match opened {
                Ok(session) => version(&session, engine).await,
                Err(error) => Err(error),
            };
            let millis = started.elapsed().as_millis();
            this.update(cx, |this, cx| {
                this.check = match checked {
                    Ok(version) if steps.is_empty() => Check::Passed { version, millis },
                    Ok(version) => {
                        steps.push(StepLine::passed(format!("{version}, {millis} ms")));
                        Check::Steps(steps)
                    }
                    Err(error) if steps.is_empty() => return this.fail(error.message, cx),
                    Err(error) => {
                        this.is_copy_only = error.is_copy_only();
                        steps.push(StepLine::failed(&error.message));
                        Check::Steps(steps)
                    }
                };
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ssh = match self.ssh(cx) {
            Ok(ssh) => ssh,
            Err(message) => return self.fail(message, cx),
        };

        self.reset_check();
        let files = cx.new(|cx| RemoteFiles::new(ssh.host(), window, cx));
        cx.subscribe_in(
            &files,
            window,
            move |this, _, event, window, cx| match event {
                FilesEvent::Folder(path) => this.list(&ssh, path.clone(), window, cx),
                FilesEvent::File(path) => {
                    set(&this.inputs.path, path, window, cx);
                    let name = file_title(Path::new(path)).to_string();
                    this.suggest_name(name, window, cx);
                    this.close_files(window, cx);
                }
                FilesEvent::Closed => this.close_files(window, cx),
            },
        )
        .detach();
        self.files = Some(files);

        // Beside the file that is named already
        let path = self.inputs.path.read(cx).value();
        let folder = path.trim().rsplit_once('/');
        let folder = folder.map(|(folder, _)| format!("{folder}/"));
        let folder = folder.filter(|folder| folder.starts_with(['/', '~']));
        if let Ok(ssh) = self.ssh(cx) {
            self.list(&ssh, folder.unwrap_or_default(), window, cx);
        }
        cx.notify();
    }

    fn close_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.files = None;
        self._listing = None;
        self.inputs
            .path
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn list(&mut self, ssh: &Ssh, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let runtime = cx.global::<Runtime>().clone();
        let link = self.file_link(ssh, cx);
        self._listing = Some(cx.spawn_in(window, async move |this, cx| {
            let listed = match tunnel(&runtime, link).await {
                Ok(tunnel) => {
                    let listing = async move { remote_folder(&tunnel, &path).await };
                    abandonable(&runtime, listing).await
                }
                Err(error) => Some(Err(ssh_lost(error))),
            };
            let listed = listed.unwrap_or_else(|| Err(DbError::default()));
            this.update_in(cx, |this, window, cx| {
                if let Some(files) = &this.files {
                    files.update(cx, |files, cx| {
                        files.show(listed.map_err(|error| error.message), window, cx);
                    });
                }
            })
            .ok();
        }));
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let Some(connection) = self.checked(cx) else {
            return;
        };
        let (Some(ssh), Target::Sqlite(path)) = (connection.ssh, connection.target) else {
            return;
        };

        let link = self.file_link(&ssh, cx);
        let runtime = cx.global::<Runtime>().clone();
        let folder = save_folder(cx);
        let name = format!("{} copy", connection.name);
        let before = std::mem::replace(&mut self.check, Check::Copying(CopyProgress::default()));
        cx.notify();
        self._task = Some(cx.spawn(async move |this, cx| {
            let folder = folder.await.unwrap_or_default();
            let file = copy_name(&path);
            let answer = cx.update(|cx| cx.prompt_for_new_path(&folder, Some(&file)));
            let to = match answer.await {
                Ok(Ok(Some(to))) => to,
                Ok(Err(error)) => {
                    this.update(cx, |this, cx| this.fail(format!("{error:#}"), cx))
                        .ok();
                    return;
                }
                Ok(Ok(None)) | Err(_) => {
                    this.update(cx, |this, cx| {
                        // It tells why the file can not be opened
                        this.check = if this.is_copy_only {
                            before
                        } else {
                            Check::None
                        };
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };

            let progress = tokio::sync::watch::Sender::new(CopyProgress::default());
            let seen = progress.subscribe();
            let place = to.clone();
            let copying = async {
                let tunnel = tunnel(&runtime, link).await.map_err(ssh_lost)?;
                let work = async move { copy_remote(&tunnel, &path, &place, &progress).await };
                abandonable(&runtime, work)
                    .await
                    .unwrap_or_else(|| Err(DbError::default()))
            };
            let mut copying = std::pin::pin!(copying);
            let copied = loop {
                let shown = this.update(cx, |this, cx| {
                    this.check = Check::Copying(*seen.borrow());
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
                tokio::select! {
                    copied = &mut copying => break copied,
                    () = cx.background_executor().timer(CLOCK) => {}
                }
            };
            this.update(cx, |this, cx| match copied {
                Ok(()) => cx.emit(FormEvent::Save {
                    connection: Box::new(Connection {
                        connection_id: uuid::Uuid::new_v4().to_string(),
                        name,
                        kind: ConnectionKind::Local,
                        target: Target::Sqlite(to),
                        ssh: None,
                    }),
                    password: None,
                    ssh_secret: None,
                    access: Access::Write,
                }),
                Err(error) => this.fail(error.message, cx),
            })
            .ok();
        }));
    }

    // The buttons answer Enter themselves. A held one saves nothing
    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if is_enter(event) && self.inputs.is_focused(window, cx) {
            window.prevent_default();
            cx.stop_propagation();
            if !event.is_held && self.can_save() {
                self.save(cx);
            }
        }
    }

    fn can_save(&self) -> bool {
        !self.is_copy_only && !matches!(self.check, Check::Copying(_))
    }

    pub fn focus_password(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.inputs
            .password
            .update(cx, |input, cx| input.focus(window, cx));
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if let Some(connection) = self.checked(cx) {
            let password = self.password(cx);
            let ssh_secret = self.ssh_secret(cx);
            cx.emit(FormEvent::Save {
                connection: Box::new(connection),
                password,
                ssh_secret,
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
        let is_password = [&self.inputs.password, &self.inputs.ssh_secret].contains(&state);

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
                        if input == this.inputs.path && this.is_through_ssh {
                            this.browse(window, cx);
                        } else {
                            this.choose_file(input.clone(), window, cx);
                        }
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
                let place = this.place(cx);
                this.draft.choose_kind(place, KINDS[index]);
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
            let place = segments(
                "place",
                ["This computer", "Through SSH"],
                usize::from(self.is_through_ssh),
                cx,
                |this: &mut Self, index, _, cx| this.go_through_ssh(index == 1, cx),
            );
            fields.push(form_row("Where", place, cx));
            if self.is_through_ssh {
                fields.push(form_row("Host", self.ssh_host_input(cx), cx));
            }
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
                    let place = this.place(cx);
                    this.draft.choose_tls(place, TLS_MODES[index]);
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

    fn go_through_ssh(&mut self, is_on: bool, cx: &mut Context<Self>) {
        self.is_through_ssh = is_on;
        self.reset_check();
        self.follow_host(cx);
    }

    fn ssh_fields(&self, cx: &mut Context<Self>) -> Vec<Div> {
        let palette = *cx.global::<Palette>();
        let switch = Switch::new("through-ssh")
            .small()
            .checked(self.is_through_ssh)
            .accessibility_label("Through SSH")
            .on_click(cx.listener(|this, is_on: &bool, _, cx| {
                this.go_through_ssh(*is_on, cx);
            }));
        let mut fields = vec![form_row("Through SSH", h_flex().child(switch), cx)];
        if !self.is_through_ssh {
            return fields;
        }

        let sign_in = self.choice(
            "sign-in",
            ["Agent", "Key", "Password"],
            position(&SIGN_INS, &self.sign_in),
            cx,
            |this, index, window, cx| {
                if this.sign_in != SIGN_INS[index] {
                    this.sign_in = SIGN_INS[index];
                    set(&this.inputs.ssh_secret, "", window, cx);
                }
            },
        );
        fields.extend([
            form_row("Host", self.ssh_host_input(cx), cx),
            form_row(
                "User",
                self.input(&self.inputs.ssh_user, cx).aria_label("SSH user"),
                cx,
            ),
            form_row("Sign in", sign_in, cx),
        ]);
        let secret = match self.sign_in {
            SignInKind::Agent => None,
            SignInKind::Key => {
                fields.push(self.file_row("Key file", "choose-ssh-key", &self.inputs.ssh_key, cx));
                Some("Passphrase")
            }
            SignInKind::Password => Some("Password"),
        };
        if let Some(label) = secret {
            let input = self
                .input(&self.inputs.ssh_secret, cx)
                .aria_label(format!("SSH {}", label.to_lowercase()))
                .suffix(div().text_color(palette.muted).child("Keyring"));
            fields.push(form_row(label, input, cx));
        }
        fields.push(form_row(
            "Jump host",
            self.input(&self.inputs.ssh_jump, cx)
                .aria_label("Jump host"),
            cx,
        ));

        fields
    }

    fn ssh_host_input(&self, cx: &mut Context<Self>) -> Div {
        let input = self.input(&self.inputs.ssh_host, cx).aria_label("SSH host");
        if self.ssh_hosts.is_empty() {
            return h_flex().child(input);
        }

        let hosts = self.ssh_hosts.clone();
        let form = cx.weak_entity();
        let known = normal(Button::new("ssh-hosts"))
            .outline()
            .label("~/.ssh/config")
            .accessibility_label("Hosts of the SSH config")
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let menu = menu.scrollable(true).max_h(px(MENU_HEIGHT));
                hosts.iter().fold(menu, |menu, host| {
                    let form = form.clone();
                    let name = host.clone();
                    menu.item(menu_item(host).on_click(move |_, window, cx| {
                        form.update(cx, |form, cx| {
                            set(&form.inputs.ssh_host, &name, window, cx);
                            form.forget_strange_secret(window, cx);
                            form.reset_check();
                            form.follow_host(cx);
                        })
                        .ok();
                    }))
                })
            });

        h_flex().gap(px(8.)).child(input).child(known)
    }

    // A field draws nothing for a hidden character, and saving approves what is in it
    fn marked(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let inputs = &self.inputs;
        let fields = [
            ("Name", &inputs.name),
            ("File", &inputs.path),
            ("Host", &inputs.host),
            ("Database name", &inputs.database),
            ("User", &inputs.user),
            ("CA", &inputs.ca),
            ("Client cert", &inputs.cert),
            ("Client key", &inputs.key),
            ("SSH host", &inputs.ssh_host),
            ("SSH user", &inputs.ssh_user),
            ("SSH key", &inputs.ssh_key),
            ("SSH jump", &inputs.ssh_jump),
        ];
        let lines: Vec<String> = fields
            .into_iter()
            .filter_map(|(label, input)| {
                let value = input.read(cx).value();
                let value = value.trim();
                let shown = visible(value);
                (shown != value).then(|| format!("{label}: {shown}"))
            })
            .collect();
        if lines.is_empty() {
            return None;
        }
        let palette = *cx.global::<Palette>();

        Some(
            v_flex()
                .id("marked")
                .role(Role::Status)
                .aria_label(lines.join("\n"))
                .test_support()
                .flex_none()
                .px(px(16.))
                .py(px(10.))
                .gap(px(4.))
                .border_t_1()
                .border_color(palette.line)
                .font_family(cx.theme().mono_font_family.clone())
                .text_size(cx.theme().mono_font_size)
                .children(lines.into_iter().map(|line| div().child(line))),
        )
    }

    fn steps(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        let Check::Steps(steps) = &self.check else {
            return None;
        };

        let palette = *cx.global::<Palette>();
        let lines = steps.iter().map(|step| {
            let (icon, color) = if step.is_passed {
                (IconName::Check, palette.add)
            } else {
                (IconName::Close, palette.error)
            };
            h_flex()
                .items_start()
                .gap(px(8.))
                .child(
                    div()
                        .flex_none()
                        .pt(px(3.))
                        .text_color(color)
                        .child(Icon::new(icon).size(px(14.))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(!step.is_passed, |line| line.text_color(color))
                        .child(step.text.clone()),
                )
        });
        let said: Vec<String> = steps
            .iter()
            .map(|step| {
                let result = if step.is_passed { "passed" } else { "failed" };
                format!("{result}: {}", step.text)
            })
            .collect();

        Some(
            v_flex()
                .id("steps")
                .role(Role::Status)
                .aria_label(said.join("\n"))
                .test_support()
                .flex_none()
                .max_h(px(STEPS_HEIGHT))
                .overflow_y_scroll()
                .px(px(16.))
                .py(px(10.))
                .gap(px(4.))
                .border_t_1()
                .border_color(palette.line)
                .font_family(cx.theme().mono_font_family.clone())
                .text_size(cx.theme().mono_font_size)
                .children(lines),
        )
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
                let place = this.place(cx);
                this.draft.choose_access(place, access);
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
                    copy_text(sql, cx);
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
        if let Some(files) = &self.files {
            return files.clone().into_any_element();
        }

        let palette = *cx.global::<Palette>();
        let (message, color) = match &self.check {
            Check::None | Check::Steps(_) => (String::new(), palette.muted),
            Check::Running => ("Connecting…".to_string(), palette.muted),
            Check::Passed { version, millis } => (format!("{version}, {millis} ms"), palette.add),
            Check::Failed(message) => (message.clone(), palette.error),
            Check::Copying(progress) => (copied(*progress), palette.muted),
        };
        let is_running = matches!(self.check, Check::Copying(_) | Check::Running);
        let fields = if self.page == Page::Ssh {
            self.ssh_fields(cx)
        } else {
            self.fields(cx)
        };
        let head = segments(
            "page",
            ["Connection", "SSH"],
            usize::from(self.page == Page::Ssh),
            cx,
            |this: &mut Self, index, _, cx| {
                this.page = [Page::Connection, Page::Ssh][index];
                cx.notify();
            },
        );
        let copy = self.is_remote_file().then(|| {
            normal(Button::new("copy-file"))
                .ghost()
                .icon(Lucide::Download)
                .label("Download a copy")
                .disabled(is_running)
                .on_click(cx.listener(|this, _, _, cx| this.copy(cx)))
        });
        let rows = fields
            .into_iter()
            .zip(&self.rows)
            .map(|(field, focus)| field.flex_none().track_focus(focus));

        let dialog = dialog_frame(WIDTH, cx)
            .max_h_full()
            .key_context("ConnectionForm Guarded")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(FormEvent::Closed)))
            .child(
                dialog_head(palette)
                    .child(head)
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
            .children(self.marked(cx))
            .children(self.steps(cx))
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
                    .children(copy)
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
                            .disabled(!self.can_save())
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    ),
            );

        h_flex()
            .items_start()
            .max_w_full()
            .h(px(MAX_HEIGHT))
            .max_h_full()
            .child(dialog)
            .into_any_element()
    }
}

fn copied(progress: CopyProgress) -> String {
    let megabytes = |bytes: u64| format!("{:.1} MB", bytes as f64 / 1_000_000.);
    match progress {
        CopyProgress { done: 0, .. } => "Copying…".to_string(),
        CopyProgress {
            done,
            total: Some(total),
        } => format!("{} of {}", megabytes(done), megabytes(total)),
        CopyProgress { done, .. } => megabytes(done),
    }
}

fn copy_name(path: &Path) -> String {
    let part = |part: Option<&std::ffi::OsStr>| part.map(|it| it.to_string_lossy().into_owned());
    let stem = part(path.file_stem()).unwrap_or_default();
    let end = part(path.extension()).map_or_else(String::new, |end| format!(".{end}"));

    format!("{stem} copy{end}")
}

fn passed_steps(ssh: &Ssh, tunnel: &Tunnel) -> Vec<StepLine> {
    let host = ssh.host();
    let key = tunnel.host_key().map(|key| format!("{key} "));
    let user = &tunnel.destination().user;
    let millis = tunnel.signed_in_after().as_millis();

    vec![
        StepLine::passed(format!("{host}, {}key known", key.unwrap_or_default())),
        StepLine::passed(format!("signed in as {user}, {millis} ms")),
    ]
}

fn failed_steps(ssh: &Ssh, error: &SshError) -> Vec<StepLine> {
    let mut steps = Vec::new();
    if error.step != Step::HostKey {
        steps.push(StepLine::passed(format!("{}, key known", ssh.host())));
    }
    steps.push(StepLine::failed(&error.text));

    steps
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
