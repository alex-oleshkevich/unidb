mod grid;
mod query_tab;
mod shell;
mod suggest;
mod theme;

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use gpui_kit::{App, AppContext as _, Global, KeyBinding, px, size};
use rever_ui::Metrics;

use crate::db::{Access, Password, Target};
use crate::project::{Connection, ConnectionKind, Project};
use shell::Shell;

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
        StopStatement,
        NewQuery,
        CloseTab,
        ToggleTree,
        ToggleTheme,
        Quit
    ]
);

pub struct Runtime(pub tokio::runtime::Handle);

impl Global for Runtime {}

pub struct Opened {
    pub name: String,
    pub connections: Vec<Connection>,
    pub queries: Vec<PathBuf>,
    pub password: Option<Password>,
}

impl Opened {
    pub fn project(root: PathBuf) -> Result<Self> {
        let project = Project::open(&root)?;
        let name = root.file_name().map_or_else(
            || "unidb".into(),
            |name| name.to_string_lossy().into_owned(),
        );

        Ok(Self {
            name,
            connections: project.connections().to_vec(),
            queries: project.queries()?,
            password: None,
        })
    }

    pub fn quick(address: &str) -> Result<Self> {
        let (mut target, password) = Target::parse(address)?;
        if let Target::Sqlite(path) = &mut target {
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
        let kind = if target.is_local() {
            ConnectionKind::Local
        } else {
            ConnectionKind::Production
        };

        Ok(Self {
            name: name.clone(),
            connections: vec![Connection {
                connection_id: "quick".to_string(),
                name,
                kind,
                target,
            }],
            queries: Vec::new(),
            password,
        })
    }
}

pub fn run(opened: Opened) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    let handle = runtime.handle().clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            rever_ui::init(METRICS, cx);
            cx.set_global(Runtime(handle));
            bind_keys(cx);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.on_action(|_: &ToggleTheme, cx| theme::toggle(cx));
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let options = rever_ui::window_options(APP_ID, &opened.name, cx);
            gpui_kit::open_window(options, cx, move |window, cx| {
                theme::follow(window, cx);
                cx.new(|cx| Shell::new(opened, window, cx))
            })
            .detach();
        });

    Ok(())
}

fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("secondary-enter", RunStatement, Some("Query")),
        // The editor binds the same chord to a new line, so its own context has to win
        KeyBinding::new("secondary-enter", RunStatement, Some("Query > Input")),
        KeyBinding::new("secondary-.", StopStatement, None),
        KeyBinding::new("secondary-t", NewQuery, None),
        KeyBinding::new("secondary-w", CloseTab, None),
        KeyBinding::new("secondary-b", ToggleTree, None),
        KeyBinding::new("secondary-q", Quit, None),
    ]);
}

fn starting_access(connection: &Connection) -> Access {
    connection.kind.default_access()
}
