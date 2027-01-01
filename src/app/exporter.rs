use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use directories::UserDirs;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, IconName, h_flex, v_flex};
use gpui_kit::{
    Anchor, App, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, IntoElement,
    ParentElement as _, SharedString, Styled as _, Task, Window, div, px,
};
use rever_ui::{Palette, icon_button};

use super::Runtime;
use super::clipboard::Claim;
use super::controls::{form_row, normal, segments, small, text_input};
use super::preferences::Preferences;
use super::query_tab::{CLOCK, open};
use super::result::count;
use super::saves::{Save, Saves};
use crate::catalog::{Fill, TableColumn};
use crate::db::{Access, Column, Engine, Row};
use crate::export::{Export, Format, Options, Progress, Source};
use crate::project::Connection;
use crate::secrets::Login;
use crate::settings::{self, Setting};
use crate::text::line;
use crate::visible::visible;

const MESSAGE_CHARS: usize = 2_000;
const NAME_CHARS: usize = 60;
pub const NOTHING_MARKED: &str = "No rows are selected";
// A short export shows no progress, which would only flash
const SHOWN_AFTER: Duration = Duration::from_millis(300);
const DONE_FOR: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Filtered,
    Loaded,
    Marked,
}

impl Scope {
    fn label(self) -> &'static str {
        match self {
            Self::Filtered => "Filtered",
            Self::Loaded => "Loaded",
            Self::Marked => "Selected",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Goal {
    File,
    Clipboard,
}

// The owner answers with `start`
pub struct Asked {
    pub goal: Goal,
    pub scope: Scope,
}

// The server has taken the session of an export
pub struct Answered;

pub enum Wanted {
    Rows(Vec<Arc<Row>>),
    // Every row of the filter, read again through a connection of its own
    Table {
        connection: Box<Connection>,
        login: Login,
        sql: String,
    },
}

pub type Marked = (Vec<Column>, Vec<usize>, Vec<Arc<Row>>);

// Work on another thread does not end with the task that waits for it
struct StopOnDrop(Arc<Progress>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

enum Place {
    // A window that closes waits until the file is written or gone
    File(PathBuf, Save),
    Clipboard,
}

// Taken whole at the click: the tab can get another connection or table before the work starts
struct Job {
    options: Options,
    engine: Engine,
    table: String,
    columns: Vec<Column>,
    order: Vec<usize>,
    wanted: Wanted,
}

struct Running {
    // None for the clipboard
    file: Option<SharedString>,
    // The user has said that closing may stop it
    is_agreed: bool,
    since: Instant,
    progress: Arc<Progress>,
    _task: Task<()>,
    _clock: Task<()>,
}

pub struct Exporter {
    pub engine: Engine,
    // What the rows are called in SQL and in the name of the file
    pub name: String,
    // The columns an insert may not name
    computed: Vec<String>,
    has_identity: bool,
    scopes: &'static [Scope],
    scope: Scope,
    format: Format,
    has_header: bool,
    null_text: Entity<InputState>,
    is_open: bool,
    save_focus: FocusHandle,
    trap: FocusHandle,
    saves: Saves,
    running: Option<Running>,
    done: Option<SharedString>,
    failure: Option<SharedString>,
    _place: Option<Task<()>>,
    _copy: Option<Task<()>>,
    _done: Option<Task<()>>,
}

impl EventEmitter<Asked> for Exporter {}
impl EventEmitter<Answered> for Exporter {}

impl Exporter {
    pub fn new(
        engine: Engine,
        name: String,
        scopes: &'static [Scope],
        saves: Saves,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let null_text = cx.new(|cx| InputState::new(window, cx).placeholder("empty"));
        cx.subscribe(&null_text, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.ask(Goal::File, cx);
            }
        })
        .detach();

        Self {
            engine,
            name,
            computed: Vec::new(),
            has_identity: false,
            scopes,
            scope: scopes[0],
            format: Format::Csv,
            has_header: true,
            null_text,
            is_open: false,
            save_focus: cx.focus_handle(),
            trap: cx.focus_handle(),
            saves,
            running: None,
            done: None,
            failure: None,
            _place: None,
            _copy: None,
            _done: None,
        }
    }

    pub fn know(&mut self, columns: &[TableColumn]) {
        self.computed = columns
            .iter()
            .filter(|column| column.fill == Fill::Computed)
            .map(|column| column.name.clone())
            .collect();
        self.has_identity = columns.iter().any(|column| column.fill == Fill::Identity);
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.is_open {
            self.is_open = false;
            cx.notify();
        }
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        self.running = None;
        cx.notify();
    }

    // The system's dialog can not be closed from here: dropping the wait discards its answer
    fn cancel_place(&mut self, cx: &mut Context<Self>) {
        self._place = None;
        cx.notify();
    }

    // The name of the file that is being written, as a question shows it. The server can name it
    pub fn writes(&self) -> Option<SharedString> {
        let file = self.running.as_ref()?.file.as_ref()?;
        Some(visible(file).into())
    }

    // The file a close would lose without the user knowing
    pub fn unagreed(&self) -> Option<SharedString> {
        let is_agreed = self.running.as_ref()?.is_agreed;
        self.writes().filter(|_| !is_agreed)
    }

    pub fn set_agreed(&mut self, is_agreed: bool) {
        if let Some(running) = &mut self.running {
            running.is_agreed = is_agreed;
        }
    }

    pub fn fail(&mut self, message: &str, cx: &mut Context<Self>) {
        let message: String = message.chars().take(MESSAGE_CHARS).collect();
        self.failure = Some(message.into());
        cx.notify();
    }

    // The system asks for a path, or the rows are being written
    fn is_busy(&self) -> bool {
        self._place.is_some() || self.running.is_some()
    }

    fn ask(&mut self, goal: Goal, cx: &mut Context<Self>) {
        if self.is_busy() {
            return;
        }

        self.close(cx);
        cx.emit(Asked {
            goal,
            scope: self.scope,
        });
    }

    fn options(&self, cx: &App) -> Options {
        Options {
            format: self.format,
            has_header: self.has_header,
            null_text: self.null_text.read(cx).value().to_string(),
            overrides_identity: false,
        }
    }

    fn job(
        &self,
        mut options: Options,
        columns: Vec<Column>,
        mut order: Vec<usize>,
        wanted: Wanted,
    ) -> Result<Job> {
        if options.format == Format::Sql {
            options.overrides_identity = self.has_identity;
            order.retain(|place| !self.computed.contains(&columns[*place].name));
            if order.is_empty() {
                bail!("The server computes these columns, so no SQL can insert them");
            }
        }

        Ok(Job {
            options,
            engine: self.engine,
            table: self.name.clone(),
            columns,
            order,
            wanted,
        })
    }

    // The rows are those at the moment of the click, whatever the dialog of the system takes
    pub fn start(
        &mut self,
        goal: Goal,
        columns: Vec<Column>,
        order: Vec<usize>,
        wanted: Wanted,
        cx: &mut Context<Self>,
    ) {
        let job = match self.job(self.options(cx), columns, order, wanted) {
            Ok(job) => job,
            Err(error) => return self.fail(&error.to_string(), cx),
        };
        if goal == Goal::Clipboard {
            self.run(Place::Clipboard, job, cx);
            return;
        }

        let name = format!("{}.{}", file_stem(&self.name), self.format.extension());
        let folder = save_folder(cx);
        self._place = Some(cx.spawn(async move |this, cx| {
            let folder = folder.await.unwrap_or_default();
            let answer = cx.update(|cx| cx.prompt_for_new_path(&folder, Some(&name)));
            let answer = answer.await;
            this.update(cx, |this, cx| {
                this._place = None;
                match answer {
                    Ok(Ok(Some(path))) => {
                        let save = this.saves.start(file_name(&path));
                        this.run(Place::File(path, save), job, cx);
                    }
                    Ok(Err(error)) => this.fail(&format!("{error:#}"), cx),
                    Ok(Ok(None)) | Err(_) => cx.notify(),
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn run(&mut self, place: Place, job: Job, cx: &mut Context<Self>) {
        let progress = Arc::new(Progress::default());
        let (verb, file) = match &place {
            Place::File(path, _) => ("saved", Some(file_name(path))),
            Place::Clipboard => ("copied", None),
        };
        let claim = matches!(place, Place::Clipboard).then(|| Claim::new(cx));
        // Told at once: the rest can be stopped or fail
        let (exporter, mut told) = (cx.weak_entity(), cx.to_async());
        let opened = move || {
            exporter.update(&mut told, |_, cx| cx.emit(Answered)).ok();
        };
        let work = work(place, job, progress.clone(), opened, cx);
        let task = cx.spawn({
            let progress = progress.clone();
            async move |this, cx| {
                let result = work.await;
                this.update(cx, |this, cx| {
                    this.running = None;
                    match result {
                        Ok(text) => {
                            let is_there = match claim.zip(text) {
                                Some((claim, text)) => claim.fulfil(text, cx),
                                None => true,
                            };
                            if is_there {
                                this.finished(format!("{} {verb}", count(progress.rows())), cx);
                            }
                            cx.notify();
                        }
                        Err(error) => this.fail(&format!("{error:#}"), cx),
                    }
                })
                .ok();
            }
        });
        let clock = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CLOCK).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        });

        self.done = None;
        self.failure = None;
        self.running = Some(Running {
            file,
            is_agreed: false,
            since: Instant::now(),
            progress,
            _task: task,
            _clock: clock,
        });
        cx.notify();
    }

    fn finished(&mut self, text: String, cx: &mut Context<Self>) {
        self.done = Some(text.into());
        self._done = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DONE_FOR).await;
            this.update(cx, |this, cx| {
                this.done = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    // Beside an export that still runs
    pub fn copy(&mut self, options: Options, marked: Marked, cx: &mut Context<Self>) {
        let (columns, order, rows) = marked;
        let is_header_wanted = options.format == Format::Tabs && options.has_header;
        if order.is_empty() || (rows.is_empty() && !is_header_wanted) {
            return;
        }

        let progress = Arc::new(Progress::default());
        let job = match self.job(options, columns, order, Wanted::Rows(rows)) {
            Ok(job) => job,
            Err(error) => return self.fail(&error.to_string(), cx),
        };
        let claim = Claim::new(cx);
        let work = work(Place::Clipboard, job, progress, || {}, cx);
        self.failure = None;
        self._copy = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| match result {
                Ok(text) => {
                    claim.fulfil(text.unwrap_or_default(), cx);
                }
                Err(error) => this.fail(&format!("{error:#}"), cx),
            })
            .ok();
        }));
        cx.notify();
    }

    pub fn status(&self, cx: &mut Context<Self>) -> Div {
        let palette = *cx.global::<Palette>();
        let running = self
            .running
            .as_ref()
            .filter(|running| running.since.elapsed() >= SHOWN_AFTER);
        let note = running
            .map(|running| count(running.progress.rows()).into())
            .or_else(|| self.done.clone());
        let stop = running.map(|_| {
            small(Button::new("stop-export"))
                .icon(Lucide::Square)
                .label("Stop")
                .accessibility_label("Stop export")
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
        });

        let cancel = self._place.as_ref().map(|_| {
            small(Button::new("cancel-export"))
                .icon(IconName::Close)
                .label("Cancel")
                .accessibility_label("Cancel export")
                .on_click(cx.listener(|this, _, _, cx| this.cancel_place(cx)))
        });

        h_flex()
            .flex_none()
            .gap(px(4.))
            .children(note.map(|note: SharedString| {
                div()
                    .flex_none()
                    .px(px(4.))
                    .text_color(palette.muted)
                    .child(note)
            }))
            .children(stop)
            .children(cancel)
    }

    pub fn button(&self, can_export: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        Popover::new("export")
            .anchor(Anchor::TopRight)
            .trigger(
                icon_button("export-button", Lucide::Download, self.is_open, cx)
                    .tooltip("Export")
                    .disabled(!can_export),
            )
            .open(self.is_open)
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.is_open = *open;
                cx.notify();
            }))
            .track_focus(&self.save_focus)
            .content(move |_, _, cx| this.update(cx, |this, cx| this.form(cx)))
    }

    fn form(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let chosen = |place: Option<usize>| place.unwrap_or_default();
        let format = chosen(Format::FILES.iter().position(|next| *next == self.format));
        let scope = chosen(self.scopes.iter().position(|next| *next == self.scope));
        let is_sheet = self.format == Format::Xlsx;
        let is_csv = self.format == Format::Csv;
        let is_busy = self.is_busy();

        v_flex()
            .w(px(406.))
            .gap(px(10.))
            .text_color(cx.global::<Palette>().text)
            .child(segments(
                "export-format",
                Format::FILES.map(Format::label),
                format,
                cx,
                |this: &mut Self, index, _, cx| {
                    this.format = Format::FILES[index];
                    cx.notify();
                },
            ))
            .child(form_row(
                "Rows",
                segments(
                    "export-rows",
                    self.scopes.iter().map(|scope| scope.label()),
                    scope,
                    cx,
                    |this: &mut Self, index, _, cx| {
                        this.scope = this.scopes[index];
                        cx.notify();
                    },
                ),
                cx,
            ))
            .child(form_row(
                "Header",
                Switch::new("export-header")
                    .checked(self.has_header)
                    .accessibility_label("Header")
                    .disabled(!is_csv && !is_sheet)
                    .on_change(cx.listener(|this, is_on: &bool, _, cx| {
                        this.has_header = *is_on;
                        cx.notify();
                    })),
                cx,
            ))
            .child(form_row(
                "NULL as",
                text_input(&self.null_text)
                    .aria_label("NULL as")
                    .disabled(!is_csv),
                cx,
            ))
            .child(
                h_flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        normal(Button::new("export-copy"))
                            .outline()
                            .label("Copy")
                            .disabled(is_sheet || is_busy)
                            .on_click(cx.listener(|this, _, _, cx| this.ask(Goal::Clipboard, cx))),
                    )
                    .child(
                        normal(Button::new("export-save"))
                            .track_focus(&self.save_focus)
                            .primary()
                            .label("Save…")
                            .disabled(is_busy)
                            .on_click(cx.listener(|this, _, _, cx| this.ask(Goal::File, cx))),
                    ),
            )
            .focus_trap("export", &self.trap)
    }

    pub fn strip(&self, cx: &mut Context<Self>) -> Option<Div> {
        let palette = *cx.global::<Palette>();
        let message = self.failure.clone()?;

        Some(
            h_flex()
                .flex_none()
                .px(px(12.))
                .py(px(4.))
                .gap(px(8.))
                .bg(palette.panel)
                .border_t_1()
                .border_color(palette.line)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(palette.error)
                        .child(message),
                )
                .child(
                    icon_button("close-export-failure", IconName::Close, false, cx)
                        .accessibility_label("Close")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.failure = None;
                            cx.notify();
                        })),
                ),
        )
    }
}

fn work<O: FnOnce()>(
    place: Place,
    job: Job,
    progress: Arc<Progress>,
    opened: O,
    cx: &App,
) -> impl Future<Output = Result<Option<String>>> + use<O> {
    let runtime = cx.global::<Runtime>().clone();
    let guard = StopOnDrop(progress.clone());

    async move {
        let _guard = guard;
        let source = match job.wanted {
            Wanted::Rows(rows) => Source::Rows(rows),
            Wanted::Table {
                connection,
                login,
                sql,
            } => {
                let runtime = runtime.clone();
                let session = open(runtime, *connection, login, Access::ReadOnly, None).await?;
                opened();
                Source::Table { session, sql }
            }
        };
        let export = Export {
            options: job.options,
            engine: job.engine,
            table: job.table,
            columns: job.columns,
            order: job.order,
            source,
        };

        let handle = runtime.tokio.clone();
        let work = runtime.tokio.spawn_blocking(move || match place {
            Place::File(path, _save) => export.to_file(&path, &progress, &handle).map(|()| None),
            Place::Clipboard => export.to_text(&progress, &handle).map(Some),
        });
        match work.await {
            Ok(result) => result,
            Err(_) => bail!("The export ended unexpectedly"),
        }
    }
}

// Where a new file is offered to go
pub fn save_folder(cx: &App) -> Task<Option<PathBuf>> {
    let chosen = cx.global::<Preferences>().settings();

    cx.background_spawn(async move {
        let chosen = settings::folder(&chosen.text(Setting::ExportFolder));
        if let Some(chosen) = chosen.filter(|folder| folder.is_dir()) {
            return Some(chosen);
        }
        let dirs = UserDirs::new()?;
        let downloads = dirs.download_dir().filter(|folder| folder.is_dir());
        Some(downloads.unwrap_or(dirs.home_dir()).to_path_buf())
    })
}

fn file_name(path: &Path) -> SharedString {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned().into()
}

// The server chooses the name of a table
fn file_stem(name: &str) -> String {
    let name: String = line(name)
        .chars()
        .take(NAME_CHARS)
        .map(|next| {
            if "/\\:*?\"<>|".contains(next) {
                '_'
            } else {
                next
            }
        })
        .collect();
    let name = name.trim_matches(['.', ' ']);

    if name.is_empty() { "rows" } else { name }.to_string()
}
