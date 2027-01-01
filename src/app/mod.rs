mod cell_menu;
mod clipboard;
mod column_order;
mod connection_form;
mod controls;
mod dialogs;
mod draft;
mod exporter;
mod finder;
mod fragment;
mod frame_stats;
mod grid;
mod history_panel;
pub mod keys;
mod offline;
pub mod preferences;
mod project_menu;
mod prompt;
mod query_tab;
mod reader;
mod remote_files;
mod result;
mod saves;
mod settings_window;
mod shell;
mod ssh_question;
mod suggest;
mod tab;
mod table_tab;
mod theme;
mod tree;
pub mod updates;
mod value_panel;
mod window_controls;
mod windows;

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use gpui_kit::{App, Global, px, size};
use rever_ui::Metrics;

use crate::db::{Access, Password, QUIT_TIMEOUT, Target, Tls, shut_down};
use crate::history::{self, History};
use crate::layout::{Layout, LayoutFile};
use crate::local::{AlreadyOpen, Approval, Claim, KnownProject, Local, State};
use crate::project::{Connection, ConnectionKind, FILE as PROJECT_FILE, Project, remote_path};
use crate::secrets::{self, Keyring, Login, SecretError, SystemKeyring};
use crate::settings::{Layer, Setting, Settings};
use crate::ssh::{Destination, SignIn, Ssh, SshTool};
use crate::text::read_zone;
pub use draft::{Draft, Place};
use windows::Windows;
pub use windows::open;

const APP_ID: &str = "me.aresa.unidb";

const METRICS: Metrics = Metrics {
    title_bar: px(34.),
    status_bar: px(30.),
    panel_head: px(32.),
    control: px(28.),
    window_control_width: px(46.),
    window_min: size(px(800.), px(500.)),
    window_initial: size(px(1280.), px(800.)),
};

gpui_kit::actions!(
    unidb,
    [
        RunStatement,
        RunAll,
        RunCurrent,
        MoveColumnUp,
        MoveColumnDown,
        StopStatement,
        NewQuery,
        SaveQuery,
        OpenFinder,
        GoToObject,
        OpenScratchpad,
        NewConnection,
        NewProject,
        OpenFolder,
        CloseWindow,
        CloseForm,
        CloseTab,
        CopyCell,
        MarkUp,
        MarkDown,
        MarkLeft,
        MarkRight,
        MarkAll,
        NextPage,
        PreviousPage,
        ReloadRows,
        OrderColumns,
        OpenRow,
        FilterTree,
        ToggleTree,
        ToggleHistory,
        ToggleValue,
        ShowValue,
        NextPane,
        ToggleTheme,
        OpenSettings,
        Quit
    ]
);

#[derive(Clone)]
pub struct Runtime {
    pub tokio: tokio::runtime::Handle,
    pub keyring: Arc<dyn Keyring>,
    pub ssh: SshTool,
}

impl Global for Runtime {}

pub struct Opened {
    pub name: String,
    pub connections: Vec<Connection>,
    pub queries: Vec<PathBuf>,
    pub password: Option<Password>,
    pub scratchpad: PathBuf,
    pub history: History,
    // None for a database opened by its address
    pub project: Option<OpenedProject>,
    // None when nothing can be kept for the next time
    pub layout: Option<(LayoutFile, Result<Layout>)>,
}

pub struct OpenedProject {
    pub project: Project,
    pub known: KnownProject,
    pub local: Local,
    pub state: State,
}

impl Opened {
    pub fn project(root: PathBuf) -> Result<Self> {
        // A project has one id, whatever link leads to it
        let root = root
            .canonicalize()
            .with_context(|| format!("cannot open {}", root.display()))?;
        let project = Project::open(&root)?;
        let name = root.file_name().map_or_else(
            || "unidb".into(),
            |name| name.to_string_lossy().into_owned(),
        );
        let local = Local::system()?;
        let known = local.opened(&root)?;

        Ok(Self {
            name,
            connections: project.connections().to_vec(),
            queries: project.queries()?,
            password: None,
            scratchpad: local.scratchpad(&known.project_id),
            history: History::new(local.clone(), &known.project_id),
            project: Some(OpenedProject {
                state: local.read()?,
                project,
                known,
                local,
            }),
            layout: None,
        })
    }

    // The tabs are read under the claim: the window that had it may have just written them
    pub fn claim(&mut self) -> Result<Claim> {
        let claim = Claim::new(&self.scratchpad)?;
        if let Some(opened) = &self.project {
            let file = opened.local.layout(&opened.known.project_id);
            let layout = file.read(&self.scratchpad);
            self.layout = Some((file, layout));
        }

        Ok(claim)
    }

    // This folder if it is a project, else the project opened last, else a new one
    pub fn last() -> Result<Self> {
        let here = std::env::current_dir().context("no current folder")?;
        if here.join(PROJECT_FILE).is_file() {
            return Self::project(here);
        }

        let local = Local::system()?;
        let state = local.read()?;
        let settings = Settings {
            user: state.settings,
            project: Layer::default(),
        };
        let last = state
            .projects
            .into_iter()
            .find(|known| known.root.is_dir())
            .filter(|_| settings.text(Setting::AtStart) == "last");
        match last {
            Some(known) => Self::project(known.root),
            None => Self::project(local.empty_project()?),
        }
    }

    pub fn quick(address: &str, ssh: Option<&str>) -> Result<Self> {
        let (mut connection, password) = connection_at(address)?;
        if let Some(host) = ssh {
            if let Target::Sqlite(path) = &mut connection.target {
                let (Target::Sqlite(named), _) = Target::parse(address)? else {
                    bail!("the address names no file");
                };
                *path = remote_path(&named)?;
            }
            connection.ssh = Some(Ssh::new(host, None, None, SignIn::Agent)?);
            // Its localhost is another computer
            connection.kind = ConnectionKind::Production;
        }
        connection.target.hash_certificates();
        let local = Local::system()?;
        let project_id = Local::id_of(&connection);

        Ok(Self {
            name: connection.name.clone(),
            scratchpad: local.scratchpad(&project_id),
            history: History::new(local, project_id),
            connections: vec![connection],
            queries: Vec::new(),
            password,
            project: None,
            layout: None,
        })
    }

    fn settings(&self) -> Settings {
        self.project
            .as_ref()
            .map_or_else(Settings::default, |opened| Settings {
                user: opened.state.settings.clone(),
                project: opened.project.settings(),
            })
    }

    fn root(&self) -> Option<PathBuf> {
        self.project
            .as_ref()
            .map(|opened| opened.project.root().to_path_buf())
    }
}

// Reads no file, so a form can call it while the user types
fn connection_at(address: &str) -> Result<(Connection, Option<Password>)> {
    let (mut target, password) = Target::parse(address)?;
    let paths: Vec<&mut PathBuf> = match &mut target {
        Target::Sqlite(path) => vec![path],
        Target::Postgres(server) | Target::MySql(server) => {
            let ca = match &mut server.tls {
                Tls::Verified { ca: Some(ca) } => Some(&mut ca.path),
                _ => None,
            };
            let client_cert = server.client_cert.iter_mut();
            ca.into_iter()
                .chain(client_cert.flat_map(|client| [&mut client.cert.path, &mut client.key]))
                .collect()
        }
    };
    // The home folder of a server is not known here
    for path in paths.into_iter().filter(|path| !path.starts_with("~")) {
        *path = std::path::absolute(&*path)?;
    }
    let name = match &target {
        Target::Sqlite(path) => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned()),
        Target::Postgres(server) | Target::MySql(server) => {
            Some(server.database.clone().unwrap_or(server.host.clone()))
        }
    }
    .context("the address names no database")?;
    let host = target.server().map_or("", |server| server.host.as_str());
    let kind = ConnectionKind::default_for(host);

    let connection = Connection {
        connection_id: uuid::Uuid::new_v4().to_string(),
        name,
        kind,
        target,
        ssh: None,
    };
    Ok((connection, password))
}

// The password goes to the keyring alone; when that fails, the connection itself is still kept
pub fn save_to_project(
    root: &Path,
    local: &Local,
    keyring: &dyn Keyring,
    connection: &Connection,
    access: Access,
    login: &Login,
    destination: Result<Option<Destination>, SecretError>,
) -> Result<Option<SecretError>> {
    Project::open(root)?.save_connection(connection.clone())?;

    let project_id = local.opened(root)?.project_id;
    let approval = Approval::new(connection, access);
    local.update(|state| state.approve(&project_id, &connection.connection_id, approval))?;

    let stored = destination
        .and_then(|destination| store_login(keyring, connection, login, destination.as_ref()));

    Ok(stored.err())
}

// The account names the kind, and the kind may have changed since the user signed in
fn store_login(
    keyring: &dyn Keyring,
    connection: &Connection,
    login: &Login,
    destination: Option<&Destination>,
) -> Result<(), SecretError> {
    let secret = login.link.as_ref().and_then(|link| link.secret());
    if let (Some(ssh), Some(destination), Some(secret)) = (&connection.ssh, destination, secret) {
        keyring.set(&secrets::ssh_account(ssh, destination), &secret)?;
    }

    let account = connection.keyring_account(destination);
    if connection.target.server().is_none() || login.is_stored_as(&account, destination) {
        return Ok(());
    }

    let password = match (login.given(), login.password(keyring, destination)) {
        // Nothing was given, so nothing is lost
        (None, Err(SecretError::NoService)) => None,
        (_, password) => password?,
    };
    match password {
        Some(password) => keyring.set(&account, &password),
        None => Ok(()),
    }
}

pub fn run(mut opened: Opened) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    let handle = runtime.handle().clone();
    let claim = match opened.claim() {
        Ok(claim) => Some(claim),
        Err(error) if error.is::<AlreadyOpen>() => None,
        Err(error) => return Err(error),
    };
    // A database opened by its address has no project to read them with
    let user = Local::system().and_then(|local| local.read().map(|state| (local, state)));
    read_zone();
    let (unsaved, wait_unsaved) = mpsc::channel();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            let runtime = Runtime {
                tokio: handle,
                keyring: Arc::new(SystemKeyring),
                ssh: SshTool::system(),
            };
            init(runtime, cx);
            let _ = unsaved.send(preferences::queue(cx));
            match user {
                Ok((local, state)) => {
                    preferences::start(local, &state, cx);
                    updates::start(updates::LATEST, cx);
                }
                // What the user has set is not known, so nothing is sent
                Err(error) => {
                    preferences::fail(format!("the settings are not saved: {error:#}"), cx);
                }
            }
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            match claim {
                Some(claim) => windows::open(opened, claim, cx),
                None => windows::say_open(&opened.name, cx),
            }
        });

    // GPUI waits only 200 ms for the last commands, and a busy disk takes longer
    let quit_at = Instant::now();
    let (written, wait_written) = mpsc::channel();
    let (set, wait_set) = mpsc::channel();
    thread::spawn(move || {
        history::finish();
        let _ = written.send(());
    });
    thread::spawn(move || {
        if let Ok(queue) = wait_unsaved.recv() {
            queue.finish();
        }
        let _ = set.send(());
    });
    shut_down(runtime);
    let left = || QUIT_TIMEOUT.saturating_sub(quit_at.elapsed());
    let _ = wait_written.recv_timeout(left());
    if wait_set.recv_timeout(left()).is_err() {
        eprintln!("unidb: the last change of the settings may not be saved");
    }

    Ok(())
}

pub fn init(runtime: Runtime, cx: &mut App) {
    gpui_kit::init(cx);
    rever_ui::init(METRICS, cx);
    preferences::init(cx);
    cx.set_global(runtime);
    keys::start(cx);
    cx.set_global(Windows::default());
    cx.on_window_closed(windows::forget).detach();
    cx.set_prompt_builder(prompt::themed_prompt);
    cx.on_action(|_: &Quit, cx| cx.defer(windows::quit));
    cx.on_action(|_: &ToggleTheme, cx| theme::toggle(cx));
}
