use std::cell::RefCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::highlighter::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{
    Copy, Cut, Editor, EditorState, IndentInline, InputEvent, InputState, Paste, Position,
    RopeExt as _, SelectAll, TabSize,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem, ShowContextMenu};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::resizable::{resizable_panel, v_resizable};
use gpui_kit::component::table::{TableEvent, TableState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, Anchor, App, AppContext as _, Context, Div, Entity, FocusHandle, Focusable as _,
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point,
    PromptButton, PromptLevel, Render, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, Task, WeakEntity, Window, div, px, relative,
};
use rever_ui::{
    Palette, disabled_option_row, icon_button, key_text, menu_entry, option_row, picker,
};
use tokio::task::JoinSet;

use super::cell_menu::{
    CellMenu, copy_items, copy_marked, focus_rows, follow, menu_position, open_value,
    select_clicked,
};
use super::clipboard::copy as copy_text;
use super::controls::{menu_item, normal, segments, small, text_input};
use super::dialogs::ignore_held;
use super::exporter::{Asked, Exporter, NOTHING_MARKED, Scope, Wanted};
use super::grid::{Grid, GridView};
use super::history_panel::HistoryPanel;
use super::offline::Offline;
use super::reader::Heard;
use super::result::{Closed, Offer, ResultPane, RunState, Statement, grouped};
use super::saves::Saves;
use super::shell::{Entry, Shell};
use super::suggest::{SharedCatalog, SqlCompletion, accept};
use super::tree::engine_badge;
use super::{CopyCell, RunAll, RunCurrent, RunStatement, Runtime, SaveQuery};
use crate::completion::{matched, table_fix};
use crate::db::{
    Access, DbError, End, Engine, Event, Limits, LongValues, MAX_RESULT_LONG_BYTES, Session,
    only_reads,
};
use crate::export::{Format, Options};
use crate::files::{self, OnDisk};
use crate::history::{Command, Outcome, now};
use crate::layout::{Place, SavedQuery};
use crate::project::{Connection, ConnectionKind, MAX_QUERY_MEGABYTES, NewestFile, save_query};
use crate::secrets::Login;
use crate::settings::{Setting, Settings};
use crate::split::{statement_at, statements};
use crate::ssh::{Link, SshError, Step, Tunnel};
use crate::text;
use crate::text::CellStyle;
use crate::visible::visible;

const ALL_ROWS: usize = 100_000;
const MORE_ROWS: usize = 1_000;
// Each result keeps up to a page of rows and more, so a long script keeps only its last ones
const MAX_RESULTS: usize = 50;
const TEXT_ROWS: usize = 10_000;
// Of the text view and the messages view
const OUTPUT_BYTES: usize = 1024 * 1024;
const MENU_ROW_HEIGHT: f32 = 30.;
const BUTTON_NAME_CHARS: usize = 40;
const EDITOR_HEIGHT: f32 = 230.;
const EDITOR_MIN: f32 = 60.;
const RESULT_MIN: f32 = 100.;
const AUTOSAVE: Duration = Duration::from_millis(400);
pub const CLOCK: Duration = Duration::from_millis(100);

pub enum Source {
    Untitled,
    File(PathBuf),
    Scratchpad(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Rows,
    Text,
    Messages,
}

pub struct QueryTab {
    pub title: SharedString,
    pub source: Source,
    pub connection: Connection,
    pub access: Access,
    // What the connection allows outside this tab
    base_access: Access,
    login: Login,
    catalog: SharedCatalog,
    settings: Entity<Settings>,
    schema: Rc<RefCell<Option<String>>>,
    shell: WeakEntity<Shell>,
    editor: Entity<EditorState>,
    text: Arc<str>,
    saved: SharedString,
    is_dirty: bool,
    scratchpad: Option<NewestFile>,
    // Writes on their way: the file can still change under a tab that matches it
    in_flight: usize,
    // The text of a save asked for while another was on its way
    next_save: Option<SharedString>,
    // The user has closed the tab, and it goes after its saves
    closes: bool,
    saves: Saves,
    // Of the scratchpad: writes started, and the newest one in the file
    writes: u64,
    landed: u64,
    needs_approval: bool,
    notice: Option<SharedString>,
    results: Vec<ResultPane>,
    // Results of this run that made room for later ones
    dropped: usize,
    // Statements this run may send; Stop lowers it to those already sent
    total: usize,
    shown: usize,
    view: View,
    pub exporter: Entity<Exporter>,
    // What the text view and the messages view show
    output: Entity<EditorState>,
    session: Option<Rc<Session>>,
    caret: Position,
    menu: Option<CellMenu>,
    unlock_open: bool,
    unlock_name: Entity<InputState>,
    allow_focus: FocusHandle,
    history: Entity<HistoryPanel>,
    // The statement that runs now, kept until its result is known
    sent: Option<Command>,
    // Since the run started, or the tree last looked at a server that was not marked
    is_answer_told: bool,
    _run: Option<Task<()>>,
    _output: Option<Task<()>>,
    _fix: Option<Task<()>>,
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
        let settings = entry.settings.clone();
        let provider = SqlCompletion::new(entry.shared.clone(), schema.clone(), settings.clone());
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("sql")
                .indent_guides(false)
                .soft_wrap(settings.read(cx).is_on(Setting::WrapLines))
                .tab_size(tab_size(settings.read(cx)))
                .default_value(text.to_string());
            let lsp = state.lsp_mut();
            lsp.completion_provider = Some(Rc::new(provider));
            lsp.set_completion_highlighter(Rc::new(|typed, item| {
                matched(typed.rsplit('.').next().unwrap_or(typed), &item.label)
            }));
            state
        });
        cx.observe_in(&settings, window, |this, settings, window, cx| {
            let settings = settings.read(cx);
            let wraps = settings.is_on(Setting::WrapLines);
            let tab = tab_size(settings);
            this.editor.update(cx, |editor, cx| {
                editor.set_soft_wrap(wraps, window, cx);
                editor.set_tab_size(tab, cx);
            });
            let style = CellStyle::of(this.settings.read(cx));
            for pane in &this.results {
                pane.grid.update(cx, |grid, cx| {
                    if grid.delegate_mut().set_style(style.clone()) {
                        grid.refresh(cx);
                    }
                });
            }
        })
        .detach();
        cx.observe(&editor, |this, editor, cx| {
            let caret = editor.read(cx).cursor_position();
            if caret != this.caret {
                this.caret = caret;
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&editor, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.changed(cx);
            }
        })
        .detach();
        let output = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("text")
                .line_number(false)
                .folding(false)
                .indent_guides(false)
        });
        let exporter = cx.new(|cx| {
            let engine = entry.connection.target.engine();
            let scopes = &[Scope::Loaded, Scope::Marked];
            let saves = entry.saves.clone();
            Exporter::new(engine, "result".to_string(), scopes, saves, window, cx)
        });
        cx.subscribe(&exporter, Self::export).detach();
        cx.observe(&exporter, |_, _, cx| cx.notify()).detach();
        let unlock_name = cx.new(|cx| InputState::new(window, cx));
        cx.observe(&unlock_name, |_, _, cx| cx.notify()).detach();
        cx.subscribe_in(&unlock_name, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.allow_writes(window, cx);
            }
        })
        .detach();
        cx.on_release(|this, cx| this.record_let_go(cx)).detach();
        // The system can end the program without closing its windows first
        cx.on_app_quit(|this, cx| {
            this.record_let_go(cx);
            let history = this.history.read(cx).history().clone();
            let work = cx.background_spawn(async move { history.flush() });
            async move {
                work.await.ok();
            }
        })
        .detach();

        Self {
            title: title.into(),
            source,
            connection: entry.connection.clone(),
            access: entry.access,
            base_access: entry.access,
            login: entry.login.clone(),
            catalog: entry.shared.clone(),
            settings,
            schema,
            shell,
            text: editor.read(cx).value().into(),
            saved: editor.read(cx).value(),
            editor,
            is_dirty: false,
            scratchpad: None,
            writes: 0,
            in_flight: 0,
            next_save: None,
            closes: false,
            saves: entry.saves.clone(),
            landed: 0,
            needs_approval: entry.is_changed(),
            notice: None,
            results: Vec::new(),
            dropped: 0,
            total: 0,
            shown: 0,
            view: View::Rows,
            exporter,
            output,
            session: None,
            caret: Position::default(),
            menu: None,
            unlock_open: false,
            unlock_name,
            allow_focus: cx.focus_handle(),
            history: entry.history.clone(),
            sent: None,
            is_answer_told: false,
            _run: None,
            _output: None,
            _fix: None,
            _clock: None,
            _autosave: None,
        }
    }

    pub fn restored(
        saved: SavedQuery,
        scratchpad: &Path,
        entry: &Entry,
        shell: WeakEntity<Shell>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (title, source) = match saved.place {
            Place::Untitled(title) => (title.into(), Source::Untitled),
            Place::File(path) => (file_title(&path), Source::File(path)),
            Place::Scratchpad => (
                "Scratchpad".into(),
                Source::Scratchpad(scratchpad.to_path_buf()),
            ),
        };
        let mut this = Self::new(title, source, &saved.text, entry, shell, window, cx);
        if let Some(saved) = saved.saved {
            this.saved = saved.into();
            this.is_dirty = *this.saved != *this.text;
        }
        let caret = Position::new(saved.line, saved.column);
        this.editor.update(cx, |editor, cx| {
            editor.set_cursor_position(caret, window, cx);
        });

        this
    }

    pub fn as_saved(&self) -> SavedQuery {
        let (place, text) = match &self.source {
            Source::Untitled => (Place::Untitled(self.title.to_string()), self.text.clone()),
            Source::File(path) => (Place::File(path.clone()), self.text.clone()),
            // It has a file of its own
            Source::Scratchpad(_) => (Place::Scratchpad, Arc::default()),
        };
        SavedQuery {
            connection_id: self.connection.connection_id.clone(),
            place,
            text,
            saved: self.is_dirty().then(|| self.saved.clone().into()),
            line: self.caret.line,
            column: self.caret.character,
        }
    }

    // The file of a scratchpad has not the typed text, or a write on its way may still change it
    pub fn needs_write(&self) -> bool {
        (self.is_dirty || self.in_flight > 0) && matches!(self.source, Source::Scratchpad(_))
    }

    pub fn is_dirty(&self) -> bool {
        (self.is_dirty || self.in_flight > 0) && !matches!(self.source, Source::Scratchpad(_))
    }

    fn notify_error(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.notice = Some(message.into());
        cx.notify();
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, _| {
            if let Some(diagnostics) = editor.diagnostics_mut() {
                diagnostics.clear();
            }
        });
        self._fix = None;
        for pane in &mut self.results {
            if matches!(pane.offer, Some(Offer::Rename(_))) {
                pane.offer = None;
                cx.notify();
            }
        }
        let text = self.editor.read(cx).value();
        self.is_dirty = text != self.saved;
        self.text = text.into();
        cx.notify();
        self.autosave(cx);
    }

    fn autosave(&mut self, cx: &mut Context<Self>) {
        if self.is_dirty && matches!(self.source, Source::Scratchpad(_)) {
            self._autosave = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(AUTOSAVE).await;
                this.update(cx, |this, cx| {
                    if let Some(work) = this.write_scratchpad(cx) {
                        work.detach();
                    }
                })
                .ok();
            }));
        }
    }

    // False for a tab that has no file yet
    pub fn save(&mut self, closes: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if matches!(self.source, Source::Untitled) {
            return false;
        }

        self.closes |= closes;
        match &self.source {
            Source::Scratchpad(_) => self.save_scratchpad(window, cx),
            _ => self.write(None, self.editor.read(cx).value(), window, cx),
        }
        true
    }

    pub fn is_saving(&self) -> bool {
        self.in_flight > 0
    }

    pub fn is_scratchpad(&self) -> bool {
        matches!(self.source, Source::Scratchpad(_))
    }

    pub fn waits_to_close(&self) -> bool {
        self.closes
    }

    pub fn close_after_saves(&mut self, closes: bool) {
        self.closes = closes;
    }

    // Replaces only what the tab has read, or what the user agreed to lose
    fn write(
        &mut self,
        agreed: Option<OnDisk>,
        text: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Source::File(path) = &self.source else {
            return;
        };

        // Two at once could land in any order, and the later one does not know what it replaces
        if self.in_flight > 0 {
            self.next_save = Some(text);
            return;
        }

        let path = path.clone();
        let before = self.saved.clone();
        let written = text.clone();
        let work = cx
            .background_spawn(async move { save_query(&path, &written, &before, agreed.as_ref()) });
        self.in_flight += 1;
        let title = self.title.clone();
        let save = self.saves.start(title.clone());
        let shell = self.shell.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let failure = match &result {
                Ok(None) => None,
                Ok(Some(_)) => Some(format!("{title} changed on disk")),
                Err(error) => Some(format!("{error:#}")),
            };
            if let Some(failure) = &failure {
                save.fail(failure.clone());
            }
            let shown = this.update_in(cx, |this, window, cx| {
                this.in_flight -= 1;
                let next = this.next_save.take();
                match result {
                    Ok(Some(disk)) => {
                        let closes = std::mem::take(&mut this.closes);
                        this.ask_overwrite(disk, closes, window, cx);
                    }
                    Ok(None) => {
                        this.is_dirty = this.editor.read(cx).value() != text;
                        this.saved = text;
                        this.notice = None;
                        this.list(cx);
                        match next.filter(|next| *next != this.saved) {
                            Some(next) => this.write(None, next, window, cx),
                            None if std::mem::take(&mut this.closes) => this.close(window, cx),
                            None => {}
                        }
                    }
                    Err(error) => {
                        this.closes = false;
                        this.notify_error(format!("{error:#}"), cx);
                    }
                }
                cx.notify();
            });
            // The user did not wait for it, and the tab is gone
            if let (Err(_), Some(failure)) = (shown, failure) {
                shell.update(cx, |shell, cx| shell.show(failure, cx)).ok();
            }
        })
        .detach();
    }

    // The file could be gone, and is back in its folder now
    fn list(&self, cx: &mut Context<Self>) {
        let Source::File(path) = &self.source else {
            return;
        };
        let (shell, path) = (self.shell.clone(), path.clone());
        // The window reads this tab to mark its row
        cx.defer(move |cx| {
            shell
                .update(cx, |shell, cx| shell.list_query(path, cx))
                .ok();
        });
    }

    fn close(&self, window: &mut Window, cx: &mut Context<Self>) {
        let shell = self.shell.clone();
        let tab_id = cx.entity_id();
        // The window reads this tab while it closes it
        window.defer(cx, move |window, cx| {
            shell
                .update(cx, |shell, cx| shell.close_tab(tab_id, window, cx))
                .ok();
        });
    }

    fn ask_overwrite(
        &mut self,
        disk: OnDisk,
        closes: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_prompt() {
            return;
        }

        self.close_menu(window, cx);
        let mut buttons = vec![PromptButton::ok("Overwrite")];
        let detail = match &disk {
            OnDisk::Unreadable { error, .. } => Some(format!("The file can not be read: {error}")),
            OnDisk::Text(_) | OnDisk::Gone => {
                buttons.push(PromptButton::new("Reload"));
                None
            }
        };
        let cancel = buttons.len();
        buttons.push(PromptButton::cancel("Cancel"));
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("{} changed on disk", visible(&self.title)),
            detail.as_deref(),
            &buttons,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            this.update_in(cx, |this, window, cx| match (answer, disk) {
                (Ok(0), disk) => {
                    this.closes = closes;
                    this.write(Some(disk), this.editor.read(cx).value(), window, cx);
                    if closes {
                        let tab = cx.entity();
                        this.shell
                            .update(cx, |shell, cx| shell.wait_to_close(&tab, window, cx))
                            .ok();
                    }
                }
                (Ok(answer), OnDisk::Text(_)) if answer != cancel => this.reload(window, cx),
                _ => {}
            })
            .ok();
        })
        .detach();
    }

    // The file may have changed once more while the question was open
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Source::File(path) = &self.source else {
            return;
        };
        let path = path.clone();
        let before = self.editor.read(cx).value();
        let work = cx.background_spawn(async move { files::read_text(&path, MAX_QUERY_MEGABYTES) });
        cx.spawn_in(window, async move |this, cx| {
            let text = work.await;
            this.update_in(cx, |this, window, cx| match text {
                // Typed after the answer, which did not cover it
                Ok(text) if this.editor.read(cx).value() != before => {
                    this.ask_overwrite(OnDisk::Text(text), false, window, cx);
                }
                Ok(text) => {
                    this.saved = text.clone().into();
                    this.editor
                        .update(cx, |editor, cx| editor.set_value(text, window, cx));
                    this.changed(cx);
                }
                Err(error) => this.notify_error(format!("cannot reload: {error}"), cx),
            })
            .ok();
        })
        .detach();
    }

    fn save_scratchpad(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(work) = self.write_scratchpad(cx) else {
            self.closes = false;
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let is_written = work.await;
            this.update_in(cx, |this, window, cx| {
                if std::mem::take(&mut this.closes) && is_written && !this.needs_write() {
                    this.close(window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    // None when the file has the text already; the answer is false when it could not be written
    pub fn write_scratchpad(&mut self, cx: &mut Context<Self>) -> Option<Task<bool>> {
        let Source::Scratchpad(path) = &self.source else {
            return None;
        };
        if !self.needs_write() {
            return None;
        }

        let file = self
            .scratchpad
            .get_or_insert_with(|| NewestFile::new(path.clone()))
            .clone();
        // This write has all the text a waiting autosave would bring
        self._autosave = None;
        self.writes += 1;
        self.in_flight += 1;
        let number = self.writes;
        let text = self.editor.read(cx).value();
        let written = text.clone();
        let work = cx.background_spawn(async move { file.write(number, &written) });

        Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let is_written = result.is_ok();
            this.update(cx, |this, cx| {
                this.in_flight -= 1;
                match result {
                    Ok(true) if number > this.landed => {
                        this.landed = number;
                        this.is_dirty = this.editor.read(cx).value() != text;
                        this.saved = text;
                        this.notice = None;
                        // An undo during the write left the tab without a save of its own
                        this.autosave(cx);
                        cx.notify();
                    }
                    Ok(_) => {}
                    Err(error) => this.notify_error(format!("{error:#}"), cx),
                }
            })
            .ok();

            is_written
        }))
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

    pub fn connect_to(&mut self, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) {
        self.connection = entry.connection.clone();
        let engine = self.connection.target.engine();
        self.exporter
            .update(cx, |exporter, _| exporter.engine = engine);
        self.access = entry.access;
        self.base_access = entry.access;
        self.login = entry.login.clone();
        self.needs_approval = entry.is_changed();
        self.catalog = entry.shared.clone();
        self.schema.replace(None);
        let provider = SqlCompletion::new(
            self.catalog.clone(),
            self.schema.clone(),
            self.settings.clone(),
        );
        self.editor.update(cx, |editor, _| {
            editor.lsp_mut().completion_provider = Some(Rc::new(provider));
        });
        self.disconnect(window, cx);
    }

    fn disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.record_let_go(cx);
        self.exporter.update(cx, Exporter::close);
        self.session = None;
        // Dropping the task stops its query, and a connection still opening is never stored
        self._run = None;
        self._fix = None;
        self.results.retain_mut(|pane| {
            let is_unknown = pane.let_go() == Some(Outcome::Unknown);
            pane.may_have_written |= is_unknown;
            pane.control = None;
            pane.offer = None;
            let millis = elapsed(&pane.state);
            pane.state = match pane.state {
                RunState::Waiting => return false,
                RunState::Running { .. } if !is_unknown => RunState::Finished {
                    end: End::Cancelled,
                    millis,
                },
                RunState::Running { .. } | RunState::AtLimit { .. } => RunState::Closed {
                    why: Closed::Disconnected,
                    millis,
                },
                RunState::Closed { .. } | RunState::Finished { .. } => return true,
            };
            true
        });
        self.shown = self.shown.min(self.results.len().saturating_sub(1));
        self.refresh_output(window, cx);
        cx.notify();
    }

    fn choose_schema(&mut self, schema: String, window: &mut Window, cx: &mut Context<Self>) {
        self.schema.replace(Some(schema));
        self.disconnect(window, cx);
    }

    fn may_allow(&self, cx: &App) -> bool {
        self.connection.kind != ConnectionKind::Production || {
            let typed = self.unlock_name.read(cx).value();
            typed == self.connection.name || typed == self.connection.shown_name()
        }
    }

    fn allow_writes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_allow(cx) {
            return;
        }

        self.access = Access::Write;
        self.open_unlock(false, window, cx);
        self.disconnect(window, cx);
        self.focus(window, cx);
    }

    pub fn open_unlock(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.unlock_open = open;
        let label = format!("Type {}", self.connection.shown_name());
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
        if self.view != View::Rows && !self.results.is_empty() {
            let focus = self.output.read(cx).focus_handle(cx);
            if focus.contains_focused(window, cx) {
                return false;
            }
            focus.focus(window, cx);
            return true;
        }

        self.shown_grid()
            .is_some_and(|grid| focus_rows(&grid, window, cx))
    }

    pub fn position(&self) -> String {
        format!(
            "Ln {}, Col {}",
            self.caret.line + 1,
            self.caret.character + 1
        )
    }

    // An error stands in place of the rows
    pub fn shown_grid(&self) -> Option<Entity<TableState<Grid>>> {
        let pane = self.results.get(self.shown)?;
        let has_failed = matches!(
            pane.state,
            RunState::Finished {
                end: End::Failed(_),
                ..
            }
        );

        (!has_failed).then(|| pane.grid.clone())
    }

    pub(super) fn on_grid_event(
        &mut self,
        grid: &Entity<TableState<Grid>>,
        event: &TableEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        follow(grid, event, window, cx);
        if let TableEvent::RightClickedCell(row, column) = event {
            self.open_menu(*row, *column, window, cx);
        }
    }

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
        select_clicked(&table, row, column, cx);
        let exporter = self.exporter.clone();
        let menu = PopupMenu::build(window, cx, |menu, _, cx| {
            copy_items(open_value(menu), &table, &exporter, row, column, cx)
        });
        let focus = table.focus_handle(cx);
        let position = menu_position(&table, window, cx);
        self.menu = Some(CellMenu::open(
            focus,
            position,
            menu,
            window,
            cx,
            |this, _| {
                this.menu = None;
            },
        ));
    }

    // The shown result once no more rows are on their way
    fn whole_grid(&self, cx: &App) -> Option<Entity<TableState<Grid>>> {
        let is_busy = is_busy(&self.results.get(self.shown)?.state);
        let grid = self.shown_grid()?;
        let has_columns = grid.read(cx).delegate().has_columns();

        (has_columns && !is_busy).then_some(grid)
    }

    // The rows on the screen; the statement never runs again
    fn export(&mut self, exporter: Entity<Exporter>, asked: &Asked, cx: &mut Context<Self>) {
        let Some(grid) = self.whole_grid(cx) else {
            return;
        };
        let grid = grid.read(cx).delegate();
        if asked.scope == Scope::Marked && grid.marked().is_none() {
            exporter.update(cx, |exporter, cx| exporter.fail(NOTHING_MARKED, cx));
            return;
        }
        let (columns, order, rows) = match asked.scope {
            Scope::Marked => grid.marked_rows(false),
            Scope::Loaded | Scope::Filtered => grid.snapshot(usize::MAX),
        };

        exporter.update(cx, |exporter, cx| {
            exporter.start(asked.goal, columns, order, Wanted::Rows(rows), cx);
        });
    }

    fn can_copy(&self, cx: &App) -> bool {
        if self.view == View::Rows {
            self.whole_grid(cx).is_some()
        } else {
            self.output.read(cx).text().len() > 0
        }
    }

    // The text of the view, and of the rows as a sheet takes them
    fn copy_result(&mut self, cx: &mut Context<Self>) {
        if !self.can_copy(cx) {
            return;
        }

        if self.view != View::Rows {
            let text = self.output.read(cx).value().to_string();
            copy_text(text, cx);
        } else if let Some(grid) = self.whole_grid(cx) {
            let shown = grid.read(cx).delegate().snapshot(usize::MAX);
            let options = Options::new(Format::Tabs);
            self.exporter
                .update(cx, |exporter, cx| exporter.copy(options, shown, cx));
        }
    }

    pub fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.exporter.update(cx, Exporter::close);
        if let Some(menu) = self.menu.take() {
            menu.close(window, cx);
            cx.notify();
        }
    }

    // The menu of the SQL editor, and of the text and messages views, which only give text away
    fn open_text_menu(
        &mut self,
        editor: &Entity<EditorState>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_sql = *editor == self.editor;
        let can_run = !self.is_running();
        let state = editor.read(cx);
        let has_selection = !state.selected_range().is_empty();
        let can_copy = state.context_menu_capabilities().is_copyable();
        let focus = state.focus_handle(cx);
        let action_focus = focus.clone();
        let menu = PopupMenu::build(window, cx, move |menu, _, _| {
            let mut menu = menu.action_context(action_focus);
            if is_sql {
                let run = Box::new(RunStatement);
                menu = entry(menu, "Run selection", run, can_run && has_selection);
                menu = entry(menu, "Run statement", Box::new(RunCurrent), can_run);
                menu = entry(menu, "Run all", Box::new(RunAll), can_run).separator();
                menu = entry(menu, "Cut", Box::new(Cut), can_copy);
            }
            menu = entry(menu, "Copy", Box::new(Copy), can_copy);
            if is_sql {
                menu = entry(menu, "Paste", Box::new(Paste), true);
            }

            entry(menu.separator(), "Select all", Box::new(SelectAll), true)
        });
        self.menu = Some(CellMenu::open(
            focus,
            position,
            menu,
            window,
            cx,
            |this, _| {
                this.menu = None;
            },
        ));
    }

    // An editor under this one's own menu, on a right click and on Shift+F10
    fn text_menu(&self, editor: &Entity<EditorState>, view: Editor, cx: &mut Context<Self>) -> Div {
        let tab = cx.weak_entity();
        let clicked = editor.clone();
        let keyed = editor.clone();

        div()
            .size_full()
            .on_action(cx.listener(move |this, _: &ShowContextMenu, window, cx| {
                let state = keyed.read(cx);
                let caret = state.cursor();
                let position = state
                    .range_to_bounds(&(caret..caret))
                    .map_or_else(|| window.mouse_position(), |bounds| bounds.bottom_left());
                this.open_text_menu(&keyed, position, window, cx);
            }))
            .child(view.context_menu(move |menu, window, cx| {
                tab.update(cx, |tab, cx| {
                    tab.open_text_menu(&clicked, window.mouse_position(), window, cx);
                })
                .ok();
                // An empty menu is not shown
                menu
            }))
    }

    fn copy_cell(&mut self, cx: &mut Context<Self>) {
        if let Some(pane) = self.results.get(self.shown) {
            copy_marked(&pane.grid, &self.exporter, cx);
        }
    }

    pub fn is_running(&self) -> bool {
        self.results.iter().any(|pane| is_busy(&pane.state))
    }

    pub fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let selected = editor.selected_range();
        if selected.is_empty() {
            if self.settings.read(cx).text(Setting::Run) == "file" {
                self.run_all(window, cx);
            } else {
                self.run_current(window, cx);
            }
            return;
        }

        let text = editor.value();
        let ranges = statements(&text[selected.clone()], self.connection.target.engine())
            .into_iter()
            .map(|range| range.start + selected.start..range.end + selected.start)
            .collect();
        self.start(cut(&text, ranges), window, cx);
    }

    fn run_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let text = editor.value();
        let range = statement_at(&text, editor.cursor(), self.connection.target.engine());
        self.start(cut(&text, range.into_iter().collect()), window, cx);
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

    fn start(&mut self, queue: Vec<Statement>, window: &mut Window, cx: &mut Context<Self>) {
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

        // A tab can run before anyone opened its connection in the tree
        if self.catalog.borrow().is_none() {
            let shell = self.shell.clone();
            let connection_id = self.connection.connection_id.clone();
            window.defer(cx, move |window, cx| {
                shell
                    .update(cx, |shell, cx| shell.load_tree(&connection_id, window, cx))
                    .ok();
            });
        }

        // The one that waits at the row limit gives its place up
        self.record_let_go(cx);
        let count = queue.len();
        self.dropped = 0;
        self.total = count;
        self.is_answer_told = false;
        self.results = queue
            .iter()
            .take(MAX_RESULTS)
            .map(|statement| self.pane(statement.clone(), window, cx))
            .collect();
        self.shown = 0;
        self.menu = None;
        self._fix = None;
        self.notice = (count > MAX_RESULTS).then(|| {
            let count = grouped(count);
            format!("{count} statements, only the last {MAX_RESULTS} results are kept").into()
        });
        self.editor.update(cx, |editor, cx| {
            if let Some(diagnostics) = editor.diagnostics_mut() {
                diagnostics.clear();
            }
            cx.notify();
        });
        self.begin(0, window, cx);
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

        let settings = self.settings.read(cx);
        let mut limits = Limits::of(settings.number(Setting::RowLimit) as usize);
        limits.timeout = settings.seconds(Setting::StatementTimeout);
        if let Some(hold) = settings.seconds(Setting::PausedResult) {
            limits.hold = hold;
        }
        let runtime = cx.global::<Runtime>().clone();
        let session = self.session.clone().filter(|it| !it.is_closed());
        let connection = self.connection.clone();
        let login = self.login.clone();
        let access = self.access;
        let schema = self.schema.borrow().clone();
        self._run = Some(cx.spawn_in(window, async move |this, cx| {
            let session = match session {
                Some(session) => session,
                None => match open(runtime, connection, login, access, schema).await {
                    Ok(session) => {
                        this.update_in(cx, |this, window, cx| {
                            this.recheck(Heard::Answer, window, cx);
                        })
                        .ok();
                        Rc::new(session)
                    }
                    Err(error) => {
                        this.update_in(cx, |this, window, cx| {
                            this.keep(1, window, cx);
                            this.finished(0, End::Failed(error), window, cx);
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

            let long = LongValues::new(MAX_RESULT_LONG_BYTES);
            for (number, statement) in queue.into_iter().enumerate() {
                let index = number.min(MAX_RESULTS - 1);
                let sent = this.update_in(cx, |this, window, cx| {
                    let is_stopped = |pane: &ResultPane| {
                        matches!(pane.state, RunState::Running { stopping: true, .. })
                    };
                    // Stop came while the connection was opening
                    if this.results.iter().any(is_stopped) {
                        this.keep(1, window, cx);
                        this.finished(0, End::Cancelled, window, cx);
                        return None;
                    }

                    let sql = statement.sql.clone();
                    if number > index {
                        this.results.remove(0);
                        let pane = this.pane(statement, window, cx);
                        this.results.push(pane);
                        this.dropped += 1;
                    }
                    this.begin(index, window, cx);
                    let long = long.part();
                    let run = if number + 1 < count {
                        session.run_within(sql, limits.closed(), &long)
                    } else {
                        session.run_within(sql, limits, &long)
                    };
                    this.results[index].hold = limits.hold;
                    this.results[index].control = Some(run.control());
                    this.results[index]._long = Some(long);
                    cx.notify();
                    Some(run)
                });
                let Ok(Some(mut run)) = sent else {
                    return;
                };

                while let Some(event) = run.next().await {
                    let shown = this.update_in(cx, |this, window, cx| {
                        this.receive(index, event, window, cx);
                    });
                    if shown.is_err() {
                        return;
                    }
                }

                let goes_on = this.update_in(cx, |this, window, cx| {
                    // A lost connection is told by its error
                    let is_closed = session.is_closed() && this.session.is_some();
                    this.results[index].is_session_closed = is_closed;
                    let goes_on = matches!(
                        this.results[index].state,
                        RunState::Finished {
                            end: End::Complete { .. },
                            ..
                        } | RunState::Closed { .. }
                    ) && number + 1 < this.total
                        // The next one would miss the transaction and the temporary tables
                        && !is_closed;
                    if !goes_on {
                        this.keep(index + 1, window, cx);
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

    // The statements after a failed one never run
    fn keep(&mut self, count: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.results.truncate(count);
        // A later result can have been picked while this one ran
        if self.shown >= count {
            self.shown = count - 1;
            self.refresh_output(window, cx);
        }
        cx.notify();
    }

    fn pane(
        &self,
        statement: Statement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ResultPane {
        let style = CellStyle::of(self.settings.read(cx));
        let only_reads = self.access == Access::ReadOnly || only_reads(&statement.sql);
        let pane = ResultPane::new(statement, only_reads, window, cx);
        pane.grid
            .update(cx, |grid, _| grid.delegate_mut().set_style(style));

        pane
    }

    fn record(&mut self, outcome: Outcome, millis: u128, cx: &mut App) {
        if let Some(command) = self.sent.take() {
            let command = Command {
                outcome,
                millis,
                ..command
            };
            self.history
                .update(cx, |history, cx| history.record(command, cx));
        }
    }

    // For a tab that lets go of its query: the end of it is never told
    fn record_let_go(&mut self, cx: &mut App) {
        let let_go = |pane: &ResultPane| Some((pane.let_go()?, elapsed(&pane.state)));
        if let Some((outcome, millis)) = self.results.iter().find_map(let_go) {
            self.record(outcome, millis, cx);
        }
    }

    fn begin(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        // The form is about the result shown before
        self.exporter.update(cx, Exporter::close);

        self.sent = Some(Command {
            connection_id: self.connection.connection_id.clone(),
            connection_name: self.connection.name.clone(),
            is_production: self.connection.kind == ConnectionKind::Production,
            at: now(),
            millis: 0,
            outcome: Outcome::Stopped,
            sql: self.results[index].statement.sql.clone(),
        });
        self.shown = index;
        self.results[index].state = RunState::Running {
            since: Instant::now(),
            stopping: false,
        };
        // The text of the result shown before must not stay under this one
        self.refresh_output(window, cx);
    }

    fn is_last(&self, index: usize) -> bool {
        self.dropped + index + 1 == self.total
    }

    fn receive(&mut self, index: usize, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        // Rows and notices come again and again, so they are news only once
        if matches!(
            event,
            Event::Columns(_) | Event::Rows(_) | Event::Messages(_)
        ) {
            let is_end = matches!(event, Event::Columns(_)) && self.is_last(index);
            self.answered(is_end, window, cx);
        }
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
            // A statement that others follow is closed by the session and can still fail
            Event::LimitReached
                if self.dropped + index + 1 < self.total
                    || matches!(pane.state, RunState::Running { stopping: true, .. }) => {}
            Event::LimitReached => {
                let millis = elapsed(&pane.state);
                pane.state = RunState::AtLimit { millis };
                // Nobody knows yet whether a write will be saved, and a select can write too
                if self.access == Access::ReadOnly {
                    self.record(Outcome::Done, millis, cx);
                }
                self.refresh_output(window, cx);
            }
            Event::Messages(messages) => pane.messages.extend(messages),
            Event::Finished(end) => self.finished(index, end, window, cx),
        }
        cx.notify();
    }

    fn finished(&mut self, index: usize, end: End, window: &mut Window, cx: &mut Context<Self>) {
        // Only the last statement of a run is held open at the limit, and Stop makes another one last
        let is_held = self.is_last(index)
            && !matches!(
                self.results[index].state,
                RunState::Running { stopping: true, .. }
            );
        let offer = match &end {
            End::Failed(error) => self.open_on_offer(error, cx),
            _ => None,
        };
        match &end {
            End::Failed(error) => self.recheck(Heard::of(error), window, cx),
            End::Complete { .. } | End::Stopped | End::CarriedOut => {
                self.answered(self.is_last(index), window, cx);
            }
            // It can be cancelled before it is sent
            _ => {}
        }
        let pane = &mut self.results[index];
        // A connection that did not open got nothing
        let was_sent = pane.control.take().is_some();
        pane.offer = offer;
        pane.grid
            .update(cx, |grid, _| grid.delegate_mut().is_done = true);
        let millis = elapsed(&pane.state);
        let outcome = match &end {
            End::Complete { .. } | End::Stopped | End::CarriedOut => Outcome::Done,
            End::Cancelled => Outcome::Stopped,
            End::Failed(error) if was_sent && error.connection_lost => Outcome::Lost,
            End::Failed(error) if error.timed_out => Outcome::TimedOut,
            End::Failed(_) => Outcome::Failed,
        };
        pane.may_have_written = outcome == Outcome::Lost && self.access == Access::Write;
        if let End::Failed(error) = &end {
            // The offers under an error are drawn with it, not in the text views
            self.view = View::Rows;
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
        self.results[index].state = match end {
            End::Stopped => RunState::Closed {
                why: if is_held {
                    Closed::Expired
                } else {
                    Closed::AtLimit
                },
                millis,
            },
            end => RunState::Finished { end, millis },
        };
        self.record(outcome, millis, cx);
        self.find_rename(cx);
        self.refresh_output(window, cx);
        cx.notify();
    }

    fn offline(&self, cx: &App) -> Option<Offline> {
        self.shell
            .read_with(cx, |shell, _| {
                shell.offline(&self.connection.connection_id, self.shell.clone())
            })
            .ok()?
    }

    fn recheck(&self, heard: Heard, window: &mut Window, cx: &mut Context<Self>) {
        let shell = self.shell.clone();
        let connection_id = self.connection.connection_id.clone();
        window.defer(cx, move |window, cx| {
            shell
                .update(cx, |shell, cx| {
                    shell.recheck(&connection_id, heard, window, cx);
                })
                .ok();
        });
    }

    // Any statement of a run shows that the server is there. Of those between the first and the
    // last one is enough, or a tree that can not connect would be tried again after each
    fn answered(&mut self, is_last: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::replace(&mut self.is_answer_told, true) || is_last {
            self.recheck(Heard::Answer, window, cx);
        }
    }

    // The next answer is news again
    pub fn tell_again(&mut self) {
        self.is_answer_told = false;
    }

    fn open_on_offer(&self, error: &DbError, cx: &App) -> Option<Offer> {
        if self.access != Access::ReadOnly || !refuses_writes(error) {
            return None;
        }
        let (connection_id, name) = self
            .shell
            .read_with(cx, |shell, _| shell.writable_like(&self.connection))
            .ok()??;

        Some(Offer::OpenOn {
            connection_id,
            name,
        })
    }

    // The closest name is found off the main thread: it reads the whole catalog
    fn find_rename(&mut self, cx: &mut Context<Self>) {
        let failed = self.results.iter().enumerate().find_map(|(index, pane)| {
            let RunState::Finished {
                end: End::Failed(error),
                ..
            } = &pane.state
            else {
                return None;
            };
            pane.offer
                .is_none()
                .then(|| (index, pane.statement.clone(), error.clone()))
        });
        let Some((index, statement, error)) = failed else {
            return;
        };
        let Some((engine, catalog)) = self.catalog.borrow().clone() else {
            return;
        };
        let schema = self.schema.borrow().clone();
        let text = self.editor.read(cx).value();

        let work = cx.background_spawn(async move {
            let schema = schema.as_ref().unwrap_or(&catalog.current_schema);
            let fix = table_fix(&statement.sql, &error, engine, &catalog, schema)?;
            // The text can have changed since the statement was sent
            statements(&text, engine)
                .into_iter()
                .any(|range| range.start == statement.start && text[range] == statement.sql)
                .then_some(fix)
        });
        // A new run, another connection or an edit drops the task, and its answer with it
        self._fix = Some(cx.spawn(async move |this, cx| {
            let Some(fix) = work.await else {
                return;
            };
            this.update(cx, |this, cx| {
                if let Some(pane) = this.results.get_mut(index) {
                    pane.offer = Some(Offer::Rename(fix));
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    // A statement can fail before the names to compare it with were read
    pub fn catalog_loaded(&mut self, cx: &mut Context<Self>) {
        self.find_rename(cx);
    }

    fn rename_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = self.results.get_mut(self.shown) else {
            return;
        };
        let Some(Offer::Rename(fix)) = pane.offer.take() else {
            return;
        };

        let start = pane.statement.start;
        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range(start + fix.range.start..start + fix.range.end, cx);
            editor.replace(fix.insert, window, cx);
            editor.focus(window, cx);
        });
        cx.notify();
    }

    fn open_elsewhere(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = self.results.get(self.shown) else {
            return;
        };
        let Some(Offer::OpenOn { connection_id, .. }) = &pane.offer else {
            return;
        };

        let connection_id = connection_id.clone();
        let sql = pane.statement.sql.clone();
        let shell = self.shell.clone();
        // The new tab takes the focus from this one, which must not be in an update then
        window.defer(cx, move |window, cx| {
            shell
                .update(cx, |shell, cx| {
                    shell.open_sql(&connection_id, &sql, window, cx);
                })
                .ok();
        });
    }

    fn choose_view(&mut self, view: View, window: &mut Window, cx: &mut Context<Self>) {
        self.view = view;
        self.refresh_output(window, cx);
        cx.notify();
    }

    fn set_output(
        &mut self,
        text: String,
        wraps: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.output.update(cx, |output, cx| {
            output.set_soft_wrap(wraps, window, cx);
            output.set_value(text, window, cx);
        });
    }

    // Called whenever what the view shows can have changed
    fn refresh_output(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._output = None;
        match self.view {
            View::Rows => {}
            View::Messages => {
                let messages = self.messages();
                self.set_output(messages, true, window, cx);
            }
            View::Text => {
                self.set_output(String::new(), false, window, cx);
                let Some(pane) = self.results.get(self.shown) else {
                    return;
                };
                let grid = pane.grid.read(cx).delegate();
                if is_busy(&pane.state) || !grid.has_columns() {
                    return;
                }

                let total = grid.len();
                let (columns, order, rows) = grid.snapshot(TEXT_ROWS);
                let work = cx.background_spawn(async move {
                    text::table(&columns, &order, &rows, total, OUTPUT_BYTES)
                });
                self._output = Some(cx.spawn_in(window, async move |this, cx| {
                    let text = work.await;
                    this.update_in(cx, |this, window, cx| {
                        this.set_output(text, false, window, cx);
                    })
                    .ok();
                }));
            }
        }
    }

    // Of every statement of the run, errors too
    fn messages(&self) -> String {
        let is_numbered = self.results.len() > 1;
        let mut text = String::new();
        for (index, pane) in self.results.iter().enumerate() {
            let error = match &pane.state {
                RunState::Finished {
                    end: End::Failed(error),
                    ..
                } => Some(headline(error)),
                _ => None,
            };
            for message in pane.messages.iter().chain(&error) {
                if text.len() >= OUTPUT_BYTES {
                    text.push_str("More messages left out\n");
                    return text;
                }
                if is_numbered {
                    text.push_str(&format!("{}: ", self.dropped + index + 1));
                }
                text.push_str(message);
                text.push('\n');
            }
        }
        if text.is_empty() && !self.results.iter().any(|pane| is_busy(&pane.state)) {
            text.push_str("No messages");
        }

        text
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if !self.is_running() {
            self.exporter.update(cx, Exporter::stop);
        }
        let is_sent = |pane: &ResultPane| matches!(pane.state, RunState::Running { .. });
        // The running statement can finish before the server hears of it, and the next must not start
        if let Some(index) = self.results.iter().position(is_sent) {
            self.total = self.dropped + index + 1;
        }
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

    fn more(&mut self, rows: usize, cx: &mut Context<Self>) {
        if let Some(pane) = self.results.get_mut(self.shown)
            && let Some(control) = &pane.control
        {
            control.more(rows);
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

        picker("connection", self.connection.shown_name(), cx).dropdown_menu(
            move |mut menu, _, cx| {
                let choices = shell
                    .read_with(cx, |shell, _| shell.connection_names())
                    .unwrap_or_default();
                for (connection_id, name) in choices {
                    let shell = shell.clone();
                    menu = menu.item(menu_item(name).checked(connection_id == current).on_click(
                        move |_, window, cx| {
                            shell
                                .update(cx, |shell, cx| {
                                    shell.connect_tab(tab_id, &connection_id, window, cx);
                                })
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
            visible(&current)
        };
        let names = catalog.schemas();
        let tab = cx.weak_entity();

        Some(
            picker("schema", label, cx).dropdown_menu(move |menu, _, _| {
                names.iter().fold(menu.scrollable(true), |menu, name| {
                    let tab = tab.clone();
                    let schema = name.clone();
                    menu.item(menu_item(visible(name)).checked(*name == current).on_click(
                        move |_, window, cx| {
                            tab.update(cx, |tab, cx| tab.choose_schema(schema.clone(), window, cx))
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
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.access = Access::ReadOnly;
                        this.disconnect(window, cx);
                    }))
                    .into_any_element(),
            );
        }

        let tab = cx.entity();
        let asks_name = self.connection.kind == ConnectionKind::Production;
        let may_allow = self.may_allow(cx);
        let name = self.unlock_name.clone();
        let label = format!("Type {}", self.connection.shown_name());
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
                    .capture_key_down(ignore_held)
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
        let offline = self.offline(cx);
        let Some(pane) = self.results.get(self.shown) else {
            return div()
                .size_full()
                .children(offline.map(|offline| offline.page(cx)))
                .into_any_element();
        };

        let lost = match &pane.state {
            RunState::Finished {
                end: End::Failed(error),
                ..
            } if error.connection_lost => Some(error),
            _ => None,
        };
        // Rows that were read stay
        let kept = lost.filter(|_| pane.grid.read(cx).delegate().len() > 0);
        let (page, strip) = if lost.is_some() && kept.is_none() {
            (offline, None)
        } else {
            (None, offline)
        };
        let reason = kept.filter(|_| strip.is_none()).map(|error| {
            div()
                .id("lost")
                .flex_none()
                .max_h(px(120.))
                .overflow_y_scroll()
                .px(px(10.))
                .py(px(8.))
                .border_t_1()
                .border_color(palette.line)
                .bg(palette.panel)
                .text_color(palette.error)
                .child(headline(error))
        });
        let note = |id: &'static str, text: &'static str| {
            div()
                .id(id)
                .role(Role::Status)
                .test_support()
                .flex_none()
                .px(px(10.))
                .py(px(8.))
                .border_t_1()
                .border_color(palette.line)
                .bg(palette.panel)
                .child(text)
        };
        let doubt = pane.may_have_written.then(|| {
            note(
                "may-have-written",
                "The connection ended before the server answered. \
                 The statement may have been carried out",
            )
        });
        let closed = pane.is_session_closed.then(|| {
            note(
                "session-closed",
                "The server did not answer the request to stop, so the connection was closed. \
                 An open transaction was rolled back, and temporary tables are gone",
            )
        });
        let has_columns = pane.grid.read(cx).delegate().has_columns();
        let body = match &pane.state {
            _ if self.view == View::Messages => self.output_view(cx).into_any_element(),
            _ if let Some(offline) = &page => offline.page(cx).into_any_element(),
            RunState::Finished {
                end: End::Failed(error),
                ..
            } if kept.is_none() => self.error(pane, error, palette, cx).into_any_element(),
            _ if self.view == View::Text => self.output_view(cx).into_any_element(),
            _ if has_columns => GridView(pane.grid.clone()).into_any_element(),
            _ => div().into_any_element(),
        };

        v_flex()
            .size_full()
            .min_h_0()
            .child(self.result_bar(pane, palette, cx))
            .child(div().flex_1().min_h_0().child(body))
            .children(self.strip(pane, palette, cx))
            .children(self.exporter.update(cx, |exporter, cx| exporter.strip(cx)))
            .children(strip.map(|offline| offline.strip(cx)))
            .children(reason)
            .children(doubt)
            .children(closed)
            .into_any_element()
    }

    fn output_view(&self, cx: &mut Context<Self>) -> Div {
        let view = Editor::new(&self.output)
            .readonly(true)
            .appearance(false)
            .h(relative(1.))
            .aria_label(if self.view == View::Messages {
                "Messages"
            } else {
                "Result as text"
            });

        self.text_menu(&self.output, view, cx)
    }

    fn result_bar(&self, pane: &ResultPane, palette: Palette, cx: &mut Context<Self>) -> Div {
        let selected = match self.view {
            View::Rows => 0,
            View::Text => 1,
            View::Messages => 2,
        };
        let views = segments(
            "view",
            ["Result", "Text", "Messages"],
            selected,
            cx,
            |this: &mut Self, index, window, cx| {
                let view = [View::Rows, View::Text, View::Messages][index];
                this.choose_view(view, window, cx);
            },
        );
        let numbers = (self.results.len() > 1).then(|| {
            segments(
                "results",
                (1..=self.results.len()).map(|number| (self.dropped + number).to_string()),
                self.shown,
                cx,
                |this: &mut Self, index, window, cx| {
                    this.shown = index;
                    this.refresh_output(window, cx);
                    cx.notify();
                },
            )
        });
        let can_export = self.whole_grid(cx).is_some();
        let can_copy = self.can_copy(cx);
        let copy = icon_button("copy-output", IconName::Copy, false, cx)
            .tooltip("Copy")
            .disabled(!can_copy)
            .on_click(cx.listener(|this, _, _, cx| this.copy_result(cx)));
        let export = self
            .exporter
            .update(cx, |exporter, cx| exporter.button(can_export, cx));
        let status = self.exporter.update(cx, |exporter, cx| exporter.status(cx));

        h_flex()
            .h(px(36.))
            .flex_none()
            .pl(px(8.))
            .pr(px(6.))
            .gap(px(8.))
            .border_b_1()
            .border_color(palette.line)
            .child(views)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(8.))
                    .children(numbers.map(|numbers| {
                        div()
                            .id("numbers")
                            .min_w_0()
                            .overflow_x_scroll()
                            .pl(px(8.))
                            .border_l_1()
                            .border_color(palette.line)
                            .child(numbers)
                    }))
                    .when(self.results.len() > 1, |title| {
                        title.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_size(px(12.))
                                .text_color(palette.muted)
                                .child(pane.label.clone()),
                        )
                    }),
            )
            .child(status)
            .child(
                div()
                    .flex_none()
                    .text_color(palette.muted)
                    .child(pane.summary(cx)),
            )
            .child(h_flex().flex_none().gap(px(4.)).child(copy).child(export))
    }

    fn strip(&self, pane: &ResultPane, palette: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let note = |text: String| {
            div()
                .flex_1()
                .min_w_0()
                .text_color(palette.muted)
                .child(text)
        };
        let buttons = match &pane.state {
            RunState::AtLimit { .. } => {
                let room = ALL_ROWS.saturating_sub(pane.grid.read(cx).delegate().len());
                let is_capped = room == 0;
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .justify_end()
                    .gap(px(8.))
                    .when(is_capped, |strip| {
                        let cap = grouped(ALL_ROWS);
                        strip.child(note(format!(
                            "Load all stops at {cap} rows. Each click now reads 1,000 more"
                        )))
                    })
                    .child(
                        normal(Button::new("more"))
                            .label("Load 1,000 more")
                            .on_click(cx.listener(|this, _, _, cx| this.more(MORE_ROWS, cx))),
                    )
                    .child(
                        normal(Button::new("all"))
                            .ghost()
                            .label("Load all")
                            .disabled(is_capped)
                            .on_click(cx.listener(move |this, _, _, cx| this.more(room, cx))),
                    )
            }
            RunState::Closed { why, .. } if *why != Closed::AtLimit => h_flex()
                .flex_1()
                .min_w_0()
                .gap(px(8.))
                .child(note(match why {
                    Closed::Expired => format!("Closed after {} s", pane.hold.as_secs()),
                    _ => "Closed".to_string(),
                }))
                .child(
                    normal(Button::new("again"))
                        .icon(Lucide::Play)
                        .label("Run again")
                        .on_click(cx.listener(|this, _, window, cx| this.run_again(window, cx))),
                ),
            _ => return None,
        };

        Some(
            h_flex()
                .min_h(px(37.))
                .flex_none()
                .pl(px(10.))
                .pr(px(6.))
                .py(px(4.))
                .border_t_1()
                .border_color(palette.line)
                .bg(palette.panel)
                .child(buttons),
        )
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
        let is_refused_write = self.access == Access::ReadOnly && refuses_writes(error);
        let offer = pane.offer.as_ref().map(|offer| {
            let name = |name: &str| -> String { name.chars().take(BUTTON_NAME_CHARS).collect() };
            match offer {
                Offer::Rename(fix) => normal(Button::new("rename"))
                    .label(format!("Use {}", name(&fix.insert)))
                    .on_click(cx.listener(|this, _, window, cx| this.rename_table(window, cx))),
                Offer::OpenOn { name: other, .. } => normal(Button::new("elsewhere"))
                    .ghost()
                    .label(format!("Open on {}", name(other)))
                    .on_click(cx.listener(|this, _, window, cx| this.open_elsewhere(window, cx))),
            }
        });
        let allow = is_refused_write.then(|| {
            normal(Button::new("allow-writes"))
                .icon(Lucide::LockOpen)
                .label("Allow writes…")
                .on_click(cx.listener(|this, _, window, cx| this.open_unlock(true, window, cx)))
        });

        v_flex()
            .id("error")
            .size_full()
            .overflow_y_scroll()
            .p(px(20.))
            .gap(px(8.))
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(cx.theme().mono_font_size)
            .child(div().text_color(palette.error).child(headline(error)))
            .children(
                [place, error.detail.clone(), error.hint.clone()]
                    .into_iter()
                    .flatten()
                    .map(|line| div().text_color(palette.muted).child(line)),
            )
            .when(allow.is_some() || offer.is_some(), |content| {
                content.child(
                    h_flex()
                        .flex_wrap()
                        .gap(px(8.))
                        .font_family(cx.theme().font_family.clone())
                        .children(allow)
                        .children(offer),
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
            .on_action(cx.listener(|this, _: &RunCurrent, window, cx| {
                this.run_current(window, cx);
            }))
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
                                    div()
                                        .size_full()
                                        .capture_action(cx.listener(
                                            |this, _: &IndentInline, window, cx| {
                                                if accept(&this.editor, window, cx) {
                                                    cx.stop_propagation();
                                                }
                                            },
                                        ))
                                        .child(
                                            self.text_menu(
                                                &self.editor,
                                                Editor::new(&self.editor)
                                                    .appearance(false)
                                                    .h(relative(1.))
                                                    .line_height(relative(1.7)),
                                                cx,
                                            ),
                                        ),
                                ),
                        )
                        .child(
                            resizable_panel()
                                .size_range(px(RESULT_MIN)..Pixels::MAX)
                                .child(self.result(palette, cx)),
                        ),
                ),
            )
            .children(self.menu.as_ref().map(CellMenu::layer))
    }
}

// A row of the app's menus, greyed out when it cannot run
fn entry(menu: PopupMenu, label: &'static str, action: Box<dyn Action>, is_on: bool) -> PopupMenu {
    let row_action = action.boxed_clone();

    menu.item(
        PopupMenuItem::element(move |_, cx| {
            let keys = key_text(row_action.as_ref(), cx);
            let row = if is_on {
                option_row(label, keys, cx)
            } else {
                disabled_option_row(label, keys, cx)
            };
            row.h(px(MENU_ROW_HEIGHT))
        })
        .action(action)
        .disabled(!is_on)
        .accessibility_label(label),
    )
}

fn headline(error: &DbError) -> String {
    let code = error
        .code
        .as_ref()
        .map_or_else(String::new, |code| format!("{code}: "));

    format!("ERROR {code}{}", error.message)
}

fn is_busy(state: &RunState) -> bool {
    matches!(state, RunState::Running { .. } | RunState::Waiting)
}

pub fn file_title(path: &Path) -> SharedString {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
        .into()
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
        RunState::AtLimit { millis }
        | RunState::Closed { millis, .. }
        | RunState::Finished { millis, .. } => *millis,
    }
}

fn underline(editor: &mut EditorState, start: usize, message: String) {
    let text = editor.text();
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
    mark(editor, start..end, message);
}

pub fn mark(editor: &mut EditorState, range: Range<usize>, message: String) {
    let text = editor.text().clone();
    let range = text.offset_to_position(range.start)..text.offset_to_position(range.end);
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
    runtime: Runtime,
    connection: Connection,
    login: Login,
    access: Access,
    schema: Option<String>,
) -> Result<Session, DbError> {
    let tunnel = match &login.link {
        None => None,
        Some(link) => Some(tunnel(&runtime, link.clone()).await.map_err(ssh_lost)?),
    };
    let is_file = connection.target.engine() == Engine::Sqlite;
    let (password, keyring_error) = if is_file {
        (None, None)
    } else {
        let keyring = runtime.keyring.clone();
        let destination = tunnel.as_ref().map(|tunnel| tunnel.destination().clone());
        match runtime
            .tokio
            .spawn_blocking(move || login.password(&*keyring, destination.as_ref()))
            .await
        {
            Ok(Ok(password)) => (password, None),
            Ok(Err(error)) => (None, Some(error.to_string())),
            Err(error) => (None, Some(error.to_string())),
        }
    };

    let session = Session::open_in(connection.target, password, access, schema, tunnel);
    abandonable(&runtime, session)
        .await
        .unwrap_or_else(|| {
            Err(DbError {
                message: "the connection task stopped".to_string(),
                connection_lost: true,
                ..DbError::default()
            })
        })
        .map_err(|error| DbError {
            hint: error.hint.or(keyring_error),
            connection_lost: true,
            ..error
        })
}

// Whoever gives up on the work ends it: the set stops its task when it is dropped
pub async fn abandonable<T: Send + 'static>(
    runtime: &Runtime,
    work: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    let mut working = JoinSet::new();
    working.spawn_on(work, &runtime.tokio);

    working.join_next().await.and_then(Result::ok)
}

pub async fn tunnel(runtime: &Runtime, link: Link) -> Result<Tunnel, SshError> {
    let tool = runtime.ssh.clone();
    let keyring = runtime.keyring.clone();
    let opening = async move { link.tunnel(&tool, &keyring).await };

    abandonable(runtime, opening).await.unwrap_or_else(|| {
        Err(SshError {
            step: Step::HostKey,
            text: "the connection task stopped".to_string(),
        })
    })
}

// Without a code, like a server that can not be reached
pub fn ssh_lost(error: SshError) -> DbError {
    DbError {
        message: error.text,
        connection_lost: true,
        ..DbError::default()
    }
}

pub fn engine_label(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => "PG",
        Engine::MySql => "MY",
        Engine::Sqlite => "SQ",
    }
}

fn tab_size(settings: &Settings) -> TabSize {
    TabSize {
        tab_size: settings.number(Setting::TabSize) as usize,
        hard_tabs: false,
    }
}
