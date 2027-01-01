use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::highlighter::SyntaxHighlighter;
use gpui_kit::component::input::{InputEvent, InputState, Rope};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::tree::{TreeItem, TreeState, tree as kit_tree};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable as _,
    HighlightStyle, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, StyledText, Task, Window, div, px, transparent_black,
};
use jiff::Timestamp;
use rever_ui::{Palette, empty_state, icon_button, panel_head};

use super::OpenRow;
use super::clipboard::Claim;
use super::controls::{SMALL_TEXT, heading, menu_item, text_input};
use super::result::duration;
use super::tree::production_dot;
use crate::history::{Command, History, Outcome, Past, Text};
use crate::text::{read_zone, zone};
use crate::visible::visible;

const ROW_HEIGHT: f32 = 44.;
const MESSAGE_CHARS: usize = 500;

pub enum HistoryEvent {
    Open(Text),
    Clear,
    Removed,
}

type Marks = Rc<Vec<(Range<usize>, HighlightStyle)>>;

struct Row {
    past: Past,
    label: SharedString,
}

struct Rows {
    all: Vec<Row>,
    // Of the rows that were on the screen: a list can have thousands
    marks: RefCell<HashMap<i64, Marks>>,
}

pub struct HistoryPanel {
    history: History,
    is_shown: bool,
    search: Entity<InputState>,
    list: Entity<TreeState>,
    rows: Rc<Rows>,
    highlighter: Rc<RefCell<SyntaxHighlighter>>,
    // A write or a Clear that failed
    message: Option<SharedString>,
    // A read that failed, until one succeeds
    unread: Option<SharedString>,
    focus: FocusHandle,
    _load: Option<Task<()>>,
    _removals: Task<()>,
}

impl EventEmitter<HistoryEvent> for HistoryPanel {}

impl HistoryPanel {
    pub fn new(history: History, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search history"));
        cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.reload(cx);
            }
        })
        .detach();
        // The colours are kept with the rows
        cx.observe_global::<Palette>(|this, cx| {
            this.rows.marks.borrow_mut().clear();
            cx.notify();
        })
        .detach();
        // The last commands of a window that closes with the program
        let last = history.clone();
        App::on_app_quit(cx, move |cx| {
            let last = last.clone();
            let work = cx.background_spawn(async move { last.flush() });
            async move {
                work.await.ok();
            }
        })
        .detach();
        // Before the first look at the history, which may already delete some
        let mut removals = history.removals();
        let removals = cx.spawn(async move |this, cx| {
            while removals.changed().await.is_ok() {
                let told = this.update(cx, |this, cx| this.drop_removed(cx));
                if told.is_err() {
                    break;
                }
            }
        });
        let old = history.clone();
        cx.background_spawn(async move { old.tidy().ok() }).detach();

        Self {
            history,
            is_shown: false,
            search,
            list: cx.new(|cx| TreeState::new(cx)),
            rows: Rc::new(Rows::of(Vec::new())),
            highlighter: Rc::new(RefCell::new(SyntaxHighlighter::new("sql"))),
            message: None,
            unread: None,
            focus: cx.focus_handle(),
            _load: None,
            _removals: removals,
        }
    }

    pub fn list(&self) -> &Entity<TreeState> {
        &self.list
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    pub fn show(&mut self, is_shown: bool, cx: &mut Context<Self>) {
        self.is_shown = is_shown;
        self.reload(cx);
    }

    // The write goes on when the tab, the window or this panel is gone
    pub fn record(&self, command: Command, cx: &mut Context<Self>) {
        self.history.push(command);
        let history = self.history.clone();
        let work = cx.background_spawn(async move {
            read_zone();
            history.flush()
        });
        cx.spawn(async move |this, cx| {
            let stored = work.await;
            this.update(cx, |this, cx| match stored {
                Ok(true) => this.reload(cx),
                Ok(false) => {}
                Err(error) => this.fail(&error, cx),
            })
            .ok();
        })
        .detach();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        let history = self.history.clone();
        let work = cx.background_spawn(async move { history.clear() });
        cx.spawn(async move |this, cx| {
            let cleared = work.await;
            this.update(cx, |this, cx| match cleared {
                Ok(()) => this.reload(cx),
                Err(error) => this.fail(&error, cx),
            })
            .ok();
        })
        .detach();
    }

    // The list holds only the start of each text
    pub fn open(&mut self, command_id: i64, cx: &mut Context<Self>) {
        self.read(command_id, cx, |text, cx| cx.emit(HistoryEvent::Open(text)));
    }

    fn copy(&mut self, command_id: i64, cx: &mut Context<Self>) {
        let claim = Claim::new(cx);
        self.read(command_id, cx, move |text, cx| {
            claim.fulfil(text.sql, cx);
        });
    }

    fn read(
        &mut self,
        command_id: i64,
        cx: &mut Context<Self>,
        done: impl FnOnce(Text, &mut Context<Self>) + 'static,
    ) {
        let history = self.history.clone();
        let work = cx.background_spawn(async move { history.text(command_id) });
        cx.spawn(async move |this, cx| {
            let text = work.await;
            this.update(cx, |this, cx| match text {
                Ok(Some(text)) => done(text, cx),
                // Another window cleared it, or its time has passed
                Ok(None) => this.reload(cx),
                Err(error) => {
                    this.unread = Some(told(&error));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn fail(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.message = Some(told(error));
        cx.notify();
    }

    // A hidden panel too, or its rows would show for a moment when it comes back
    fn drop_removed(&mut self, cx: &mut Context<Self>) {
        if self.is_shown || !self.rows.all.is_empty() {
            self.load(cx);
        } else {
            // A first read still under way may bring what is deleted since
            self._load = None;
        }
        cx.emit(HistoryEvent::Removed);
    }

    // Hiding lets a read end: it may be the one that takes deleted rows away
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.message = None;
        if self.is_shown {
            self.load(cx);
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let history = self.history.clone();
        let search = self.search.read(cx).value();
        let work = cx.background_spawn(async move {
            read_zone();
            let past = history.list(search.trim())?;
            anyhow::Ok(past.into_iter().map(Row::of).collect::<Vec<_>>())
        });
        self._load = Some(cx.spawn(async move |this, cx| {
            let rows = work.await;
            this.update(cx, |this, cx| match rows {
                Ok(rows) => {
                    this.unread = None;
                    this.fill(rows, cx);
                }
                // What is on the screen may be deleted already
                Err(error) => {
                    this.unread = Some(told(&error));
                    this.fill(Vec::new(), cx);
                }
            })
            .ok();
        }));
    }

    fn fill(&mut self, rows: Vec<Row>, cx: &mut Context<Self>) {
        let items: Vec<TreeItem> = rows
            .iter()
            .map(|row| TreeItem::new(row.past.command_id.to_string(), row.label.clone()))
            .collect();
        self.rows = Rc::new(Rows::of(rows));
        self.list.update(cx, |list, cx| {
            let selected = list.selected_item().map(|item| item.id.clone());
            list.set_items(items, cx);
            let index = selected.and_then(|row_id| list.index_of(&row_id));
            list.set_selected_index(index, cx);
        });
        cx.notify();
    }

    fn open_selected(&mut self, cx: &mut Context<Self>) {
        let index = self.list.read(cx).selected_index();
        if let Some(row) = index.and_then(|index| self.rows.all.get(index))
            && row.past.head.is_some()
        {
            self.open(row.past.command_id, cx);
        }
    }

    fn rows(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let rows = self.rows.clone();
        let menu_rows = rows.clone();
        let highlighter = self.highlighter.clone();
        let panel = cx.weak_entity();
        let menu_panel = panel.clone();
        let focus = self.list.read(cx).focus_handle(cx);

        kit_tree(&self.list, move |index, _, is_selected, window, cx| {
            let Some(row) = rows.all.get(index) else {
                return ListItem::new(index);
            };
            let has_focus =
                is_selected && focus.is_focused(window) && window.last_input_was_keyboard();
            let marks = row
                .past
                .head
                .is_some()
                .then(|| rows.marks(row, &highlighter, cx));
            let item = shown(index, row, marks, has_focus, cx);
            if row.past.head.is_none() {
                return item;
            }

            let command_id = row.past.command_id;
            let panel = panel.clone();
            item.on_click(move |_, _, cx| {
                panel
                    .update(cx, |panel, cx| panel.open(command_id, cx))
                    .ok();
            })
        })
        .context_menu(move |index, _, menu, _, _| {
            let Some(row) = menu_rows.all.get(index) else {
                return menu;
            };
            let command_id = row.past.command_id;
            let has_text = row.past.head.is_some();
            let item = |label: &'static str, act: fn(&mut Self, i64, &mut Context<Self>)| {
                let panel = menu_panel.clone();
                menu_item(label)
                    .disabled(!has_text)
                    .on_click(move |_, _, cx| {
                        panel
                            .update(cx, |panel, cx| act(panel, command_id, cx))
                            .ok();
                    })
            };

            menu.item(item("Open", Self::open))
                .item(item("Copy SQL", Self::copy))
        })
    }
}

impl Render for HistoryPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let is_empty = self.rows.all.is_empty();
        let clear: Button = icon_button("clear-history", Lucide::Trash, false, cx)
            .accessibility_label("Clear")
            .tooltip("Clear")
            // After a failed read nobody knows that there is nothing to clear
            .disabled(is_empty && self.unread.is_none() && self.search.read(cx).value().is_empty())
            .on_click(cx.listener(|_, _, _, cx| cx.emit(HistoryEvent::Clear)));

        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .child(
                panel_head(cx)
                    .child(heading("History"))
                    .child(div().flex_1())
                    .child(clear),
            )
            .child(
                div().flex_none().p(px(6.)).child(
                    text_input(&self.search)
                        .aria_label("Search history")
                        .prefix(
                            Icon::new(IconName::Search)
                                .size(px(14.))
                                .text_color(palette.faint),
                        ),
                ),
            )
            .children(self.message.clone().or(self.unread.clone()).map(|message| {
                div()
                    .id("history-message")
                    .test_support()
                    .flex_none()
                    .px(px(10.))
                    .pb(px(6.))
                    .text_color(palette.error)
                    .child(message)
            }))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .on_action(cx.listener(|this, _: &OpenRow, _, cx| this.open_selected(cx)))
                    .relative()
                    // Stays when it is empty: it can hold the focus
                    .child(self.rows(cx))
                    .when(
                        is_empty && self.message.is_none() && self.unread.is_none(),
                        |place| {
                            place.child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .child(empty_state("No commands", cx)),
                            )
                        },
                    ),
            )
    }
}

impl Row {
    fn of(past: Past) -> Self {
        let label = match &past.head {
            Some(head) => one_line(head),
            None => visible(&past.connection_name),
        };

        Self {
            past,
            label: label.into(),
        }
    }
}

impl Rows {
    fn of(all: Vec<Row>) -> Self {
        Self {
            all,
            marks: RefCell::default(),
        }
    }

    fn marks(&self, row: &Row, highlighter: &RefCell<SyntaxHighlighter>, cx: &App) -> Marks {
        self.marks
            .borrow_mut()
            .entry(row.past.command_id)
            .or_insert_with(|| {
                let mut highlighter = highlighter.borrow_mut();
                highlighter.update(None, &Rope::from(row.label.as_str()), None);
                Rc::new(highlighter.styles(&(0..row.label.len()), &*cx.theme().highlight_theme))
            })
            .clone()
    }
}

fn told(error: &anyhow::Error) -> SharedString {
    let message: String = format!("{error:#}").chars().take(MESSAGE_CHARS).collect();
    message.into()
}

pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// The time today, and the day too for what is older
pub fn clock(at: i64) -> String {
    let Ok(at) = Timestamp::from_millisecond(at) else {
        return String::new();
    };

    let zone = zone();
    let today = Timestamp::now().to_zoned_datetime(zone.clone()).date();
    let at = at.to_zoned_datetime(zone);
    if at.date() == today {
        at.strftime("%H:%M").to_string()
    } else {
        at.strftime("%b %-d %H:%M").to_string()
    }
}

fn shown(index: usize, row: &Row, marks: Option<Marks>, has_focus: bool, cx: &App) -> ListItem {
    let palette = *cx.global::<Palette>();
    let past = &row.past;
    let result = match past.outcome {
        Outcome::Done => duration(past.millis),
        Outcome::Stopped => "stopped".to_string(),
        Outcome::TimedOut => "timed out".to_string(),
        Outcome::Failed => "failed".to_string(),
        Outcome::Lost => "connection lost".to_string(),
        Outcome::Unknown => "end not known".to_string(),
    };
    let first = match marks {
        Some(marks) => div()
            .min_w_0()
            .truncate()
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(SMALL_TEXT)
            .child(StyledText::new(row.label.clone()).with_highlights(marks.iter().cloned())),
        None => div()
            .min_w_0()
            .truncate()
            .text_color(palette.muted)
            .child(row.label.clone()),
    };

    ListItem::new(index)
        .h(px(ROW_HEIGHT))
        .py_0()
        .px(px(9.))
        .border_1()
        .border_color(if has_focus {
            palette.accent
        } else {
            transparent_black()
        })
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .child(
                    h_flex()
                        .h(px(18.))
                        .gap(px(6.))
                        .when(past.is_production, |line| {
                            line.child(production_dot(palette))
                        })
                        .child(first),
                )
                .child(
                    h_flex()
                        .h(px(18.))
                        .gap(px(6.))
                        .text_size(SMALL_TEXT)
                        .text_color(palette.muted)
                        .child(clock(past.at))
                        .child(
                            div()
                                .when(
                                    matches!(
                                        past.outcome,
                                        Outcome::TimedOut | Outcome::Failed | Outcome::Lost
                                    ),
                                    |result| result.text_color(palette.error),
                                )
                                .child(result),
                        ),
                ),
        )
}
