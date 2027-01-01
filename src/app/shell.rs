use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::FutureExt as _;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::TextSelection;
use gpui_kit::base::actions::Confirm;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Copy, Cut, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tree::{TreeEvent, TreeState, tree as kit_tree};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyView, App, AppContext as _, Context, Entity, EntityId, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, PathPromptOptions,
    PromptButton, PromptLevel, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, WeakEntity, Window, canvas, div, px,
};
use rever_ui::{
    Palette, Panel, Panels, PanelsChanged, Side, WorkbenchState, empty_state, icon_button,
    panel_head, picker, status_bar, text_button, title_bar, workbench,
};
use tokio::sync::{mpsc, oneshot};

use super::clipboard::{Claim, copy as copy_text};
use super::column_order::ColumnOrder;
use super::connection_form::{ConnectionForm, FormEvent};
use super::controls::{SMALL_TEXT, heading, menu_item, normal, small, text_input};
use super::dialogs::{Changed, DialogEvent, SaveAs, SignIn, ValueDialog};
use super::exporter::Exporter;
use super::finder::{Finder, FinderEvent, Found, Pick};
use super::frame_stats::FrameStats;
use super::history_panel::{HistoryEvent, HistoryPanel, clock, one_line};
use super::offline::Offline;
use super::preferences::Preferences;
use super::project_menu::{ProjectMenu, ProjectPicked, ProjectRow, project_popover};
use super::query_tab::{QueryTab, Source, file_title};
use super::reader::{Heard, SharedReader};
use super::saves::{Save, Saves, Waiter};
use super::settings_window::{self, OpenProject};
use super::ssh_question::SshQuestion;
use super::suggest::SharedCatalog;
use super::tab::{OpenTab, table_icon};
use super::table_tab::TableTab;
use super::tree::{self, Node, TreeRows, connection_row, group_row, schema_row};
use super::updates::Updates;
use super::value_panel::ValuePanel;
use super::window_controls::window_controls;
use super::{
    CloseTab, CloseWindow, FilterTree, GoToObject, NewConnection, NewProject, NewQuery, NextPane,
    OpenFinder, OpenFolder, OpenRow, OpenScratchpad, OpenSettings, Opened, OrderColumns, Quit,
    RunAll, RunStatement, Runtime, SaveQuery, ShowValue, StopStatement, ToggleHistory, ToggleTheme,
    ToggleTree, ToggleValue, save_to_project, windows,
};
use crate::browse::Page;
use crate::catalog::{Catalog, Table};
use crate::completion::quoted;
use crate::db::{Access, DbError, Engine, Password, Target};
use crate::files;
use crate::layout::{Layout, LayoutFile, LeftPanel, SavedPanel, SavedTab};
use crate::local::{Approval, KnownProject, Local, State};
use crate::project::{
    Connection, ConnectionKind, MAX_KEPT_MEGABYTES, MAX_QUERY_MEGABYTES, Project,
};
use crate::secrets::{self, Login, SecretError};
use crate::settings::{Setting, Settings};
use crate::ssh::{Asks, Question};
use crate::text::read_zone;
use crate::value::Related;
use crate::visible::visible;

const MESSAGE_CHARS: usize = 500;
const EXPORT_PATIENCE: Duration = Duration::from_secs(60);
const STILL_SAVING: &str = "Still saving. Close anyway?";
const PATH_CHARS: usize = 28;
const ROW_HEIGHT: f32 = 26.;
const SAVE_LAYOUT: Duration = Duration::from_secs(1);
// A file on a server that does not answer never ends its save
const CLOSE_PATIENCE: Duration = Duration::from_secs(3);
// How long a session that worked before may take to answer
const SILENCE: Duration = Duration::from_secs(5);
const MAX_PROJECTS: usize = 50;
const QUERIES_MAX_HEIGHT: f32 = 220.;
const COMMAND_CHARS: usize = 120;
// Narrower than this the tree gives its place to the right panel
const BESIDE_PANEL_WIDTH: f32 = 940.;

type Act = fn(&mut Shell, Node, &mut Window, &mut Context<Shell>);
type ActOnConnection = fn(&mut Shell, usize, &mut Window, &mut Context<Shell>);

pub enum Schema {
    Closed,
    Loading,
    Loaded { catalog: Arc<Catalog> },
    // The project file points somewhere the user has not agreed to, or at a key file
    Changed,
    Failed(DbError),
}

pub struct Entry {
    pub connection: Connection,
    pub login: Login,
    pub access: Access,
    pub schema: Schema,
    pub shared: SharedCatalog,
    pub reader: SharedReader,
    pub settings: Entity<Settings>,
    // Why the server could not be reached the last time, also while it is tried again
    pub offline: Option<DbError>,
    // A tab got an answer while the tree was still asking
    is_reached: bool,
    pub history: Entity<HistoryPanel>,
    pub saves: Saves,
    approval: Option<Approval>,
    // Tells the tree when the tunnel breaks, also while nobody uses it
    _tunnel_watch: Option<Task<()>>,
}

impl Entry {
    fn new(
        connection: Connection,
        approval: Option<Approval>,
        access: Access,
        settings: Entity<Settings>,
        history: Entity<HistoryPanel>,
        saves: Saves,
        login: Login,
    ) -> Self {
        Self {
            settings,
            login,
            connection,
            access,
            schema: Schema::Closed,
            shared: Rc::new(RefCell::new(None)),
            reader: SharedReader::default(),
            offline: None,
            is_reached: false,
            history,
            saves,
            approval,
            _tunnel_watch: None,
        }
    }

    pub fn is_changed(&self) -> bool {
        Approval::is_needed(self.approval.as_ref(), &self.connection)
    }

    pub fn is_known(&self) -> bool {
        self.approval.is_some()
    }
}

struct Home {
    root: PathBuf,
    project: Arc<Mutex<Project>>,
    known: KnownProject,
    local: Local,
    // Changes of a connection reach each file in the order the user made them
    project_turn: Arc<tokio::sync::Mutex<()>>,
    local_turn: Arc<tokio::sync::Mutex<()>>,
}

// What the user has already agreed to lose with a closing window
#[derive(Default)]
struct Agreed {
    // The titles of the changed tabs
    changed: Vec<SharedString>,
    exports: Vec<SharedString>,
}

// How the saves a closing window waits for have ended
struct Landed {
    failure: Option<SharedString>,
    has_scratchpad: bool,
    has_layout: bool,
}

enum Overlay {
    Form(Entity<ConnectionForm>),
    SaveAs(Entity<SaveAs>),
    Columns(Entity<ColumnOrder>),
    Changed(Entity<Changed>),
    SignIn(Entity<SignIn>),
    Value(Entity<ValueDialog>),
    Finder(Entity<Finder>),
}

#[derive(Clone)]
struct DraggedTab {
    tab_id: EntityId,
    title: SharedString,
}

impl Render for DraggedTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();

        h_flex()
            .h(px(28.))
            .px(px(12.))
            .bg(palette.editor)
            .border_1()
            .border_color(palette.line)
            .text_color(palette.text)
            .child(self.title.clone())
    }
}

// The right panel is open in a narrow window
struct Tight {
    tree_comes_back: bool,
}

struct Asked {
    dialog: Entity<SshQuestion>,
    focus_before: FocusHandle,
    _subscription: Subscription,
}

pub struct Shell {
    name: SharedString,
    pub settings: Entity<Settings>,
    entries: Vec<Entry>,
    queries: Vec<PathBuf>,
    home: Option<Home>,
    scratchpad: PathBuf,
    projects: Vec<KnownProject>,
    project_menu: Entity<ProjectMenu>,
    overlay: Option<(Overlay, Subscription)>,
    focus_before: Option<FocusHandle>,
    // Above everything else: `ssh` waits for the answer
    question: Option<Asked>,
    asks: Asks,
    // The login was refused while something else had the window
    waits_to_ask: bool,
    // The window closes once its files are written
    is_closing: bool,
    saves: Saves,
    message: Option<SharedString>,
    open: HashSet<SharedString>,
    rows: Rc<TreeRows>,
    tree: Entity<TreeState>,
    query_rows: Rc<TreeRows>,
    query_tree: Entity<TreeState>,
    filter: Option<Entity<InputState>>,
    left: LeftPanel,
    history: Entity<HistoryPanel>,
    tabs: Vec<OpenTab>,
    active: usize,
    untitled: usize,
    workbench: Entity<WorkbenchState>,
    tight: Option<Tight>,
    // None when the tabs of this window are not kept
    layout_file: Option<LayoutFile>,
    layout: Option<Layout>,
    layout_number: u64,
    // The newest layout that is in the file
    layout_landed: u64,
    waits_to_save: bool,
    // What the file holds while Restore tabs is off
    kept: Option<Layout>,
    // Tabs of a project that has no connection to show them in
    unplaced: Vec<SavedTab>,
    value_panel: Entity<ValuePanel>,
    focus: FocusHandle,
    left_focus: FocusHandle,
    value_focus: FocusHandle,
    frame_stats: Option<Rc<RefCell<FrameStats>>>,
}

impl Shell {
    pub fn new(opened: Opened, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = cx.new(|cx| Settings {
            user: cx.global::<Preferences>().user.clone(),
            project: opened.settings().project,
        });
        let mut seen_error = None;
        cx.observe_global::<Preferences>(move |this, cx| {
            let preferences = cx.global::<Preferences>();
            let user = preferences.user.clone();
            let error = preferences.error.clone();
            if error != seen_error {
                seen_error = error.clone();
                // The settings window shows it, for as long as there is one
                if error.is_some() && !settings_window::is_open(cx) {
                    this.message = error;
                    cx.notify();
                }
            }
            this.settings.update(cx, |settings, cx| {
                if settings.user != user {
                    settings.user = user;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.observe_in(&settings, window, |this, _, window, cx| {
            this.build_tree(cx);
            this.bring_back(window, cx);
            this.save_layout_later(cx);
        })
        .detach();
        cx.observe_global::<Updates>(|_, cx| cx.notify()).detach();
        let is_restoring = settings.read(cx).is_on(Setting::RestoreTabs);
        let mut kept = None;
        let (layout_file, layout, problem) = match opened.layout {
            Some((file, Ok(layout))) if !is_restoring => {
                // A new query does not take the name of a kept one
                let fresh = Layout {
                    untitled: layout.untitled,
                    ..Layout::default()
                };
                kept = Some(layout);
                (Some(file), fresh, None)
            }
            Some((_, Err(_))) if !is_restoring => (None, Layout::default(), None),
            Some((file, Ok(mut layout))) => {
                let problem = layout.problem.take();
                (Some(file), layout, problem)
            }
            // The file may hold text the user never saved, so nothing is written over it
            Some((_, Err(error))) => (None, Layout::default(), Some(format!("{error:#}"))),
            None => (None, Layout::default(), None),
        };
        let panel = |saved: SavedPanel| Panel {
            open: saved.is_open,
            size: px(saved.size),
        };
        let workbench = cx.new(|cx| {
            WorkbenchState::new(
                Panels {
                    left: panel(layout.tree),
                    bottom: Panel {
                        open: false,
                        size: px(200.),
                    },
                    right: panel(layout.value),
                },
                cx,
            )
        });
        cx.subscribe(&workbench, |this, _, _: &PanelsChanged, cx| {
            this.save_layout_later(cx);
        })
        .detach();

        let tree = cx.new(|cx| TreeState::new(cx));
        cx.subscribe_in(&tree, window, Self::on_tree_event).detach();
        let project_menu = cx.new(|cx| ProjectMenu::new(window, cx));
        cx.subscribe_in(&project_menu, window, Self::on_project_picked)
            .detach();
        cx.observe(&project_menu, |this, menu, cx| {
            if menu.read(cx).is_open() {
                this.read_projects(cx);
            }
            cx.notify();
        })
        .detach();
        let shell = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            shell
                .update(cx, |shell, cx| shell.may_close(window, cx))
                .unwrap_or(true)
        });
        cx.observe_window_bounds(window, |this, window, cx| this.fit_tree(window, cx))
            .detach();
        // A closed question gives the focus back to a place that may be hidden by now
        cx.on_focus_lost(window, |this, window, cx| {
            if !this.has_dialog() && !window.has_active_prompt() {
                this.focus_tab(window, cx);
                window.defer(cx, |window, _| window.refresh());
            }
        })
        .detach();
        let focus = cx.focus_handle();
        focus.focus(window, cx);

        let (home, state) = match opened.project {
            Some(opened) => (
                Some(Home {
                    root: opened.project.root().to_path_buf(),
                    project: Arc::new(Mutex::new(opened.project)),
                    known: opened.known,
                    local: opened.local,
                    project_turn: Arc::default(),
                    local_turn: Arc::default(),
                }),
                opened.state,
            ),
            None => (None, State::default()),
        };
        let history = cx.new(|cx| HistoryPanel::new(opened.history, window, cx));
        cx.subscribe_in(&history, window, Self::on_history_event)
            .detach();
        let (asks, questions) = mpsc::unbounded_channel();
        Self::answer_questions(questions, window, cx);
        let saves = Saves::default();
        let entries = opened
            .connections
            .into_iter()
            .map(|connection| {
                let (approval, access) = match &home {
                    Some(home) => {
                        let project_id = &home.known.project_id;
                        let approval = state.approval(project_id, &connection.connection_id);
                        (approval.cloned(), state.access(project_id, &connection))
                    }
                    // The user gave the address
                    None => {
                        let access = connection.kind.default_access();
                        (Some(Approval::new(&connection, access)), access)
                    }
                };
                let password = opened.password.clone();
                let login = Login::through(&connection, password, None, Some(asks.clone()));
                Entry::new(
                    connection,
                    approval,
                    access,
                    settings.clone(),
                    history.clone(),
                    saves.clone(),
                    login,
                )
            })
            .collect();

        let mut this = Self {
            name: visible(&opened.name).into(),
            settings: settings.clone(),
            entries,
            queries: opened.queries,
            home,
            scratchpad: opened.scratchpad,
            projects: state.projects.into_iter().take(MAX_PROJECTS).collect(),
            project_menu,
            overlay: None,
            focus_before: None,
            question: None,
            asks,
            waits_to_ask: false,
            is_closing: false,
            saves,
            message: cx.global::<Preferences>().error.clone(),
            open: HashSet::new(),
            rows: Rc::default(),
            tree,
            query_rows: Rc::default(),
            query_tree: cx.new(|cx| TreeState::new(cx)),
            filter: None,
            left: layout.left,
            history,
            tabs: Vec::new(),
            active: 0,
            untitled: 0,
            workbench,
            tight: None,
            layout_file,
            layout: None,
            layout_number: 0,
            layout_landed: 0,
            waits_to_save: false,
            kept,
            unplaced: Vec::new(),
            value_panel: {
                let shell = cx.entity();
                cx.new(|cx| ValuePanel::new(&shell, &settings, window, cx))
            },
            focus,
            left_focus: cx.focus_handle(),
            value_focus: cx.focus_handle(),
            frame_stats: std::env::var_os("UNIDB_FRAME_STATS").map(|_| Rc::default()),
        };
        if let Some(problem) = problem {
            this.show(problem, cx);
        }
        if layout.left == LeftPanel::History && layout.tree.is_open {
            this.history
                .update(cx, |history, cx| history.show(true, cx));
        }
        this.restore_tabs(layout, window, cx);
        this.fit_tree(window, cx);
        if this.entries.len() == 1 {
            this.connect(0, window, cx);
            if this.home.is_none() {
                this.open_scratchpad(window, cx);
            } else if this.tabs.is_empty() && !this.entries[0].is_changed() {
                this.new_query(0, window, cx);
            }
        }
        this.build_tree(cx);
        this.build_queries(cx);

        this
    }

    fn restore_tabs(&mut self, layout: Layout, window: &mut Window, cx: &mut Context<Self>) {
        self.untitled = layout.untitled;
        if self.entries.is_empty() {
            self.unplaced = layout.tabs;
            self.active = layout.active;
            return;
        }

        for (place, saved) in layout.tabs.into_iter().enumerate() {
            let Some(tab) = self.restored(saved, window, cx) else {
                continue;
            };
            if place <= layout.active {
                self.active = self.tabs.len();
            }
            self.push_tab(tab, cx);
        }
        // A table that takes the focus reads its rows
        match self.tabs.get(self.active) {
            Some(tab @ OpenTab::Query(_)) => tab.focus(window, cx),
            Some(OpenTab::Table(_)) | None => self.focus.focus(window, cx),
        }
    }

    // None for a table whose connection is gone
    fn restored(
        &self,
        saved: SavedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<OpenTab> {
        let index = self.index_of(saved.connection_id());
        let shell = cx.weak_entity();

        Some(match saved {
            SavedTab::Query(saved) => {
                // The text outlives its connection
                let entry = &self.entries[index.unwrap_or(0)];
                let scratchpad = &self.scratchpad;
                OpenTab::Query(
                    cx.new(|cx| QueryTab::restored(saved, scratchpad, entry, shell, window, cx)),
                )
            }
            SavedTab::Table(saved) => {
                let entry = &self.entries[index?];
                OpenTab::Table(cx.new(|cx| TableTab::restored(saved, entry, shell, window, cx)))
            }
        })
    }

    // The next write replaces the file, so the text that is only there joins this window first
    fn bring_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings.read(cx).is_on(Setting::RestoreTabs) {
            return;
        }
        let Some(kept) = self.kept.take() else {
            return;
        };

        self.untitled = self.untitled.max(kept.untitled);
        let unsaved = kept.tabs.into_iter().filter(SavedTab::has_unsaved);
        if self.entries.is_empty() {
            self.unplaced.extend(unsaved);
        } else {
            // A caret that is put in its place takes the focus along
            let focused = window.focused(cx);
            for saved in unsaved {
                if let Some(tab) = self.restored(saved, window, cx) {
                    self.push_tab(tab, cx);
                }
            }
            match focused {
                Some(focused) => focused.focus(window, cx),
                None => window.blur(cx),
            }
        }
        if let Some(problem) = kept.problem {
            self.show(problem, cx);
        }
        cx.notify();
    }

    // The tabs of the last run waited for a connection
    fn place_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unplaced.is_empty() {
            return;
        }

        let layout = Layout {
            tabs: std::mem::take(&mut self.unplaced),
            active: std::mem::take(&mut self.active),
            untitled: self.untitled,
            ..Layout::default()
        };
        self.restore_tabs(layout, window, cx);
        self.save_layout_later(cx);
    }

    fn push_tab(&mut self, tab: OpenTab, cx: &mut Context<Self>) {
        match &tab {
            OpenTab::Query(tab) => cx.observe(tab, |this, _, cx| this.tab_changed(cx)),
            OpenTab::Table(tab) => cx.observe(tab, |this, _, cx| this.tab_changed(cx)),
        }
        .detach();
        self.tabs.push(tab);
    }

    fn tab_changed(&mut self, cx: &mut Context<Self>) {
        self.save_layout_later(cx);
        cx.notify();
    }

    fn save_layout_later(&mut self, cx: &mut Context<Self>) {
        if self.layout_file.is_none() || self.waits_to_save {
            return;
        }

        self.waits_to_save = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_LAYOUT).await;
            this.update(cx, |this, cx| {
                this.waits_to_save = false;
                if let Some(work) = this.write_layout(cx) {
                    work.detach();
                }
            })
            .ok();
        })
        .detach();
    }

    // None when there is nothing new to write; the answer is false when it could not be written
    fn write_layout(&mut self, cx: &mut Context<Self>) -> Option<Task<bool>> {
        if !self.settings.read(cx).is_on(Setting::RestoreTabs) {
            return None;
        }
        let file = self.layout_file.clone()?;
        let layout = self.current_layout(cx);
        if self.is_in_file(&layout) {
            return None;
        }

        self.layout_number += 1;
        let number = self.layout_number;
        let work = cx.background_spawn(async move {
            let has_landed = file.write(number, &layout)?;
            anyhow::Ok(has_landed.then_some(layout))
        });

        Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let is_written = result.is_ok();
            this.update(cx, |this, cx| match result {
                Ok(Some(layout)) if number > this.layout_landed => {
                    this.layout_landed = number;
                    this.layout = Some(layout);
                }
                Ok(_) => {}
                Err(error) => this.show(format!("{error:#}"), cx),
            })
            .ok();

            is_written
        }))
    }

    // A newer write on its way would still replace it
    fn is_in_file(&self, layout: &Layout) -> bool {
        self.layout_landed == self.layout_number && self.layout.as_ref() == Some(layout)
    }

    fn current_layout(&self, cx: &App) -> Layout {
        let panels = self.workbench.read(cx).panels();
        let is_hidden = self
            .tight
            .as_ref()
            .is_some_and(|tight| tight.tree_comes_back);
        let tabs = self.tabs.iter().map(|tab| tab.saved(cx));

        Layout {
            tabs: tabs.chain(self.unplaced.iter().cloned()).collect(),
            active: self.active,
            untitled: self.untitled,
            left: self.left,
            tree: SavedPanel {
                is_open: panels.left.open || is_hidden,
                size: panels.left.size.into(),
            },
            value: SavedPanel {
                is_open: panels.right.open,
                size: panels.right.size.into(),
            },
            problem: None,
        }
    }

    fn connect(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.open.insert(connection_row(index));
        if self.entries[index].is_changed() {
            self.entries[index].schema = Schema::Changed;
            self.entries[index].offline = None;
            self.open_changed(index, window, cx);
            return;
        }

        // What a tab hears from here on can be newer than what this look finds
        if self.entries[index].offline.is_none() {
            let connection_id = &self.entries[index].connection.connection_id;
            for tab in &self.tabs {
                if let OpenTab::Query(tab) = tab
                    && tab.read(cx).connection.connection_id == *connection_id
                {
                    tab.update(cx, |tab, _| tab.tell_again());
                }
            }
        }

        let runtime = cx.global::<Runtime>().clone();
        let entry = &mut self.entries[index];
        entry.schema = Schema::Loading;
        entry.is_reached = false;
        let connection = entry.connection.clone();
        let engine = connection.target.engine();
        let login = entry.login.clone();
        let reader = entry.reader.clone();

        cx.spawn_in(window, async move |this, cx| {
            let load = async || {
                let session = reader
                    .session(runtime.clone(), connection.clone(), login.clone())
                    .await?;
                let loaded = Catalog::load(&session, engine).await;
                if matches!(&loaded, Err(error) if error.connection_lost) {
                    reader.forget(&session).await;
                }
                loaded.map(Arc::new)
            };
            let patience = || cx.background_executor().timer(SILENCE);
            let had_session = reader.drop_silent(patience).await;
            let mut loaded = load().await;
            // The session was open before, and the server may have closed it since
            if had_session && matches!(&loaded, Err(error) if error.connection_lost) {
                loaded = load().await;
            }
            this.update_in(cx, |this, window, cx| {
                // An edited or removed connection took its reader along
                let entry = this.entries.iter().position(|it| it.reader.is(&reader));
                let Some(index) = entry else {
                    return;
                };
                let entry = &mut this.entries[index];
                entry.schema = match loaded {
                    Ok(catalog) => {
                        entry.shared.replace(Some((engine, catalog.clone())));
                        this.open.insert(schema_row(index, &catalog.current_schema));
                        this.open
                            .insert(group_row(index, &catalog.current_schema, "Tables"));
                        Schema::Loaded { catalog }
                    }
                    Err(error) => Schema::Failed(error),
                };
                entry.offline = None;
                if let Schema::Failed(error) = &entry.schema
                    && error.connection_lost
                    && !error.is_login_refused()
                {
                    entry.offline = Some(error.clone());
                    // A server that refuses a new session can still be busy with a page
                    if error.code.is_none() || engine == Engine::Sqlite {
                        entry.reader.give_up();
                    }
                }
                let is_outdated = entry.offline.is_some() && entry.is_reached;
                let is_loaded = matches!(entry.schema, Schema::Loaded { .. });
                // A broken one would be looked at again and again
                if is_loaded {
                    this.watch_tunnel(index, window, cx);
                }
                let entry = &mut this.entries[index];
                if is_loaded && entry.approval.is_none() {
                    let access = entry.access;
                    this.approve(index, access, cx);
                }
                this.build_tree(cx);
                let entry = &this.entries[index];
                for tab in &this.tabs {
                    if let OpenTab::Query(tab) = tab
                        && tab.read(cx).connection.connection_id == entry.connection.connection_id
                    {
                        tab.update(cx, |tab, cx| tab.catalog_loaded(cx));
                    }
                }
                for (place, tab) in this.tabs.iter().enumerate() {
                    let OpenTab::Table(tab) = tab else {
                        continue;
                    };
                    if tab.read(cx).connection.connection_id != entry.connection.connection_id {
                        continue;
                    }
                    tab.update(cx, |tab, cx| match &entry.schema {
                        Schema::Failed(error) => tab.fail_first(error, cx),
                        _ => {
                            tab.catalog_loaded(cx);
                            tab.back_online(cx);
                            if place == this.active {
                                tab.load_first(window, cx);
                            }
                        }
                    });
                }
                if this.home.is_none() {
                    this.ask_password(index, window, cx);
                }
                // The load above can have changed the name's case
                this.mark_table(cx);
                if is_outdated {
                    this.refresh(index, window, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // `ssh` asks one thing after another, whatever else is open
    fn answer_questions(
        mut questions: mpsc::UnboundedReceiver<Question>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            while let Some(mut question) = questions.recv().await {
                let (sender, answered) = oneshot::channel();
                let shown = this.update_in(cx, |this, window, cx| {
                    this.show_question(&question, sender, window, cx);
                });
                if shown.is_err() {
                    return;
                }

                let answer = tokio::select! {
                    answer = answered => answer.unwrap_or(None),
                    () = question.withdrawn() => None,
                };
                question.answer(answer);
                this.update_in(cx, |this, window, cx| this.close_question(window, cx))
                    .ok();
            }
        })
        .detach();
    }

    fn show_question(
        &mut self,
        question: &Question,
        answered: oneshot::Sender<Option<Password>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_menu(window, cx);
        let focus_before = window.focused(cx).unwrap_or(self.focus.clone());
        let dialog = cx.new(|cx| SshQuestion::new(question, window, cx));
        let mut answered = Some(answered);
        let subscription = cx.subscribe(&dialog, move |_, _, answer: &Option<Password>, _| {
            if let Some(answered) = answered.take() {
                let _ = answered.send(answer.clone());
            }
        });
        self.question = Some(Asked {
            dialog,
            focus_before,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn close_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(question) = self.question.take() {
            question.focus_before.focus(window, cx);
        }
        if self.overlay.is_none() {
            self.ask_waiting(window, cx);
        }
        cx.notify();
    }

    fn watch_tunnel(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let entry = &mut self.entries[index];
        let tunnel = entry.login.link.as_ref().and_then(|link| link.current());
        let Some(broken) = tunnel.map(|tunnel| tunnel.wait_broken()) else {
            return;
        };

        let connection_id = entry.connection.connection_id.clone();
        entry._tunnel_watch = Some(cx.spawn_in(window, async move |this, cx| {
            // The way stays broken, so looking again only finds the reason
            if broken.await.is_some() {
                this.update_in(cx, |this, window, cx| {
                    this.load_tree(&connection_id, window, cx);
                })
                .ok();
            }
        }));
    }

    fn approve(&mut self, index: usize, access: Access, cx: &mut Context<Self>) {
        let entry = &mut self.entries[index];
        let approval = Approval::new(&entry.connection, access);
        entry.approval = Some(approval.clone());
        entry.access = access;
        let Some(home) = &self.home else {
            return;
        };

        let local = home.local.clone();
        let project_id = home.known.project_id.clone();
        let connection_id = entry.connection.connection_id.clone();
        let turn = home.local_turn.clone();
        let save = self.saves.start(entry.connection.name.clone());
        cx.spawn(async move |this, cx| {
            let _turn = turn.lock().await;
            let work = cx.background_spawn(async move {
                local.update(|state| state.approve(&project_id, &connection_id, approval))
            });
            if let Err(error) = work.await {
                this.update(cx, |this, cx| this.fail_save(&save, &error, cx))
                    .ok();
            }
        })
        .detach();
    }

    pub fn show(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message: String = message.into().chars().take(MESSAGE_CHARS).collect();
        self.message = Some(message.into());
        cx.notify();
    }

    fn fail_save(&mut self, save: &Save, error: &anyhow::Error, cx: &mut Context<Self>) {
        let message = format!("{error:#}");
        save.fail(message.clone());
        self.show(message, cx);
    }

    // A menu left open under a dialog would take the focus back while a password is typed
    fn close_menu(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active) {
            tab.close_menu(window, cx);
        }
    }

    fn has_dialog(&self) -> bool {
        self.overlay.is_some() || self.question.is_some()
    }

    // None while a dialog is open: what is typed in it, or waits for it, is not lost to another one
    fn make_way(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<FocusHandle> {
        if self.has_dialog() {
            return None;
        }

        self.close_menu(window, cx);
        Some(window.focused(cx).unwrap_or(self.focus.clone()))
    }

    fn overlay_id(&self) -> Option<EntityId> {
        let (overlay, _) = self.overlay.as_ref()?;

        Some(match overlay {
            Overlay::Form(form) => form.entity_id(),
            Overlay::SaveAs(dialog) => dialog.entity_id(),
            Overlay::Columns(dialog) => dialog.entity_id(),
            Overlay::Changed(dialog) => dialog.entity_id(),
            Overlay::SignIn(dialog) => dialog.entity_id(),
            Overlay::Value(dialog) => dialog.entity_id(),
            Overlay::Finder(finder) => finder.entity_id(),
        })
    }

    fn set_overlay(
        &mut self,
        overlay: Overlay,
        subscription: Subscription,
        previous: FocusHandle,
        cx: &mut Context<Self>,
    ) {
        self.focus_before = Some(previous);
        self.overlay = Some((overlay, subscription));
        cx.notify();
    }

    fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay = None;
        let before = self.focus_before.take().unwrap_or(self.focus.clone());
        match &mut self.question {
            Some(question) => question.focus_before = before,
            None => before.focus(window, cx),
        }
        self.ask_waiting(window, cx);
        cx.notify();
    }

    // Deferred: what was picked in the palette goes first, to where the focus was
    fn ask_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.waits_to_ask) {
            cx.defer_in(window, |this, window, cx| this.ask_password(0, window, cx));
        }
    }

    // What happens behind a dialog takes its focus only once the dialog is closed
    fn focus_behind(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        focus: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>),
    ) {
        let is_dialog_open = self.has_dialog() || window.has_active_prompt();
        let in_dialog = window.focused(cx);
        focus(self, window, cx);
        if !is_dialog_open {
            return;
        }

        if self.overlay.is_some() {
            self.focus_before = window.focused(cx);
        } else if let (Some(question), Some(focused)) = (&mut self.question, window.focused(cx)) {
            question.focus_before = focused;
        }
        match in_dialog {
            Some(in_dialog) => in_dialog.focus(window, cx),
            None => window.blur(cx),
        }
    }

    fn open_changed(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let entry = &self.entries[index];
        let approval = entry.approval.clone();
        let connection = entry.connection.clone();
        let Some(previous) = self.make_way(window, cx) else {
            self.refuse_tables(&connection.connection_id, cx);
            return;
        };
        let dialog = cx.new(|cx| Changed::new(connection, approval.as_ref(), window, cx));
        let subscription = cx.subscribe_in(
            &dialog,
            window,
            |this, dialog, event: &DialogEvent<Option<Password>>, window, cx| {
                this.close_overlay(window, cx);
                if let DialogEvent::Closed = event {
                    let connection_id = dialog.read(cx).connection.connection_id.clone();
                    this.refuse_tables(&connection_id, cx);
                }
                if let DialogEvent::Done(password) = event {
                    // The password goes only to what the dialog showed
                    let approved = &dialog.read(cx).connection;
                    let place = this
                        .index_of(&approved.connection_id)
                        .filter(|index| this.entries[*index].connection == *approved);
                    let Some(index) = place else {
                        return;
                    };
                    let entry = &mut this.entries[index];
                    let asks = Some(this.asks.clone());
                    entry.login = Login::through(&entry.connection, password.clone(), None, asks);
                    this.approve(index, Access::ReadOnly, cx);
                    this.store_password(index, password.clone(), cx);
                    this.sync_tabs(index, window, cx);
                    this.refresh(index, window, cx);
                }
            },
        );
        self.set_overlay(Overlay::Changed(dialog), subscription, previous, cx);
    }

    // The tables that asked for rows go on waiting for the user
    fn refuse_tables(&self, connection_id: &str, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if let OpenTab::Table(tab) = tab
                && tab.read(cx).connection.connection_id == connection_id
            {
                tab.update(cx, |tab, _| tab.refused());
            }
        }
    }

    fn ask_password(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let entry = &self.entries[index];
        let error = match &entry.schema {
            Schema::Failed(error) if error.is_login_refused() => error,
            _ => return,
        };
        if matches!(self.overlay, Some((Overlay::SignIn(_), _))) {
            return;
        }
        if self.has_dialog() || window.has_active_prompt() {
            self.waits_to_ask = true;
            return;
        }

        let refused = entry.login.given().map(|_| {
            error
                .message
                .chars()
                .take(MESSAGE_CHARS)
                .collect::<String>()
        });
        let connection = entry.connection.clone();
        let Some(previous) = self.make_way(window, cx) else {
            return;
        };
        let dialog = cx.new(|cx| SignIn::new(&connection, refused.map(Into::into), window, cx));
        let subscription = cx.subscribe_in(
            &dialog,
            window,
            move |this, _, event: &DialogEvent<Password>, window, cx| {
                this.close_overlay(window, cx);
                if let DialogEvent::Done(password) = event {
                    let entry = &mut this.entries[index];
                    entry.login = entry.login.with_password(password.clone());
                    this.sync_tabs(index, window, cx);
                    this.refresh(index, window, cx);
                }
            },
        );
        self.set_overlay(Overlay::SignIn(dialog), subscription, previous, cx);
    }

    // For a database opened by its address
    fn choose_kind(&mut self, kind: ConnectionKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self
            .entries
            .first_mut()
            .filter(|it| it.connection.kind != kind)
        else {
            return;
        };

        entry.connection.kind = kind;
        self.approve(0, kind.default_access(), cx);
        self.sync_tabs(0, window, cx);
        self.refresh(0, window, cx);
    }

    // The entry keeps the password itself, so a keyring that refuses costs nothing until the restart
    fn store_password(&mut self, index: usize, password: Option<Password>, cx: &mut Context<Self>) {
        let entry = &self.entries[index];
        let ssh_secret = entry.login.link.as_ref().and_then(|link| link.secret());
        if self.home.is_none() || password.is_none() && ssh_secret.is_none() {
            return;
        }

        let connection = entry.connection.clone();
        let approval = entry.approval.clone();
        let runtime = cx.global::<Runtime>().clone();
        let save = self
            .saves
            .start(format!("the password of {}", connection.name));
        let work = cx.background_spawn(async move {
            let destination =
                secrets::destination(&connection, approval.as_ref(), &runtime.ssh, &runtime.tokio)?;
            let to = destination.as_ref();
            if let Some(password) = password {
                let account = connection.keyring_account(to);
                runtime.keyring.set(&account, &password)?;
            }
            if let (Some(ssh), Some(to), Some(secret)) = (&connection.ssh, to, ssh_secret) {
                runtime
                    .keyring
                    .set(&secrets::ssh_account(ssh, to), &secret)?;
            }
            Ok::<_, SecretError>(())
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = work.await {
                let message = format!("The password is not stored: {error}");
                save.fail(message.clone());
                this.update(cx, |this, cx| this.show(message, cx)).ok();
            }
        })
        .detach();
    }

    // Open tabs follow the connection they were made for
    fn sync_tabs(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let entry = &self.entries[index];
        for tab in &self.tabs {
            if tab.connection(cx).connection_id == entry.connection.connection_id {
                tab.connect_to(entry, window, cx);
            }
        }
    }

    pub fn ask_approval(
        &mut self,
        connection_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.index_of(connection_id);
        if let Some(index) = index {
            self.open_changed(index, window, cx);
        }
    }

    // A place in the list does not outlive a wait: another connection may have been removed
    fn index_of(&self, connection_id: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.connection.connection_id == connection_id)
    }

    // A table waits for the tree, because its key comes from there
    pub fn load_tree(&mut self, connection_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.index_of(connection_id);
        if let Some(index) = index
            && !matches!(self.entries[index].schema, Schema::Loading)
        {
            self.refresh(index, window, cx);
            cx.notify();
        }
    }

    // Asked for by the user, unlike a tree that looks again by itself
    pub fn reconnect(&mut self, connection_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if let OpenTab::Table(tab) = tab
                && tab.read(cx).connection.connection_id == connection_id
            {
                tab.update(cx, |tab, _| tab.ask_lost());
            }
        }
        if let Some(index) = self.index_of(connection_id) {
            self.retry_tunnel(index);
        }
        self.load_tree(connection_id, window, cx);
    }

    fn retry_tunnel(&self, index: usize) {
        if let Some(link) = &self.entries[index].login.link {
            link.retry();
        }
    }

    // Asked for by the user in the tree
    fn refresh_again(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.retry_tunnel(index);
        self.refresh(index, window, cx);
    }

    // A tab has learned whether the server answers. When the tree says otherwise, it looks again
    pub fn recheck(
        &mut self,
        connection_id: &str,
        heard: Heard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.index_of(connection_id) else {
            return;
        };

        let entry = &mut self.entries[index];
        entry.is_reached |= matches!(heard, Heard::Answer | Heard::Refusal);
        let is_offline = entry.offline.is_some();
        let is_news = match heard {
            Heard::Answer => is_offline,
            Heard::Refusal => true,
            Heard::Silence => !is_offline,
            Heard::Nothing => false,
        };
        if is_news {
            self.load_tree(connection_id, window, cx);
        }
    }

    pub fn offline(&self, connection_id: &str, shell: WeakEntity<Self>) -> Option<Offline> {
        let entry = &self.entries[self.index_of(connection_id)?];
        let error = entry.offline.as_ref()?;
        let is_trying = matches!(entry.schema, Schema::Loading);

        Some(Offline::new(
            &entry.connection,
            error,
            is_trying,
            self.home.is_some(),
            shell,
        ))
    }

    pub fn edit_connection(
        &mut self,
        connection_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.index_of(connection_id) {
            self.open_form(Some(index), window, cx);
        }
    }

    pub fn connection_names(&self) -> Vec<(String, SharedString)> {
        self.entries
            .iter()
            .map(|entry| {
                (
                    entry.connection.connection_id.clone(),
                    entry.connection.shown_name().into(),
                )
            })
            .collect()
    }

    // Another connection of the same engine that may write, the nearest to this one first
    pub fn writable_like(&self, connection: &Connection) -> Option<(String, String)> {
        let database = |connection: &Connection| match &connection.target {
            Target::Postgres(server) | Target::MySql(server) => server.database.clone(),
            Target::Sqlite(_) => None,
        };

        self.entries
            .iter()
            .filter(|entry| entry.access == Access::Write && !entry.is_changed())
            .map(|entry| &entry.connection)
            .filter(|other| {
                other.connection_id != connection.connection_id
                    && other.target.engine() == connection.target.engine()
            })
            .min_by_key(|other| {
                let risk = match other.kind {
                    ConnectionKind::Local => 0,
                    ConnectionKind::Staging => 1,
                    ConnectionKind::Production => 2,
                };
                (database(other) != database(connection), risk)
            })
            .map(|other| (other.connection_id.clone(), other.shown_name()))
    }

    // The text in a new tab on that connection, not run
    pub fn open_sql(
        &mut self,
        connection_id: &str,
        sql: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.index_of(connection_id) {
            self.open_text(index, sql, window, cx);
        }
    }

    fn open_text(&mut self, index: usize, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.untitled += 1;
        let title = format!("Query {}", self.untitled);
        self.add_tab(index, title, Source::Untitled, sql, window, cx);
    }

    fn on_history_event(
        &mut self,
        _: &Entity<HistoryPanel>,
        event: &HistoryEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            HistoryEvent::Clear => self.clear_history(window, cx),
            HistoryEvent::Removed => {
                if let Some((Overlay::Finder(finder), _)) = &self.overlay
                    && finder.read(cx).lists_history()
                {
                    self.find_commands(&finder.clone(), cx);
                }
            }
            HistoryEvent::Open(_) if self.entries.is_empty() => {
                self.show("Add a connection first", cx);
            }
            HistoryEvent::Open(text) => {
                // Its connection can be gone, and an address gets a new id each time
                let index = self
                    .index_of(&text.connection_id)
                    .unwrap_or_else(|| self.current_entry(cx));
                self.open_text(index, &text.sql, window, cx);
            }
        }
    }

    fn clear_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(window, cx);
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Clear the history of {}?", self.name),
            None,
            &[PromptButton::ok("Clear"), PromptButton::cancel("Cancel")],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            this.update_in(cx, |this, window, cx| {
                this.ask_waiting(window, cx);
                if answer == Ok(0) {
                    this.history.update(cx, |history, cx| history.clear(cx));
                }
            })
            .ok();
        })
        .detach();
    }

    fn toggle_left(&mut self, left: LeftPanel, window: &mut Window, cx: &mut Context<Self>) {
        let is_open = self.workbench.read(cx).panels().left.open;
        let had_focus = is_open && self.left_focus.contains_focused(window, cx);
        let switches = self.left != left;
        self.left = left;
        if !is_open || !switches {
            self.toggle_tree(window, cx);
        } else if had_focus {
            self.focus_left(window, cx);
        }

        let is_shown = left == LeftPanel::History && (switches || !is_open);
        self.history
            .update(cx, |history, cx| history.show(is_shown, cx));
        self.save_layout_later(cx);
        cx.notify();
    }

    fn focus_left(&self, window: &mut Window, cx: &mut Context<Self>) {
        let list = match self.left {
            LeftPanel::Databases => self.tree.clone(),
            LeftPanel::History => self.history.read(cx).list().clone(),
        };
        list.update(cx, |list, cx| {
            if list.selected_entry().is_none() {
                list.set_selected_index(Some(0), cx);
            }
            list.focus(window, cx);
        });
    }

    pub fn connect_tab(
        &mut self,
        tab_id: EntityId,
        connection_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.tabs.iter().find(|tab| tab.entity_id() == tab_id);
        if let (Some(tab), Some(index)) = (tab, self.index_of(connection_id)) {
            tab.connect_to(&self.entries[index], window, cx);
        }
    }

    fn read_projects(&mut self, cx: &mut Context<Self>) {
        let work = cx.background_spawn(async {
            let mut projects = Local::system()?.read()?.projects;
            projects.retain(|known| known.root.is_dir());
            projects.truncate(MAX_PROJECTS);
            anyhow::Ok(projects)
        });
        cx.spawn(async move |this, cx| {
            let projects = work.await;
            this.update(cx, |this, cx| match projects {
                Ok(projects) => {
                    this.projects = projects;
                    cx.notify();
                }
                Err(error) => this.show(format!("{error:#}"), cx),
            })
            .ok();
        })
        .detach();
    }

    fn on_project_picked(
        &mut self,
        _: &Entity<ProjectMenu>,
        picked: &ProjectPicked,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match picked {
            ProjectPicked::Known(row) => {
                if let Some(known) = self.projects.get(*row) {
                    self.open_project(known.root.clone(), cx);
                }
            }
            ProjectPicked::New => self.new_project(cx),
            ProjectPicked::OpenFolder => self.open_folder(window, cx),
        }
    }

    fn open_project(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        windows::open_project(root, cx, move |message, cx| {
            this.update(cx, |this, cx| this.show(message, cx)).ok();
        });
    }

    fn new_project(&mut self, cx: &mut Context<Self>) {
        let work = cx.background_spawn(async { Local::system()?.new_project() });
        cx.spawn(async move |this, cx| {
            let root = work.await;
            this.update(cx, |this, cx| match root {
                Ok(root) => this.open_project(root, cx),
                Err(error) => this.show(format!("{error:#}"), cx),
            })
            .ok();
        })
        .detach();
    }

    fn choose_path(
        &mut self,
        is_folder: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        chosen: fn(&mut Self, PathBuf, &mut Window, &mut Context<Self>),
    ) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: !is_folder,
            directories: is_folder,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = paths.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| match result {
                Ok(paths) => {
                    if let Some(path) = paths.into_iter().flatten().next() {
                        chosen(this, path, window, cx);
                    }
                }
                Err(error) => this.show(format!("{error:#}"), cx),
            })
            .ok();
        })
        .detach();
    }

    fn open_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_path(true, window, cx, |this, root, _, cx| {
            this.open_project(root, cx);
        });
    }

    fn open_sqlite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_path(false, window, cx, |this, path, window, cx| {
            let connection = Connection {
                connection_id: uuid::Uuid::new_v4().to_string(),
                name: file_title(&path).to_string(),
                kind: ConnectionKind::Local,
                target: Target::Sqlite(path),
                ssh: None,
            };
            this.save_connection(connection, None, None, Access::Write, window, cx);
        });
    }

    fn paste_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let address = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .map(|text| text.trim().to_string())
            .filter(|text| text.contains("://"));
        let Some(address) = address else {
            self.show("The clipboard holds no database address", cx);
            return;
        };

        self.message = None;
        self.show_form(None, None, None, window, cx);
        if let Some((Overlay::Form(form), _)) = &self.overlay {
            form.update(cx, |form, cx| form.paste(&address, window, cx));
        }
    }

    // For a database opened by its address
    fn choose_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_path(true, window, cx, |this, root, _, cx| {
            let Some(entry) = this.entries.first() else {
                return;
            };
            let connection = entry.connection.clone();
            let approval = entry.approval.clone();
            let access = entry.access;
            let login = entry.login.clone();
            let save = this.saves.start(connection.name.clone());
            let target_root = root.clone();
            let runtime = cx.global::<Runtime>().clone();
            let work = cx.background_spawn(async move {
                let local = Local::system()?;
                let to = secrets::destination(
                    &connection,
                    approval.as_ref(),
                    &runtime.ssh,
                    &runtime.tokio,
                );
                let keyring = &*runtime.keyring;
                save_to_project(
                    &target_root,
                    &local,
                    keyring,
                    &connection,
                    access,
                    &login,
                    to,
                )
            });
            cx.spawn(async move |this, cx| {
                let saved = work.await;
                this.update(cx, |this, cx| match saved {
                    Ok(refused) => {
                        if let Some(error) = refused {
                            this.show(format!("The password is not stored: {error}"), cx);
                        }
                        this.open_project(root, cx);
                    }
                    Err(error) => this.fail_save(&save, &error, cx),
                })
                .ok();
            })
            .detach();
        });
    }

    fn open_form(&mut self, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = index
            && self.entries[index].is_changed()
        {
            // Saving the form approves its target, so the difference has to be seen first
            self.open_changed(index, window, cx);
            return;
        }

        let entry = index.and_then(|index| self.entries.get(index));
        let connection = entry.map(|entry| (entry.connection.clone(), entry.access));
        let password = entry.and_then(|entry| entry.login.given().cloned());
        let link = entry.and_then(|entry| entry.login.link.as_ref());
        let ssh_secret = link.and_then(|link| link.secret());
        self.show_form(connection, password, ssh_secret, window, cx);
    }

    fn show_form(
        &mut self,
        connection: Option<(Connection, Access)>,
        password: Option<Password>,
        ssh_secret: Option<Password>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(home) = &self.home else {
            return;
        };

        let root = home.root.clone();
        let Some(previous) = self.make_way(window, cx) else {
            return;
        };
        let asks = self.asks.clone();
        let form = cx.new(|cx| {
            ConnectionForm::new(root, connection, password, ssh_secret, asks, window, cx)
        });
        let subscription =
            cx.subscribe_in(&form, window, |this, _, event, window, cx| match event {
                FormEvent::Closed => this.close_overlay(window, cx),
                FormEvent::Save {
                    connection,
                    password,
                    ssh_secret,
                    access,
                } => this.save_connection(
                    connection.as_ref().clone(),
                    password.clone(),
                    ssh_secret.clone(),
                    *access,
                    window,
                    cx,
                ),
            });
        self.set_overlay(Overlay::Form(form), subscription, previous, cx);
    }

    fn save_connection(
        &mut self,
        connection: Connection,
        password: Option<Password>,
        ssh_secret: Option<Password>,
        access: Access,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(home) = &self.home else {
            return;
        };

        let form_id = self.overlay_id();
        let project = home.project.clone();
        let turn = home.project_turn.clone();
        let save = self.saves.start(connection.name.clone());
        cx.spawn_in(window, async move |this, cx| {
            let _turn = turn.lock().await;
            let work = cx.background_spawn(async move {
                let mut connection = connection;
                connection.target.hash_certificates();
                project
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .save_connection(connection.clone())?;
                anyhow::Ok(connection)
            });
            let saved = work.await;
            this.update_in(cx, |this, window, cx| {
                let is_form_open = form_id.is_some() && this.overlay_id() == form_id;
                let connection = match saved {
                    Ok(connection) => connection,
                    Err(error) => {
                        let message = format!("{error:#}");
                        save.fail(message.clone());
                        match &this.overlay {
                            Some((Overlay::Form(form), _)) if is_form_open => {
                                form.update(cx, |form, cx| form.fail(message, cx));
                            }
                            _ => this.show(message, cx),
                        }
                        return;
                    }
                };

                let asks = Some(this.asks.clone());
                let login = Login::through(&connection, password.clone(), ssh_secret.clone(), asks);
                let entry = Entry::new(
                    connection,
                    None,
                    access,
                    this.settings.clone(),
                    this.history.clone(),
                    this.saves.clone(),
                    login,
                );
                let connection_id = &entry.connection.connection_id;
                let existing = this
                    .entries
                    .iter()
                    .position(|other| other.connection.connection_id == *connection_id);
                let index = existing.unwrap_or(this.entries.len());
                if index < this.entries.len() {
                    this.entries[index] = entry;
                } else {
                    this.entries.push(entry);
                }
                if is_form_open {
                    this.close_overlay(window, cx);
                }
                this.approve(index, access, cx);
                this.store_password(index, password, cx);
                this.place_tabs(window, cx);
                this.sync_tabs(index, window, cx);
                this.refresh(index, window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn remove_connection(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(home), Some(entry)) = (&self.home, self.entries.get(index)) else {
            return;
        };

        let project = home.project.clone();
        let turn = home.project_turn.clone();
        let saves = self.saves.clone();
        let runtime = cx.global::<Runtime>().clone();
        let connection = entry.connection.clone();
        let approval = entry.approval.clone();
        let local = home.local.clone();
        // The exports the question names: one that begins later asks for itself
        let exporting: Vec<Entity<Exporter>> = self
            .tabs
            .iter()
            .filter(|tab| {
                matches!(tab, OpenTab::Table(_))
                    && tab.connection(cx).connection_id == connection.connection_id
            })
            .map(|tab| tab.exporter(cx))
            .filter(|exporter| exporter.read(cx).writes().is_some())
            .collect();
        let mut detail = "The database itself stays as it is.".to_string();
        if !exporting.is_empty() {
            detail.push_str(" The running export stops.");
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Remove {}?", connection.shown_name()),
            Some(&detail),
            &[PromptButton::ok("Remove"), PromptButton::cancel("Cancel")],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            for exporter in exporting {
                exporter.update(cx, |exporter, _| exporter.set_agreed(true));
            }

            let save = saves.start(connection.name.clone());
            let _turn = turn.lock().await;
            let connection_id = connection.connection_id.clone();
            let removed_id = connection_id.clone();
            let removed = cx
                .background_spawn(async move {
                    project
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove_connection(&removed_id)
                })
                .await;
            // Other projects, `ssh` and the keyring can be slow, and the row does not wait for them
            if removed.is_ok() {
                cx.background_spawn(async move {
                    // Without the list of projects nobody can say who else uses the password
                    if let Ok(state) = local.read() {
                        secrets::release(
                            &connection,
                            approval.as_ref(),
                            &state,
                            &*runtime.keyring,
                            &runtime.ssh,
                            &runtime.tokio,
                        );
                    }
                })
                .detach();
            }
            this.update_in(cx, |this, window, cx| {
                match removed {
                    Ok(()) => {
                        this.entries
                            .retain(|entry| entry.connection.connection_id != connection_id);
                    }
                    Err(error) => {
                        this.fail_save(&save, &error, cx);
                        return;
                    }
                }
                // Rows are named by place, and the places have moved
                if matches!(this.overlay, Some((Overlay::Finder(_), _))) {
                    this.close_overlay(window, cx);
                }
                this.open.clear();
                this.build_tree(cx);
                this.close_tables(&connection_id, window, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn build_queries(&mut self, cx: &mut Context<Self>) {
        if self.home.is_none() {
            return;
        }

        let (items, rows) = tree::build_queries(&self.queries);
        self.query_rows = rows;
        self.query_tree
            .update(cx, |tree, cx| tree.set_items(items, cx));
        self.mark_query(cx);
    }

    fn toggle_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_dialog() {
            return;
        }
        if self.left == LeftPanel::History || !self.workbench.read(cx).panels().left.open {
            self.toggle_left(LeftPanel::Databases, window, cx);
            if let Some(filter) = &self.filter {
                filter.update(cx, |filter, cx| filter.focus(window, cx));
                return;
            }
        }
        if self.filter.take().is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter"));
            input.update(cx, |input, cx| input.focus(window, cx));
            cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.build_tree(cx);
                }
            })
            .detach();
            self.filter = Some(input);
        } else if self.left_focus.contains_focused(window, cx) {
            self.tree.update(cx, |tree, cx| tree.focus(window, cx));
        }
        self.build_tree(cx);
        cx.notify();
    }

    fn build_tree(&mut self, cx: &mut Context<Self>) {
        let filter = self
            .filter
            .as_ref()
            .map(|filter| filter.read(cx).value())
            .unwrap_or_default();
        let has_counts = self.settings.read(cx).is_on(Setting::RowCounts);
        let (items, rows) = tree::build(&self.entries, &filter, &self.open, has_counts);
        self.rows = rows;
        self.tree.update(cx, |tree, cx| {
            let selected = tree.selected_item().map(|item| item.id.clone());
            tree.set_items(items, cx);
            let index = selected.and_then(|row_id| tree.index_of(&row_id));
            tree.set_selected_index(index, cx);
        });
    }

    fn on_tree_event(
        &mut self,
        _: &Entity<TreeState>,
        event: &TreeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TreeEvent::Collapsed(row_id) => {
                self.open.remove(row_id);
            }
            TreeEvent::Expanded(row_id) => {
                self.open.insert(row_id.clone());
                if let Some(Node::Connection(index)) = self.rows.get(row_id).map(|row| row.node)
                    && matches!(
                        self.entries[index].schema,
                        Schema::Closed | Schema::Failed(_) | Schema::Changed
                    )
                {
                    self.refresh_again(index, window, cx);
                }
            }
        }
    }

    fn refresh(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.connect(index, window, cx);
        self.build_tree(cx);
    }

    fn open_row(&mut self, is_query: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (tree, rows) = if is_query {
            (&self.query_tree, &self.query_rows)
        } else {
            (&self.tree, &self.rows)
        };
        let Some(entry) = tree.read(cx).selected_entry() else {
            return;
        };
        if entry.is_folder() {
            window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
        } else if let Some(node) = rows.get(&entry.item().id).map(|row| row.node) {
            self.pick(node, window, cx);
        }
    }

    fn pick(&mut self, node: Node, window: &mut Window, cx: &mut Context<Self>) {
        match node {
            Node::Connection(_) | Node::Schema | Node::Group | Node::Object => {}
            Node::Note(index) => match &self.entries[index].schema {
                Schema::Failed(error) if error.is_login_refused() && self.home.is_some() => {
                    self.open_form(Some(index), window, cx);
                    if let Some((Overlay::Form(form), _)) = &self.overlay {
                        form.update(cx, |form, cx| form.focus_password(window, cx));
                    }
                }
                Schema::Failed(_) | Schema::Changed => self.refresh_again(index, window, cx),
                Schema::Closed | Schema::Loading | Schema::Loaded { .. } => {}
            },
            Node::Scratchpad => self.open_scratchpad(window, cx),
            Node::Table {
                entry: index,
                table: table_index,
            } => {
                self.open_table(index, table_index, window, cx);
            }
            Node::Query(index) => {
                let path = self.queries[index].clone();
                self.open_file(Source::File(path), window, cx);
            }
        }
    }

    fn table_at(&self, index: usize, table_index: usize) -> Option<&Table> {
        match &self.entries.get(index)?.schema {
            Schema::Loaded { catalog } => catalog.tables.get(table_index),
            _ => None,
        }
    }

    fn open_table(
        &mut self,
        index: usize,
        table_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(table) = self.table_at(index, table_index).cloned() else {
            return;
        };

        let entry = &self.entries[index];
        let connection_id = &entry.connection.connection_id;
        let open = self.tabs.iter().position(|tab| match tab {
            OpenTab::Table(tab) => tab.read(cx).shows(connection_id, &table),
            OpenTab::Query(_) => false,
        });
        if let Some(open) = open {
            self.activate(open, window, cx);
            return;
        }

        self.add_table(index, table, Page::default(), window, cx);
    }

    // The user's own filter in an open tab stays: another row opens another tab
    pub fn open_related(
        &mut self,
        connection_id: &str,
        related: &Related,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.index_of(connection_id);
        let Some(index) = index else {
            return;
        };
        let found = self.entries[index]
            .shared
            .borrow()
            .as_ref()
            .and_then(|(engine, catalog)| {
                catalog
                    .table(*engine, &related.schema, &related.table)
                    .cloned()
            });
        let Some(table) = found else {
            return;
        };

        let open = self.tabs.iter().position(|tab| match tab {
            OpenTab::Table(tab) => {
                let tab = tab.read(cx);
                tab.shows(connection_id, &table) && tab.has_filter(&related.filter)
            }
            OpenTab::Query(_) => false,
        });
        // The rows would open behind it
        if matches!(self.overlay, Some((Overlay::Value(_), _))) {
            self.close_overlay(window, cx);
        }
        match open {
            Some(open) => self.activate(open, window, cx),
            None => {
                let first = Page {
                    filter: related.filter.clone(),
                    ..Page::default()
                };
                self.add_table(index, table, first, window, cx);
            }
        }
    }

    fn add_table(
        &mut self,
        index: usize,
        table: Table,
        first: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = &self.entries[index];
        let shell = cx.weak_entity();
        let tab = cx.new(|cx| TableTab::new(table, first, entry, shell, window, cx));
        self.push_tab(OpenTab::Table(tab), cx);
        self.activate(self.tabs.len() - 1, window, cx);
    }

    fn show_value(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let in_dialog = self.settings.read(cx).text(Setting::LongValues) == "dialog";
        if in_dialog {
            if let Some(previous) = self.make_way(window, cx) {
                let dialog = cx.new(|cx| ValueDialog::new(self.value_panel.clone(), window, cx));
                let subscription = cx.subscribe_in(
                    &dialog,
                    window,
                    |this, _, _: &DialogEvent<()>, window, cx| this.close_overlay(window, cx),
                );
                self.set_overlay(Overlay::Value(dialog), subscription, previous, cx);
            }
        } else if !self.workbench.read(cx).panels().right.open {
            self.toggle_value(window, cx);
        }
        self.value_panel
            .update(cx, |panel, cx| panel.show_value(window, cx));
    }

    fn toggle_value(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The close button of the panel, which the dialog shows too
        if matches!(self.overlay, Some((Overlay::Value(_), _))) {
            self.close_overlay(window, cx);
            return;
        }

        self.toggle_side(Side::Right, window, cx);
        self.fit_tree(window, cx);
        cx.notify();
    }

    // What the user opens or closes stays as they left it
    fn toggle_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tight) = &mut self.tight {
            tight.tree_comes_back = false;
        }
        self.toggle_side(Side::Left, window, cx);
    }

    fn toggle_side(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let panel = match side {
            Side::Right => &self.value_focus,
            Side::Left | Side::Bottom => &self.left_focus,
        };
        // Behind a dialog, it is where the focus goes when the dialog closes
        let focused = match (&self.overlay, &self.question) {
            (Some(_), _) => self.focus_before.clone(),
            (None, Some(question)) => Some(question.focus_before.clone()),
            (None, None) => window.focused(cx),
        };
        let has_focus = focused.is_some_and(|focused| panel.contains(&focused, window));
        self.workbench
            .update(cx, |state, cx| state.toggle(side, window, cx));
        if !has_focus {
            return;
        }

        // Keys do not reach the window from a hidden place
        self.focus_behind(window, cx, Self::focus_tab);
    }

    fn focus_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.get(self.active) {
            Some(tab) => tab.focus(window, cx),
            None => self.focus.focus(window, cx),
        }
    }

    fn fit_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panels = self.workbench.read(cx).panels();
        let is_tight = panels.right.open && window.viewport_size().width < px(BESIDE_PANEL_WIDTH);
        if is_tight == self.tight.is_some() {
            return;
        }

        if is_tight {
            self.tight = Some(Tight {
                tree_comes_back: panels.left.open,
            });
            if panels.left.open {
                self.toggle_side(Side::Left, window, cx);
            }
        } else if self.tight.take().is_some_and(|tight| tight.tree_comes_back) {
            self.toggle_side(Side::Left, window, cx);
        }
    }

    // None while the panel is closed, so that it reads nothing
    pub fn inspected_tab(&self, cx: &App) -> Option<OpenTab> {
        let is_open = self.workbench.read(cx).panels().right.open
            || matches!(self.overlay, Some((Overlay::Value(_), _)));
        self.tabs.get(self.active).filter(|_| is_open).cloned()
    }

    fn query_table(&mut self, node: Node, window: &mut Window, cx: &mut Context<Self>) {
        let Node::Table {
            entry: index,
            table: table_index,
        } = node
        else {
            return;
        };
        let Some(table) = self.table_at(index, table_index) else {
            return;
        };

        let engine = self.entries[index].connection.target.engine();
        let sql = format!(
            "select * from {}.{};",
            quoted(&table.schema, engine),
            quoted(&table.name, engine)
        );
        self.untitled += 1;
        let title = format!("Query {}", self.untitled);
        self.add_tab(index, title, Source::Untitled, &sql, window, cx);
    }

    fn open_scratchpad(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.scratchpad.clone();
        self.open_file(Source::Scratchpad(path), window, cx);
    }

    fn place_of(&self, path: &Path, cx: &App) -> Option<usize> {
        self.tabs.iter().position(|tab| match tab.source(cx) {
            Some(Source::File(other) | Source::Scratchpad(other)) => other == path,
            Some(Source::Untitled) | None => false,
        })
    }

    fn open_file(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        let (Source::File(path) | Source::Scratchpad(path)) = &source else {
            return;
        };
        if self.entries.is_empty() {
            self.show("Add a connection first", cx);
            return;
        }

        if let Some(index) = self.place_of(path, cx) {
            self.activate(index, window, cx);
            return;
        }

        let path = path.clone();
        let is_scratchpad = matches!(source, Source::Scratchpad(_));
        let work = cx.background_spawn(async move {
            let max_megabytes = if is_scratchpad {
                MAX_KEPT_MEGABYTES
            } else {
                MAX_QUERY_MEGABYTES
            };
            match files::read_text(&path, max_megabytes) {
                Err(error) if is_scratchpad && error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(String::new())
                }
                text => text.map_err(|error| format!("{}: {error}", path.display())),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let text = work.await;
            this.update_in(cx, |this, window, cx| match text {
                Ok(text) => {
                    let (title, path) = match &source {
                        Source::File(path) => (file_title(path), path),
                        Source::Scratchpad(path) => ("Scratchpad".into(), path),
                        Source::Untitled => return,
                    };
                    // Two clicks before the first read ended: two tabs would write one file
                    if let Some(index) = this.place_of(path, cx) {
                        this.activate(index, window, cx);
                        return;
                    }
                    this.add_tab(this.current_entry(cx), title, source, &text, window, cx);
                }
                Err(message) => this.show(message, cx),
            })
            .ok();
        })
        .detach();
    }

    fn save_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active).and_then(OpenTab::query).cloned() else {
            return;
        };
        if !tab.update(cx, |tab, cx| tab.save(false, window, cx)) {
            self.name_query(tab, false, window, cx);
        }
    }

    fn name_query(
        &mut self,
        tab: Entity<QueryTab>,
        closes: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.home.is_none() {
            self.show("Save the connection to a project first", cx);
            return;
        }

        let Some(previous) = self.make_way(window, cx) else {
            self.show("Close the open dialog first", cx);
            return;
        };
        let dialog = cx.new(|cx| SaveAs::new(window, cx));
        let subscription = cx.subscribe_in(
            &dialog,
            window,
            move |this, dialog, event: &DialogEvent<SharedString>, window, cx| match event {
                DialogEvent::Closed => this.close_overlay(window, cx),
                DialogEvent::Done(name) => {
                    this.write_query(&tab, dialog, name, closes, window, cx);
                }
            },
        );
        self.set_overlay(Overlay::SaveAs(dialog), subscription, previous, cx);
    }

    fn write_query(
        &mut self,
        tab: &Entity<QueryTab>,
        dialog: &Entity<SaveAs>,
        name: &str,
        closes: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(home) = &self.home else {
            return;
        };

        let text = tab.read(cx).text(cx);
        let project = home.project.clone();
        let file_name = format!("{}.sql", name.trim_end_matches(".sql"));
        let name = name.to_string();
        let written = text.clone();
        let work = cx.background_spawn(async move {
            let project = project.lock().unwrap_or_else(PoisonError::into_inner);
            let path = project.new_query(&name, &written)?;
            anyhow::Ok((path, project.queries()?))
        });
        let tab = tab.clone();
        let dialog = dialog.clone();
        let save = self.saves.start(file_name);
        cx.spawn_in(window, async move |this, cx| {
            let saved = work.await;
            this.update_in(cx, |this, window, cx| match saved {
                Ok((path, queries)) => {
                    this.queries = queries;
                    this.build_queries(cx);
                    tab.update(cx, |tab, cx| tab.saved_as(path, text, cx));
                    this.mark_query(cx);
                    if this.overlay_id() == Some(dialog.entity_id()) {
                        this.close_overlay(window, cx);
                    }
                    if closes && !tab.read(cx).is_dirty() {
                        let place = this
                            .tabs
                            .iter()
                            .position(|other| other.query() == Some(&tab));
                        if let Some(index) = place {
                            this.remove_tab(index, window, cx);
                        }
                    }
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    save.fail(message.clone());
                    if this.overlay_id() == Some(dialog.entity_id()) {
                        dialog.update(cx, |dialog, cx| dialog.fail(message, cx));
                    } else {
                        this.show(message, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    // Closing this window would drop a value typed in the settings, which is now on the screen
    fn holds_settings(&self, cx: &mut App) -> bool {
        let closes = (!windows::is_last(cx)).then_some(&self.settings);
        settings_window::hold(closes, cx)
    }

    pub fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.may_close_after(Agreed::default(), window, cx)
    }

    fn may_close_after(
        &mut self,
        agreed: Agreed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.is_closing {
            return false;
        }

        // Before anything is asked: a yes stops an export, and the window must then go
        if self.holds_settings(cx) {
            self.ask_waiting(window, cx);
            return false;
        }
        if self.ask_export(window, cx) {
            return false;
        }

        let waiters = [self.saves.wait(), cx.global::<Preferences>().saves.wait()];
        let tabs = self.tabs.clone();
        let scratchpad = tabs.iter().find_map(|tab| tab.write_scratchpad(cx));
        let layout = self.write_layout(cx);
        if waiters.iter().all(Waiter::has_landed) && scratchpad.is_none() && layout.is_none() {
            return self.ask_unsaved(true, &agreed.changed, window, cx);
        }

        self.is_closing = true;
        let mut landing = cx.spawn(async move |_, _| {
            for waiter in &waiters {
                waiter.landed().await;
            }
            let has_scratchpad = match scratchpad {
                Some(written) => written.await,
                None => true,
            };
            let has_layout = match layout {
                Some(written) => written.await,
                None => true,
            };

            Landed {
                failure: waiters.iter().find_map(Waiter::failure),
                has_scratchpad,
                has_layout,
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let mut landed = tokio::select! {
                landed = &mut landing => Some(landed),
                () = cx.background_executor().timer(CLOSE_PATIENCE) => None,
            };
            // A written file that a slow disk still takes is no second question so soon
            let only_agreed = this.update(cx, |this, cx| this.waits_only_for(&agreed.exports, cx));
            if landed.is_none() && only_agreed.unwrap_or(false) {
                landed = tokio::select! {
                    landed = &mut landing => Some(landed),
                    () = cx.background_executor().timer(EXPORT_PATIENCE) => None,
                };
            }
            if landed.is_none() {
                let asked = this.update_in(cx, |this, window, cx| this.ask_slow(window, cx));
                let closes = match asked {
                    Ok(Some(answer)) => answer.await == Some(0),
                    _ => false,
                };
                landed = (&mut landing).now_or_never();
                if closes && landed.is_none() {
                    this.update_in(cx, |this, window, cx| {
                        if this.holds_settings(cx) {
                            // Dropped, the writes under way would be cancelled
                            landing.detach();
                            this.is_closing = false;
                            this.ask_waiting(window, cx);
                            return;
                        }
                        // Typed while the window waited
                        let tabs = this.tabs.clone();
                        let scratchpad = tabs.iter().find_map(|tab| tab.write_scratchpad(cx));
                        let layout = this.write_layout(cx);
                        // Another window would read what is not written yet, and write before it
                        let claim = windows::claim(window.window_handle().window_id(), cx);
                        cx.spawn(async move |_, _| {
                            landing.await;
                            for written in [scratchpad, layout].into_iter().flatten() {
                                written.await;
                            }
                            drop(claim);
                        })
                        .detach();
                        window.remove_window();
                    })
                    .ok();
                    return;
                }

                landing.detach();
                if !closes {
                    this.update_in(cx, |this, window, cx| {
                        this.is_closing = false;
                        this.ask_waiting(window, cx);
                    })
                    .ok();
                    return;
                }
            }

            this.update_in(cx, |this, window, cx| {
                this.is_closing = false;
                let Some(landed) = landed else {
                    return;
                };
                // The user took it for saved, so the window stays and says that it is not
                if let Some(failure) = landed.failure {
                    window.activate_window();
                    this.show(failure, cx);
                    this.ask_waiting(window, cx);
                    return;
                }
                let closes = if landed.has_scratchpad && landed.has_layout {
                    this.may_close_after(agreed, window, cx)
                } else {
                    this.ask_unsaved(landed.has_scratchpad, &agreed.changed, window, cx)
                };
                if closes {
                    window.remove_window();
                }
            })
            .ok();
        })
        .detach();

        false
    }

    // None while another question is on the screen
    fn ask_slow(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl Future<Output = Option<usize>> + use<>> {
        if window.has_active_prompt() {
            return None;
        }

        let mut names = self.saves.names();
        names.extend(cx.global::<Preferences>().saves.names());
        for title in self.unsaved(true, cx) {
            if !names.contains(&title) {
                names.push(title);
            }
        }
        if names.is_empty() {
            names.push("open tabs".into());
        }
        let detail: String = names.join(", ").chars().take(MESSAGE_CHARS).collect();
        window.activate_window();

        Some(ask_close(STILL_SAVING, &detail, window, cx))
    }

    fn waits_only_for(&self, files: &[SharedString], cx: &App) -> bool {
        let mut names = self.saves.names();
        names.extend(cx.global::<Preferences>().saves.names());

        !names.is_empty() && names.iter().all(|name| files.contains(name))
    }

    // True when an export writes a file: the window stays unless the user agrees
    fn ask_export(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // The answer is about these: an export that begins while the question is up asks again
        let (asked, files): (Vec<Entity<Exporter>>, Vec<SharedString>) = self
            .tabs
            .iter()
            .filter_map(|tab| {
                let exporter = tab.exporter(cx);
                let file = exporter.read(cx).writes()?;
                Some((exporter, file))
            })
            .unzip();
        if files.is_empty() {
            return false;
        }
        if window.has_active_prompt() {
            return true;
        }

        // One question names all that closing loses. The layout is written after it and brings the
        // text back, and a failed write has a question of its own
        let is_restored =
            self.settings.read(cx).is_on(Setting::RestoreTabs) && self.layout_file.is_some();
        let changed: Vec<SharedString> = self
            .tabs
            .iter()
            .filter(|tab| tab.is_dirty(cx) && !is_restored)
            .map(|tab| tab.title(cx))
            .collect();
        // Long file names must not push the changed tabs out of the question
        let mut detail: String = files.join(", ").chars().take(MESSAGE_CHARS).collect();
        if !changed.is_empty() {
            detail = format!("{detail}. Not saved: {}", changed.join(", "));
        }
        window.activate_window();
        let answer = ask_close("Still exporting. Close anyway?", &detail, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let closes = answer.await == Some(0);
            this.update_in(cx, |this, window, cx| {
                // The settings can be typed in while the question is up
                if !closes || this.holds_settings(cx) {
                    this.ask_waiting(window, cx);
                    return;
                }
                for exporter in asked {
                    exporter.update(cx, Exporter::stop);
                }
                let agreed = Agreed {
                    changed,
                    exports: files,
                };
                if this.may_close_after(agreed, window, cx) {
                    window.remove_window();
                }
            })
            .ok();
        })
        .detach();

        true
    }

    fn unsaved(&self, has_scratchpad: bool, cx: &App) -> Vec<SharedString> {
        // The next start brings back what the layout has
        let is_kept = self.settings.read(cx).is_on(Setting::RestoreTabs)
            && self.layout_file.is_some()
            && self.is_in_file(&self.current_layout(cx));
        self.tabs
            .iter()
            .filter(|tab| {
                let is_scratchpad = matches!(tab.source(cx), Some(Source::Scratchpad(_)));
                (tab.is_dirty(cx) && !is_kept)
                    || (is_scratchpad && (!has_scratchpad || tab.needs_write(cx)))
            })
            .map(|tab| tab.title(cx))
            .collect()
    }

    fn ask_unsaved(
        &mut self,
        has_scratchpad: bool,
        agreed: &[SharedString],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let unsaved = self.unsaved(has_scratchpad, cx);
        if unsaved.iter().all(|title| agreed.contains(title)) {
            return true;
        }
        // Closing the window twice asks once
        if window.has_active_prompt() {
            return false;
        }

        window.activate_window();
        let answer = window.prompt(
            PromptLevel::Warning,
            "Close without saving?",
            Some(&unsaved.join(", ")),
            &[PromptButton::ok("Close"), PromptButton::cancel("Cancel")],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            this.update_in(cx, |this, window, cx| {
                if answer != Ok(0) || this.holds_settings(cx) {
                    this.ask_waiting(window, cx);
                } else if !this.ask_export(window, cx) {
                    // A path can be chosen in the system's dialog while this question is up
                    window.remove_window();
                }
            })
            .ok();
        })
        .detach();

        false
    }

    fn open_finder(&mut self, with_commands: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(previous) = self.make_way(window, cx) else {
            return;
        };

        let mut all = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            let Schema::Loaded { catalog, .. } = &entry.schema else {
                continue;
            };
            let is_production = entry.connection.kind == ConnectionKind::Production;
            all.extend(
                catalog
                    .tables
                    .iter()
                    .enumerate()
                    .map(|(place, table)| Found {
                        icon: table_icon(table.kind),
                        label: visible(&table.name).into(),
                        detail: if table.schema == catalog.current_schema {
                            entry.connection.shown_name().into()
                        } else {
                            format!(
                                "{}, {}",
                                visible(&table.schema),
                                entry.connection.shown_name()
                            )
                            .into()
                        },
                        is_production,
                        pick: Pick::Table {
                            entry: index,
                            table: place,
                        },
                    }),
            );
        }
        let plain = |icon, label: SharedString, pick| Found {
            icon,
            label,
            detail: SharedString::default(),
            is_production: false,
            pick,
        };
        all.extend(self.queries.iter().map(|path| {
            plain(
                Lucide::FileCode,
                visible(&file_title(path)).into(),
                Pick::Query(path.clone()),
            )
        }));
        if with_commands {
            all.push(plain(Lucide::Pencil, "Scratchpad".into(), Pick::Scratchpad));
        }
        let commands: [(&str, Box<dyn gpui_kit::Action>); 20] = [
            ("Query: Run", Box::new(RunStatement)),
            ("Query: Run all", Box::new(RunAll)),
            ("Query: Stop", Box::new(StopStatement)),
            ("Query: New", Box::new(NewQuery)),
            ("Query: Save", Box::new(SaveQuery)),
            ("Go to table or query…", Box::new(GoToObject)),
            ("Tab: Close", Box::new(CloseTab)),
            ("Connection: New…", Box::new(NewConnection)),
            ("Project: New", Box::new(NewProject)),
            ("Project: Open folder…", Box::new(OpenFolder)),
            ("View: Databases", Box::new(ToggleTree)),
            ("View: History", Box::new(ToggleHistory)),
            ("View: Value", Box::new(ToggleValue)),
            ("View: Next pane", Box::new(NextPane)),
            ("View: Switch theme", Box::new(ToggleTheme)),
            ("Settings…", Box::new(OpenSettings)),
            ("Window: Close", Box::new(CloseWindow)),
            ("Quit", Box::new(Quit)),
            ("Tables: Filter", Box::new(FilterTree)),
            ("Table: Order columns…", Box::new(OrderColumns)),
        ];
        if with_commands {
            all.extend(commands.into_iter().map(|(label, action)| {
                plain(Lucide::Terminal, label.into(), Pick::Command(action))
            }));
        }
        let placeholder = if with_commands {
            "Command or object"
        } else {
            "Table or query"
        };

        let finder = cx.new(|cx| Finder::new(all, self.queries.clone(), placeholder, window, cx));
        if with_commands {
            self.find_commands(&finder, cx);
        }
        let subscription = cx.subscribe_in(&finder, window, |this, finder, event, window, cx| {
            if let FinderEvent::NewQuery(index) = event
                && let Pick::Table { entry, .. } = finder.read(cx).all[*index].pick
            {
                this.close_overlay(window, cx);
                this.new_query(entry, window, cx);
                return;
            }
            let picked = match event {
                FinderEvent::Closed | FinderEvent::NewQuery(_) => None,
                FinderEvent::Picked(index) => Some(finder.read(cx).all[*index].clone()),
            };
            this.close_overlay(window, cx);
            let Some(found) = picked else {
                return;
            };
            match &found.pick {
                Pick::Table { entry, table } => {
                    let node = Node::Table {
                        entry: *entry,
                        table: *table,
                    };
                    this.pick(node, window, cx);
                }
                Pick::Query(path) => this.open_file(Source::File(path.clone()), window, cx),
                Pick::Scratchpad => this.open_scratchpad(window, cx),
                Pick::Past(command_id) => this
                    .history
                    .update(cx, |history, cx| history.open(*command_id, cx)),
                Pick::Command(action) => window.dispatch_action(action.boxed_clone(), cx),
            }
        });
        self.set_overlay(Overlay::Finder(finder), subscription, previous, cx);
    }

    // They come from the disk, so the palette is open before them
    fn find_commands(&self, finder: &Entity<Finder>, cx: &mut Context<Self>) {
        let history = self.history.read(cx).history().clone();
        let work = cx.background_spawn(async move {
            read_zone();
            history.recent()
        });
        let found_in = finder.downgrade();
        let read = cx.spawn(async move |this, cx| match work.await {
            Ok(commands) => {
                found_in
                    .update(cx, |finder, cx| {
                        let found = commands.into_iter().filter_map(|past| {
                            let label: String =
                                one_line(&past.head?).chars().take(COMMAND_CHARS).collect();
                            Some(Found {
                                icon: Lucide::RotateCcwClock,
                                label: label.into(),
                                detail: clock(past.at).into(),
                                is_production: past.is_production,
                                pick: Pick::Past(past.command_id),
                            })
                        });
                        finder.show_history(found, cx);
                    })
                    .ok();
            }
            Err(error) => {
                // Those listed may be deleted already
                found_in
                    .update(cx, |finder, cx| finder.show_history(std::iter::empty(), cx))
                    .ok();
                this.update(cx, |this, cx| this.show(format!("{error:#}"), cx))
                    .ok();
            }
        });
        finder.update(cx, |finder, _| finder.read_history(read));
    }

    fn order_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(OpenTab::Table(tab)) = self.tabs.get(self.active).cloned() else {
            return;
        };
        let has_columns = tab.read(cx).grid.read(cx).delegate().has_columns();
        if !has_columns {
            return;
        }
        let Some(previous) = self.make_way(window, cx) else {
            return;
        };

        let dialog = cx.new(|cx| ColumnOrder::new(tab, window, cx));
        let subscription = cx.subscribe_in(
            &dialog,
            window,
            |this, _, _: &DialogEvent<()>, window, cx| this.close_overlay(window, cx),
        );
        self.set_overlay(Overlay::Columns(dialog), subscription, previous, cx);
    }

    // Tab indents in the editor, so the keyboard needs another way out of it
    fn next_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_dialog() {
            return;
        }

        let tab = self.tabs.get(self.active).cloned();
        let in_tree = self.left_focus.contains_focused(window, cx);
        let tree_open = self.workbench.read(cx).panels().left.open;
        match tab {
            Some(tab) if in_tree || !tree_open => {
                let moved = !in_tree && tab.focus_result(window, cx);
                if !moved {
                    tab.focus(window, cx);
                }
            }
            Some(tab) if tab.focus_result(window, cx) => {}
            _ if tree_open => self.focus_left(window, cx),
            _ => {}
        }
    }

    fn current_entry(&self, cx: &Context<Self>) -> usize {
        self.tabs
            .get(self.active)
            .and_then(|tab| {
                let connection_id = &tab.connection(cx).connection_id;
                self.entries
                    .iter()
                    .position(|entry| entry.connection.connection_id == *connection_id)
            })
            .or_else(|| {
                self.entries
                    .iter()
                    .position(|entry| matches!(entry.schema, Schema::Loaded { .. }))
            })
            .unwrap_or(0)
    }

    fn new_query(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.entries.len() {
            return;
        }

        self.untitled += 1;
        let title = format!("Query {}", self.untitled);
        self.add_tab(index, title, Source::Untitled, "", window, cx);
    }

    fn add_tab(
        &mut self,
        index: usize,
        title: impl Into<SharedString>,
        source: Source,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry = &self.entries[index];
        let shell = cx.weak_entity();
        let tab = cx.new(|cx| QueryTab::new(title, source, text, entry, shell, window, cx));
        self.push_tab(OpenTab::Query(tab), cx);
        self.activate(self.tabs.len() - 1, window, cx);
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(OpenTab::Table(tab)) = self.tabs.get(index) {
            tab.update(cx, |tab, _| tab.open());
        }
        self.uncover(index, window, cx);
    }

    // The user did not ask for this tab: a table of the last run goes on waiting
    fn uncover(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = index;
        self.save_layout_later(cx);
        // It orders the columns of the tab that was here
        if matches!(self.overlay, Some((Overlay::Columns(_), _))) {
            self.overlay = None;
            self.focus_before = None;
        }
        self.focus_behind(window, cx, Self::focus_tab);
        self.mark_query(cx);
        cx.notify();
    }

    pub fn list_query(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if let Err(place) = self.queries.binary_search(&path) {
            self.queries.insert(place, path);
            self.build_queries(cx);
            cx.notify();
        }
    }

    fn mark_query(&mut self, cx: &mut Context<Self>) {
        let row = self
            .tabs
            .get(self.active)
            .and_then(|tab| match tab.source(cx)? {
                Source::Scratchpad(_) => Some(0),
                Source::File(path) => Some(1 + self.queries.iter().position(|it| it == path)?),
                Source::Untitled => None,
            });
        self.query_tree
            .update(cx, |tree, cx| tree.set_selected_index(row, cx));
        self.mark_table(cx);
    }

    fn mark_table(&mut self, cx: &mut Context<Self>) {
        let Some(OpenTab::Table(tab)) = self.tabs.get(self.active) else {
            return;
        };

        let tab = tab.read(cx);
        let index = self
            .entries
            .iter()
            .position(|entry| entry.connection.connection_id == tab.connection.connection_id);
        let Some(row_id) = index.map(|index| tree::table_row(index, &tab.table)) else {
            return;
        };
        self.tree.update(cx, |tree, cx| {
            let row = tree.index_of(&row_id);
            tree.set_selected_index(row, cx);
        });
    }

    fn close(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        // A new wish to close asks about the export again, a repeated one does not
        let waits = |tab: &&OpenTab| {
            tab.query()
                .is_some_and(|query| query.read(cx).waits_to_close())
        };
        if let Some(tab) = self.tabs.get(index).filter(|tab| !waits(tab)) {
            tab.exporter(cx)
                .update(cx, |exporter, _| exporter.set_agreed(false));
        }
        self.close_on(index, window, cx);
    }

    // Also after a save that the close has waited for
    fn close_on(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index).cloned() else {
            return;
        };
        if tab
            .query()
            .is_some_and(|query| query.read(cx).waits_to_close())
        {
            return;
        }
        if let Some(query) = tab.query().cloned() {
            if query.read(cx).needs_write() {
                query.update(cx, |query, cx| query.save(true, window, cx));
                self.wait_to_close(&query, window, cx);
                return;
            }
            // What the user has asked to save is saved before the question about the rest
            if query.read(cx).is_saving() {
                query.update(cx, |query, _| query.close_after_saves(true));
                self.wait_to_close(&query, window, cx);
                return;
            }
        }
        if !tab.is_dirty(cx) {
            self.remove_tab(index, window, cx);
            return;
        }

        // One question for the text and for the export
        let exporter = tab.exporter(cx);
        let export = exporter.read(cx).writes();
        let detail = export.map(|file| format!("The export to {file} stops."));
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Save {}?", tab.title(cx)),
            detail.as_deref(),
            &[
                PromptButton::ok("Save"),
                PromptButton::new("Discard"),
                PromptButton::cancel("Cancel"),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            this.update_in(cx, |this, window, cx| {
                this.ask_waiting(window, cx);
                let Some(index) = this.tabs.iter().position(|other| *other == tab) else {
                    return;
                };
                if detail.is_some() && matches!(answer, Ok(0 | 1)) {
                    exporter.update(cx, |exporter, _| exporter.set_agreed(true));
                }
                match answer {
                    Ok(0) => {
                        let Some(query) = tab.query().cloned() else {
                            return;
                        };
                        if query.update(cx, |query, cx| query.save(true, window, cx)) {
                            this.wait_to_close(&query, window, cx);
                        } else {
                            this.name_query(query, true, window, cx);
                        }
                    }
                    Ok(1) => this.remove_tab(index, window, cx),
                    _ => {}
                }
            })
            .ok();
        })
        .detach();
    }

    fn ask_tab_export(
        &mut self,
        tab: OpenTab,
        file: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_prompt() {
            return;
        }

        let answer = ask_close("Still exporting. Close anyway?", file, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let closes = answer.await == Some(0);
            this.update_in(cx, |this, window, cx| {
                this.ask_waiting(window, cx);
                let index = this.tabs.iter().position(|other| *other == tab);
                if let Some(index) = index.filter(|_| closes) {
                    tab.exporter(cx)
                        .update(cx, |exporter, _| exporter.set_agreed(true));
                    this.remove_tab(index, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    // The tab closes itself after its save; this asks when the save takes too long
    pub fn wait_to_close(&self, query: &Entity<QueryTab>, window: &Window, cx: &mut Context<Self>) {
        // A closed tab ends its session now, not when the time is up
        let query = query.downgrade();
        cx.spawn_in(window, async move |this, cx| {
            let answer = loop {
                cx.background_executor().timer(CLOSE_PATIENCE).await;
                let asked = this.update_in(cx, |this, window, cx| {
                    let query = query.upgrade()?;
                    let tab = query.read(cx);
                    if !tab.waits_to_close() || !tab.is_saving() {
                        return None;
                    }
                    // A new tab would write the same file, and the older text could land last
                    if tab.is_scratchpad() {
                        query.update(cx, |query, _| query.close_after_saves(false));
                        this.show("The scratchpad is still being saved", cx);
                        return None;
                    }

                    let mut detail = visible(&tab.title);
                    let export = tab.exporter.read(cx).writes();
                    let says_export = export.is_some();
                    if let Some(file) = export {
                        detail = format!("{detail}. The export to {file} stops.");
                    }
                    Some(
                        (!window.has_active_prompt())
                            .then(|| (says_export, ask_close(STILL_SAVING, &detail, window, cx))),
                    )
                });
                match asked {
                    Ok(Some(Some(answer))) => break answer,
                    // Another question is on the screen
                    Ok(Some(None)) => {}
                    _ => return,
                }
            };
            let (says_export, answer) = answer;
            let closes = answer.await == Some(0);
            this.update_in(cx, |this, window, cx| {
                this.ask_waiting(window, cx);
                let Some(query) = query.upgrade() else {
                    return;
                };
                let tab_id = query.entity_id();
                let is_saving = query.read(cx).is_saving();
                query.update(cx, |query, _| query.close_after_saves(false));
                if closes && says_export {
                    let exporter = query.read(cx).exporter.clone();
                    exporter.update(cx, |exporter, _| exporter.set_agreed(true));
                }
                let index = this.tabs.iter().position(|tab| tab.entity_id() == tab_id);
                match index.filter(|_| closes) {
                    Some(index) if is_saving => this.remove_tab(index, window, cx),
                    // It has landed or failed in the meantime
                    Some(index) => this.close_on(index, window, cx),
                    None => {}
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn close_tab(&mut self, tab_id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.tabs.iter().position(|tab| tab.entity_id() == tab_id);
        if let Some(index) = index {
            self.close_on(index, window, cx);
        }
    }

    // The one place a single tab goes: its export stops here, and never without the user knowing
    fn remove_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.tabs[index].clone();
        let exporter = tab.exporter(cx);
        if let Some(file) = exporter.read(cx).unagreed() {
            self.ask_tab_export(tab, &file, window, cx);
            return;
        }
        exporter.update(cx, Exporter::stop);
        self.tabs.remove(index);
        let next = if index < self.active || self.active == self.tabs.len() {
            self.active.saturating_sub(1)
        } else {
            self.active
        };
        self.uncover(next, window, cx);
    }

    fn move_tab(&mut self, tab_id: EntityId, to: usize, cx: &mut Context<Self>) {
        let Some(from) = self.tabs.iter().position(|tab| tab.entity_id() == tab_id) else {
            return;
        };
        let active_id = self.tabs[self.active].entity_id();

        let tab = self.tabs.remove(from);
        self.tabs.insert(to.min(self.tabs.len()), tab);
        self.active = self
            .tabs
            .iter()
            .position(|tab| tab.entity_id() == active_id)
            .unwrap_or(0);
        self.save_layout_later(cx);
        cx.notify();
    }

    fn close_tables(&mut self, connection_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.tabs.get(self.active).cloned();
        self.tabs.retain(|tab| match tab {
            OpenTab::Table(tab) => {
                let tab = tab.read(cx);
                tab.connection.connection_id != connection_id
                    || tab.exporter.read(cx).unagreed().is_some()
            }
            OpenTab::Query(_) => true,
        });
        let place = self
            .tabs
            .iter()
            .position(|tab| Some(tab) == active.as_ref());
        let last = self.tabs.len().saturating_sub(1);
        self.uncover(place.unwrap_or(self.active.min(last)), window, cx);

        // An export that began after the question still asks
        let left = self.tabs.iter().position(|tab| {
            matches!(tab, OpenTab::Table(_)) && tab.connection(cx).connection_id == connection_id
        });
        if let Some(index) = left {
            self.remove_tab(index, window, cx);
        }
    }

    // A tab with unsaved text stays: closing many at once must not lose any
    fn keep_tabs(
        &mut self,
        range: Range<usize>,
        active: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(kept) = self
            .tabs
            .get(range.start + active.min(range.len() - 1))
            .cloned()
        else {
            return;
        };
        let exports = |tab: &OpenTab, cx: &App| tab.exporter(cx).read(cx).writes().is_some();
        let writes: Vec<OpenTab> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(place, tab)| {
                !range.contains(place) && tab.needs_write(cx) && !exports(tab, cx)
            })
            .map(|(_, tab)| tab.clone())
            .collect();
        let mut place = 0;
        self.tabs.retain(|tab| {
            let stays = range.contains(&place)
                || tab.is_dirty(cx)
                || writes.contains(tab)
                || exports(tab, cx);
            place += 1;
            stays
        });
        let active = self.tabs.iter().position(|tab| *tab == kept).unwrap_or(0);
        self.uncover(active, window, cx);
        // Each closes once its text is on the disk
        for tab in writes.iter().filter_map(OpenTab::query) {
            tab.update(cx, |tab, cx| tab.save(true, window, cx));
            self.wait_to_close(tab, window, cx);
        }
    }

    fn tree(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let palette = *cx.global::<Palette>();
        let has_project = self.home.is_some();
        let filter = self.filter.as_ref().map(|filter| {
            div().key_context("TreeFilter").flex_none().p(px(6.)).child(
                text_input(filter).prefix(
                    Icon::new(IconName::Search)
                        .size(px(14.))
                        .text_color(palette.faint),
                ),
            )
        });
        let databases = v_flex()
            .flex_1()
            .min_h_0()
            .child(
                panel_head(cx)
                    .child(heading("Databases"))
                    .child(div().flex_1())
                    .child(
                        icon_button("filter", IconName::Search, self.filter.is_some(), cx)
                            .tooltip("Filter")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_filter(window, cx)),
                            ),
                    )
                    .child(
                        icon_button("refresh", IconName::RefreshCw, false, cx)
                            .tooltip("Refresh")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.refresh_all(window, cx)),
                            ),
                    )
                    .when(has_project, |head| {
                        head.child(
                            icon_button("new-connection", IconName::Plus, false, cx)
                                .tooltip("New connection")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_form(None, window, cx)
                                })),
                        )
                    }),
            )
            .children(filter)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .on_action(cx.listener(|this, _: &OpenRow, window, cx| {
                        this.open_row(false, window, cx);
                    }))
                    .child(self.rows(&self.tree, &self.rows, cx)),
            );
        let queries_height = (self.queries.len() + 1) as f32 * ROW_HEIGHT + 6.;
        let queries = has_project.then(|| {
            v_flex()
                .flex_none()
                .border_t_1()
                .border_color(palette.line)
                .child(
                    panel_head(cx)
                        .border_b_0()
                        .child(heading("Queries"))
                        .child(div().flex_1())
                        .child(
                            icon_button("new-query-file", IconName::Plus, false, cx)
                                .tooltip("New query")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.new_query(this.current_entry(cx), window, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .h(px(queries_height.min(QUERIES_MAX_HEIGHT)))
                        .on_action(cx.listener(|this, _: &OpenRow, window, cx| {
                            this.open_row(true, window, cx);
                        }))
                        .child(self.rows(&self.query_tree, &self.query_rows, cx)),
                )
        });

        v_flex().size_full().child(databases).children(queries)
    }

    fn refresh_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for index in 0..self.entries.len() {
            if matches!(
                self.entries[index].schema,
                Schema::Loaded { .. } | Schema::Failed(_)
            ) {
                self.refresh_again(index, window, cx);
            }
        }

        let Some(home) = &self.home else {
            return;
        };
        let project = home.project.clone();
        let work = cx.background_spawn(async move {
            project
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .queries()
        });
        cx.spawn(async move |this, cx| {
            let queries = work.await;
            this.update(cx, |this, cx| match queries {
                Ok(queries) => {
                    this.queries = queries;
                    this.build_queries(cx);
                    cx.notify();
                }
                Err(error) => this.show(format!("{error:#}"), cx),
            })
            .ok();
        })
        .detach();
    }

    fn rows(
        &self,
        tree: &Entity<TreeState>,
        rows: &Rc<TreeRows>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let rows = rows.clone();
        let menu_rows = rows.clone();
        let shell = cx.weak_entity();
        let menu_shell = cx.weak_entity();
        let has_project = self.home.is_some();
        let connection_ids: Rc<[String]> = self
            .entries
            .iter()
            .map(|entry| entry.connection.connection_id.clone())
            .collect();

        let focus = tree.focus_handle(cx);
        kit_tree(tree, move |index, entry, is_selected, window, cx| {
            let Some(row) = rows.get(&entry.item().id) else {
                return ListItem::new(index);
            };
            let has_focus =
                is_selected && focus.is_focused(window) && window.last_input_was_keyboard();
            let item = tree::row(index, entry, row, has_focus, cx);
            if entry.is_folder() {
                return item;
            }

            let node = row.node;
            let shell = shell.clone();
            item.on_click(move |_, window, cx| {
                shell
                    .update(cx, |shell, cx| shell.pick(node, window, cx))
                    .ok();
            })
        })
        .context_menu(move |_, entry, menu, _, _| {
            let Some(row) = menu_rows.get(&entry.item().id) else {
                return menu;
            };
            let node = row.node;
            let name = row.name.to_string();
            let item = |label: &'static str, run: Act| {
                let shell = menu_shell.clone();
                menu_item(label).on_click(move |_, window, cx| {
                    shell
                        .update(cx, |shell, cx| run(shell, node, window, cx))
                        .ok();
                })
            };
            let connection_item = |label: &'static str, run: ActOnConnection| {
                let shell = menu_shell.clone();
                let connection_id = match node {
                    Node::Connection(index) => connection_ids.get(index).cloned(),
                    _ => None,
                };
                menu_item(label).on_click(move |_, window, cx| {
                    shell
                        .update(cx, |shell, cx| {
                            let index = shell.index_of(connection_id.as_deref()?)?;
                            run(shell, index, window, cx);
                            Some(())
                        })
                        .ok();
                })
            };
            let copy = |label: &'static str| {
                let name = name.clone();
                menu_item(label).on_click(move |_, _, cx| {
                    copy_text(name.clone(), cx);
                })
            };

            match node {
                Node::Connection(_) => menu
                    .item(connection_item("New query", Self::new_query))
                    .item(
                        connection_item("Edit…", |shell, index, window, cx| {
                            shell.open_form(Some(index), window, cx);
                        })
                        .disabled(!has_project),
                    )
                    .item(connection_item("Refresh", Self::refresh_again))
                    .separator()
                    .item(copy("Copy name"))
                    .separator()
                    .item(
                        connection_item("Remove…", Self::remove_connection).disabled(!has_project),
                    ),
                Node::Table { .. } => menu
                    .item(item("Open rows", Self::pick))
                    .item(item("Open as query", Self::query_table))
                    .separator()
                    .item(copy("Copy name")),
                Node::Query(_) => menu
                    .item(item("Open", Self::pick))
                    .separator()
                    .item(copy("Copy name")),
                Node::Scratchpad => menu.item(item("Open", Self::pick)),
                Node::Schema | Node::Object => menu.item(copy("Copy name")),
                Node::Group => menu,
                Node::Note(_) => menu.item(copy("Copy message")),
            }
        })
    }

    fn start_screen(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let action = |id: &'static str, icon: Lucide, label: &'static str| {
            normal(Button::new(id)).ghost().icon(icon).label(label)
        };

        h_flex().size_full().justify_center().child(
            v_flex()
                .items_start()
                .gap(px(4.))
                .child(
                    action("start-connection", Lucide::Plus, "New connection").on_click(
                        cx.listener(|this, _, window, cx| this.open_form(None, window, cx)),
                    ),
                )
                .child(
                    action("start-sqlite", Lucide::Database, "Open SQLite file…")
                        .on_click(cx.listener(|this, _, window, cx| this.open_sqlite(window, cx))),
                )
                .child(
                    action("start-address", Lucide::Link2, "Paste URL").on_click(
                        cx.listener(|this, _, window, cx| this.paste_address(window, cx)),
                    ),
                ),
        )
    }

    fn open_settings(&self, cx: &mut Context<Self>) {
        let project = self.home.as_ref().map(|home| OpenProject {
            name: self.name.clone(),
            project: home.project.clone(),
            settings: self.settings.clone(),
            saves: self.saves.clone(),
        });
        settings_window::open(project, cx);
    }

    fn title(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let current = self.home.as_ref().map(|home| &home.root);
        let home_dir = std::env::home_dir();
        let projects = self
            .projects
            .iter()
            .map(|known| ProjectRow {
                icon: Lucide::Folder,
                label: visible(&file_title(&known.root)).into(),
                detail: Some(visible(&shown_path(&known.root, home_dir.as_deref())).into()),
                is_current: Some(&known.root) == current,
            })
            .collect();
        let switcher = project_popover(
            picker("project", self.name.clone(), cx).font_weight(gpui_kit::FontWeight::SEMIBOLD),
            &self.project_menu,
            projects,
            cx,
        );

        let bar = title_bar(cx).when(!cfg!(target_os = "macos"), |bar| bar.pl(px(8.)));
        bar.child(
            h_flex()
                .size_full()
                .pr(px(10.))
                .gap(px(2.))
                .child(switcher)
                .when(self.home.is_none(), |bar| {
                    bar.children(self.kind_menu(cx)).child(
                        text_button("save-to-project", "Save to project…", cx).on_click(
                            cx.listener(|this, _, window, cx| this.choose_project(window, cx)),
                        ),
                    )
                })
                .child(div().flex_1())
                .child(
                    icon_button("finder", IconName::Search, false, cx)
                        .tooltip_with_action("Command palette", &OpenFinder, None)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_finder(true, window, cx);
                        })),
                )
                .child(
                    icon_button("settings", Lucide::Settings, false, cx)
                        .tooltip_with_action("Settings", &OpenSettings, None)
                        .on_click(cx.listener(|this, _, _, cx| this.open_settings(cx))),
                )
                .child(window_controls(window, cx)),
        )
    }

    fn kind_menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let current = self.entries.first()?.connection.kind;
        let shell = cx.weak_entity();

        Some(
            picker("kind", kind_label(current), cx).dropdown_menu(move |menu, _, _| {
                let kinds = [
                    ConnectionKind::Local,
                    ConnectionKind::Staging,
                    ConnectionKind::Production,
                ];
                kinds.into_iter().fold(menu, |menu, kind| {
                    let shell = shell.clone();
                    menu.item(
                        menu_item(kind_label(kind))
                            .checked(kind == current)
                            .on_click(move |_, window, cx| {
                                shell
                                    .update(cx, |shell, cx| shell.choose_kind(kind, window, cx))
                                    .ok();
                            }),
                    )
                })
            }),
        )
    }

    fn status(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let left_open = self.workbench.read(cx).panels().left.open;
        let is_shown = |left| left_open && self.left == left;
        let active = self.tabs.get(self.active);
        let newer = cx.try_global::<Updates>().and_then(Updates::newer);
        let has_session = self
            .entries
            .iter()
            .any(|entry| matches!(entry.schema, Schema::Loaded { .. }));

        status_bar(cx)
            .child(
                icon_button(
                    "toggle-tree",
                    Lucide::Database,
                    is_shown(LeftPanel::Databases),
                    cx,
                )
                .tooltip_with_action("Databases", &ToggleTree, None)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_left(LeftPanel::Databases, window, cx);
                })),
            )
            .child(
                icon_button(
                    "toggle-history",
                    Lucide::RotateCcwClock,
                    is_shown(LeftPanel::History),
                    cx,
                )
                .tooltip_with_action("History", &ToggleHistory, None)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_left(LeftPanel::History, window, cx);
                })),
            )
            .children(active.map(|tab| {
                let connection = tab.connection(cx);
                let is_production = connection.kind == ConnectionKind::Production;
                h_flex()
                    .px(px(6.))
                    .gap(px(6.))
                    .when(is_production, |row| {
                        row.child(tree::production_dot(palette))
                    })
                    .child(tree::engine_badge(connection.target.engine(), cx))
                    .child(connection.shown_name())
            }))
            .children(
                active
                    .filter(|tab| tab.access(cx) == Access::ReadOnly)
                    .map(|_| {
                        small(Button::new("status-read-only"))
                            .ghost()
                            .accessibility_label("Read-only")
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .text_size(SMALL_TEXT)
                                    .text_color(palette.muted)
                                    .child(Icon::new(Lucide::Lock).size(px(14.)))
                                    .child("Read-only"),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_write_access(window, cx);
                            }))
                    }),
            )
            .when(active.is_none() && !has_session, |bar| {
                bar.child(div().px(px(6.)).child("No connection"))
            })
            .child(div().flex_1())
            .children(
                active
                    .into_iter()
                    .flat_map(|tab| tab.status(cx))
                    .map(|text| div().px(px(6.)).child(text)),
            )
            .children(newer.map(|version| {
                small(Button::new("update"))
                    .link()
                    .label(format!("unidb {version} is out"))
                    .on_click(|_, _, cx| {
                        let page = cx.try_global::<Updates>().and_then(Updates::page);
                        if let Some(page) = page {
                            cx.open_url(&page);
                        }
                    })
            }))
    }

    // A query can be let to write on its own, a table only with its whole connection
    fn open_write_access(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.get(self.active) {
            Some(OpenTab::Query(tab)) => {
                tab.update(cx, |tab, cx| tab.open_unlock(true, window, cx));
            }
            Some(OpenTab::Table(_)) if self.home.is_some() => {
                self.open_form(Some(self.current_entry(cx)), window, cx);
            }
            // A database opened by its address has no form, and only a query can write to it
            Some(OpenTab::Table(_)) => {
                self.new_query(self.current_entry(cx), window, cx);
                self.open_write_access(window, cx);
            }
            None => {}
        }
    }

    fn tab_strip(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs: Vec<Tab> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let dragged = DraggedTab {
                    tab_id: tab.entity_id(),
                    title: tab.title(cx),
                };
                let is_production = tab.connection(cx).kind == ConnectionKind::Production;
                let is_dirty = tab.is_dirty(cx);
                let icon = tab.icon(cx);

                let is_active = index == self.active;
                let group: SharedString = format!("tab-{index}").into();
                let close = icon_button(("close-tab", index), IconName::Close, false, cx)
                    .size(px(18.))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close(index, window, cx);
                    }));

                Tab::new()
                    .aria_label(dragged.title.clone())
                    .group(group.clone())
                    // Takes back the padding the kit puts between the icon, the name and the cross
                    .child(
                        div()
                            .mx(px(-10.))
                            .min_w_0()
                            .truncate()
                            .text_base()
                            .child(dragged.title.clone()),
                    )
                    .prefix(
                        h_flex()
                            .pl(px(10.))
                            .gap(px(6.))
                            .when(is_production, |prefix| {
                                prefix.child(tree::production_dot(palette))
                            })
                            .child(Icon::new(icon).size(px(14.)).text_color(palette.faint)),
                    )
                    .suffix(
                        h_flex()
                            .h_full()
                            .pr(px(6.))
                            .child(
                                div()
                                    .relative()
                                    .size(px(18.))
                                    .when(is_dirty, |place| {
                                        place.child(
                                            div()
                                                .absolute()
                                                .inset(px(5.5))
                                                .rounded_full()
                                                .bg(palette.text)
                                                .group_hover(group.clone(), |dot| dot.invisible()),
                                        )
                                    })
                                    .child(
                                        div()
                                            .when(!is_active || is_dirty, |cross| {
                                                cross
                                                    .invisible()
                                                    .group_hover(group, |cross| cross.visible())
                                            })
                                            .child(close),
                                    ),
                            )
                            .when(!is_active && index + 1 != self.active, |suffix| {
                                suffix.child(
                                    div()
                                        .absolute()
                                        .right_0()
                                        .top_0()
                                        .h_full()
                                        .w(px(1.))
                                        .bg(palette.line),
                                )
                            }),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, window, cx| this.close(index, window, cx)),
                    )
                    .on_drag(dragged, |dragged, _, _, cx| {
                        cx.stop_propagation();
                        cx.new(|_| dragged.clone())
                    })
                    .drag_over::<DraggedTab>(move |style, _, _, _| style.bg(palette.hover))
                    .on_drop(cx.listener(move |this, dragged: &DraggedTab, _, cx| {
                        this.move_tab(dragged.tab_id, index, cx);
                    }))
            })
            .collect();
        let shell = cx.weak_entity();
        let count = self.tabs.len();

        TabBar::new("tabs")
            .max_width(px(220.))
            .children(tabs)
            .selected_index(self.active)
            .on_click(cx.listener(|this, index: &usize, window, cx| {
                this.activate(*index, window, cx);
            }))
            .context_menu(move |index, menu, _, _| {
                let keep = |label: &'static str, range: Range<usize>, active: usize| {
                    let shell = shell.clone();
                    menu_item(label).disabled(range.len() == count).on_click(
                        move |_, window, cx| {
                            shell
                                .update(cx, |shell, cx| {
                                    shell.keep_tabs(range.clone(), active, window, cx);
                                })
                                .ok();
                        },
                    )
                };
                let close = shell.clone();
                menu.item(menu_item("Close").on_click(move |_, window, cx| {
                    close
                        .update(cx, |shell, cx| shell.close(index, window, cx))
                        .ok();
                }))
                .item(keep("Close others", index..index + 1, 0))
                .item(keep("Close to the right", 0..index + 1, index))
            })
            // The bar draws the space after the tabs only when it has a suffix
            .suffix(div())
            .last_empty_space(
                div()
                    .id("after-tabs")
                    .h_full()
                    .flex_grow_1()
                    .min_w(px(40.))
                    .flex()
                    .items_center()
                    .px(px(4.))
                    .drag_over::<DraggedTab>(move |style, _, _, _| style.bg(palette.hover))
                    .on_drop(cx.listener(|this, dragged: &DraggedTab, _, cx| {
                        this.move_tab(dragged.tab_id, usize::MAX, cx);
                    }))
                    .child(
                        icon_button("new-query", IconName::Plus, false, cx)
                            .tooltip_with_action("New query", &NewQuery, None)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.new_query(this.current_entry(cx), window, cx);
                            })),
                    ),
            )
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(stats) = &self.frame_stats {
            stats.borrow_mut().begin();
        }

        let palette = *cx.global::<Palette>();
        let active = self.tabs.get(self.active).cloned();
        let center = v_flex()
            .size_full()
            .when(!self.tabs.is_empty(), |center| {
                center.child(self.tab_strip(palette, cx))
            })
            .children(self.message.clone().map(|message| {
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
                            .child(message),
                    )
                    .child(
                        icon_button("close-message", IconName::Close, false, cx).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.message = None;
                                cx.notify();
                            }),
                        ),
                    )
            }))
            .child(match &active {
                Some(tab) => div()
                    .flex_1()
                    .min_h_0()
                    .child(tab.view())
                    .into_any_element(),
                None if self.entries.is_empty() => self.start_screen(cx).into_any_element(),
                None => empty_state("No open queries", cx).into_any_element(),
            });
        let status = self.status(palette, cx);
        let title = self.title(window, cx);
        let bottom_max = window.viewport_size().height;
        let left = match self.left {
            LeftPanel::Databases => self.tree(cx).into_any_element(),
            LeftPanel::History => self.history.clone().into_any_element(),
        };
        let left = div().track_focus(&self.left_focus).size_full().child(left);
        let is_value_apart = matches!(self.overlay, Some((Overlay::Value(_), _)));
        let overlay: Option<(AnyView, bool)> =
            self.overlay.as_ref().map(|(overlay, _)| match overlay {
                Overlay::Form(view) => (view.clone().into(), true),
                Overlay::SaveAs(view) => (view.clone().into(), true),
                Overlay::Columns(view) => (view.clone().into(), true),
                Overlay::Changed(view) => (view.clone().into(), true),
                Overlay::SignIn(view) => (view.clone().into(), true),
                Overlay::Value(view) => (view.clone().into(), true),
                Overlay::Finder(view) => (view.clone().into(), false),
            });

        v_flex()
            .size_full()
            .relative()
            .track_focus(&self.focus)
            .key_context("Shell")
            // The text fields of the kit write the clipboard on their own
            .capture_action(|_: &Copy, _, cx| {
                Claim::new(cx);
            })
            .capture_action(|_: &Cut, _, cx| {
                Claim::new(cx);
            })
            .on_action(|_: &Copy, window, cx| {
                if TextSelection::selected_text(window, cx).trim().is_empty() {
                    Claim::give_back(cx);
                }
                cx.propagate();
            })
            .bg(palette.bg)
            .text_color(palette.text)
            .font_family(cx.theme().font_family.clone())
            .on_action(cx.listener(|this, _: &NewQuery, window, cx| {
                this.new_query(this.current_entry(cx), window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveQuery, window, cx| this.save_query(window, cx)))
            .on_action(cx.listener(|this, _: &OpenFinder, window, cx| {
                this.open_finder(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GoToObject, window, cx| {
                this.open_finder(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenScratchpad, window, cx| {
                this.open_scratchpad(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewConnection, window, cx| {
                this.open_form(None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| this.open_settings(cx)))
            .on_action(cx.listener(|this, _: &NewProject, _, cx| this.new_project(cx)))
            .on_action(cx.listener(|this, _: &OpenFolder, window, cx| {
                this.open_folder(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FilterTree, window, cx| {
                this.toggle_filter(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                if this.may_close(window, cx) {
                    window.remove_window();
                }
            }))
            .on_action(
                cx.listener(|this, _: &CloseTab, window, cx| this.close(this.active, window, cx)),
            )
            .on_action(cx.listener(|this, _: &StopStatement, _, cx| {
                if let Some(tab) = this.tabs.get(this.active) {
                    tab.stop(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OrderColumns, window, cx| {
                this.order_columns(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextPane, window, cx| this.next_pane(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleTree, window, cx| {
                this.toggle_left(LeftPanel::Databases, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleHistory, window, cx| {
                this.toggle_left(LeftPanel::History, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleValue, window, cx| {
                this.toggle_value(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowValue, window, cx| {
                this.show_value(window, cx);
            }))
            .child(title)
            .child(
                div().flex_1().min_h_0().child(workbench(
                    &self.workbench,
                    left,
                    center,
                    div(),
                    div()
                        .track_focus(&self.value_focus)
                        .size_full()
                        // One view has one place: the dialog has it for as long as it is open
                        .when(!is_value_apart, |side| side.child(self.value_panel.clone())),
                    bottom_max,
                    cx,
                )),
            )
            .child(status)
            .children(overlay.map(|(view, is_dialog)| {
                h_flex()
                    .absolute()
                    .inset_0()
                    .items_start()
                    .when(is_dialog, |layer| {
                        layer.justify_center().items_center().p(px(16.)).occlude()
                    })
                    .child(view)
            }))
            .children(self.question.as_ref().map(|question| {
                h_flex()
                    .absolute()
                    .inset_0()
                    .justify_center()
                    .items_center()
                    .p(px(16.))
                    .occlude()
                    .child(question.dialog.clone())
            }))
            .when_some(self.frame_stats.clone(), |root, stats| {
                root.child(
                    canvas(|_, _, _| {}, move |_, _, _, _| stats.borrow_mut().end())
                        .absolute()
                        .size_0(),
                )
            })
    }
}

fn kind_label(kind: ConnectionKind) -> &'static str {
    match kind {
        ConnectionKind::Local => "Local",
        ConnectionKind::Staging => "Staging",
        ConnectionKind::Production => "Production",
    }
}

fn shown_path(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    let path = match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    };

    // The list shortens the name and not the path, so a long path would leave no name
    let chars = path.chars().count();
    if chars <= PATH_CHARS {
        return path;
    }
    let end: String = path.chars().skip(chars - PATH_CHARS + 1).collect();
    format!("…{end}")
}

fn ask_close(
    question: &str,
    what: &str,
    window: &mut Window,
    cx: &mut App,
) -> impl Future<Output = Option<usize>> + use<> {
    let answer = window.prompt(
        PromptLevel::Warning,
        question,
        Some(what),
        &[PromptButton::ok("Close"), PromptButton::cancel("Cancel")],
        cx,
    );

    answer.map(Result::ok)
}
