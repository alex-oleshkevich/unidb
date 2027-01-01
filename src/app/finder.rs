use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::actions::Cancel;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::command::{CommandGroup, CommandItem, CommandState};
use gpui_kit::component::{Icon, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, FontWeight,
    HighlightStyle, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, StyledText, Task, Window, div, px, relative,
};
use rever_ui::{Palette, key_text, palette, palette_layer};

use super::OpenScratchpad;
use super::controls::{SMALL_TEXT, small};
use super::history_panel::one_line;
use super::tree::production_dot;
use crate::completion::{fuzzy, matched};
use crate::project::query_texts;

const MAX_SHOWN: usize = 100;
const DETAIL_CHARS: usize = 80;

pub enum Pick {
    Table { entry: usize, table: usize },
    Query(PathBuf),
    Scratchpad,
    Past(i64),
    Command(Box<dyn Action>),
}

pub struct Found {
    pub icon: Lucide,
    pub label: SharedString,
    pub detail: SharedString,
    pub is_production: bool,
    pub pick: Pick,
}

struct QueryText {
    start: SharedString,
    lowercase: String,
}

pub enum FinderEvent {
    Picked(usize),
    NewQuery(usize),
    Closed,
}

pub struct Finder {
    pub all: Vec<Rc<Found>>,
    texts: HashMap<PathBuf, QueryText>,
    shown: Vec<usize>,
    query: String,
    placeholder: &'static str,
    command: Entity<CommandState>,
    // The read of the commands of the history, in the palette that lists them
    history: Option<Task<()>>,
}

impl EventEmitter<FinderEvent> for Finder {}

impl Finder {
    pub fn new(
        all: Vec<Found>,
        queries: Vec<PathBuf>,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let command = cx.new(|cx| CommandState::new(window, cx));
        command.read(cx).focus_handle(cx).focus(window, cx);
        let mut this = Self {
            all: all.into_iter().map(Rc::new).collect(),
            texts: HashMap::new(),
            shown: Vec::new(),
            query: String::new(),
            placeholder,
            command,
            history: None,
        };
        this.search("", cx);
        this.read(queries, cx);

        this
    }

    pub fn lists_history(&self) -> bool {
        self.history.is_some()
    }

    // A read still under way is dropped: it may bring back what is deleted since
    pub fn read_history(&mut self, read: Task<()>) {
        self.history = Some(read);
    }

    // What takes a while to read comes after the rest is shown
    pub fn show_history(&mut self, commands: impl Iterator<Item = Found>, cx: &mut Context<Self>) {
        self.all
            .retain(|found| !matches!(found.pick, Pick::Past(_)));
        self.all.extend(commands.map(Rc::new));
        let query = self.query.clone();
        self.search(&query, cx);
    }

    // The palette opens at once, and the texts join it when they are read
    fn read(&self, queries: Vec<PathBuf>, cx: &mut Context<Self>) {
        let work = cx.background_spawn(async move {
            let texts = query_texts(&queries);
            queries
                .into_iter()
                .zip(texts)
                .filter_map(|(path, text)| {
                    let text = text?;
                    let text = QueryText {
                        start: first_words(&text).into(),
                        lowercase: one_line(&text).to_lowercase(),
                    };
                    Some((path, text))
                })
                .collect::<HashMap<_, _>>()
        });
        cx.spawn(async move |this, cx| {
            let texts = work.await;
            this.update(cx, |this, cx| {
                this.texts = texts;
                let query = this.query.clone();
                this.search(&query, cx);
            })
            .ok();
        })
        .detach();
    }

    fn text(&self, found: &Found) -> Option<&QueryText> {
        match &found.pick {
            Pick::Query(path) => self.texts.get(path),
            Pick::Table { .. } | Pick::Scratchpad | Pick::Past(_) | Pick::Command(_) => None,
        }
    }

    fn search(&mut self, query: &str, cx: &mut Context<Self>) {
        let mut score = fuzzy(query);
        let words = one_line(query).to_lowercase();
        let mut scored: Vec<(u32, usize)> = self
            .all
            .iter()
            .enumerate()
            .filter_map(|(index, found)| {
                let in_text = || self.text(found)?.lowercase.contains(&words).then_some(0);
                let score = score(&found.label).or_else(in_text)?;
                Some((score, index))
            })
            .collect();
        if !query.is_empty() {
            scored.sort_by_key(|(score, index)| (Reverse(*score), self.all[*index].label.len()));
        }
        self.shown = scored
            .into_iter()
            .map(|(_, index)| index)
            .take(MAX_SHOWN)
            .collect();
        self.query = query.to_string();
        cx.notify();
    }

    fn selected(&self, cx: &App) -> Option<usize> {
        let place = self.command.read(cx).selected_index()?;
        self.shown.get(place.row).copied()
    }
}

impl Render for Finder {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.weak_entity();
        let searched = this.clone();
        let dismissed = this.clone();
        let items = self.shown.iter().map(|index| {
            let found = self.all[*index].clone();
            let marks = matched(&self.query, &found.label);
            let start = self.text(&found).map(|text| text.start.clone());
            CommandItem::new()
                .label(found.label.clone())
                .child(move |_, cx| found_row(&found, start.clone(), &marks, cx))
        });
        let list = palette(&self.command, window)
            .placeholder(self.placeholder)
            .filterable(false)
            .group(CommandGroup::new().items(items))
            .on_query(move |query, _, cx| {
                searched.update(cx, |this, cx| this.search(query, cx)).ok();
            })
            .on_confirm(move |place, _, cx| {
                this.update(cx, |this, cx| {
                    if let Some(index) = this.shown.get(place.row) {
                        cx.emit(FinderEvent::Picked(*index));
                    }
                })
                .ok();
            });

        let open = cx.weak_entity();
        let query = cx.weak_entity();
        let tables: Vec<bool> = self
            .shown
            .iter()
            .map(|index| matches!(self.all[*index].pick, Pick::Table { .. }))
            .collect();
        let list = list.footer(move |command, _, cx| {
            let palette = *cx.global::<Palette>();
            let open = open.clone();
            let query = query.clone();
            // The list is being drawn, so its own state is the argument and reading the entity panics
            let place = command.selected_index().map(|place| place.row);
            let is_table = place.is_some_and(|row| tables.get(row) == Some(&true));

            h_flex()
                .justify_end()
                .gap(px(4.))
                .p(px(5.))
                .border_t_1()
                .border_color(palette.line)
                .when(is_table, |foot| {
                    foot.child(
                        small(Button::new("finder-query"))
                            .ghost()
                            .label("New query")
                            .on_click(move |_, _, cx| {
                                query
                                    .update(cx, |this, cx| {
                                        if let Some(index) = this.selected(cx) {
                                            cx.emit(FinderEvent::NewQuery(index));
                                        }
                                    })
                                    .ok();
                            }),
                    )
                })
                .child(
                    small(Button::new("finder-open"))
                        .ghost()
                        .label("Open")
                        .on_click(move |_, _, cx| {
                            open.update(cx, |this, cx| {
                                if let Some(index) = this.selected(cx) {
                                    cx.emit(FinderEvent::Picked(index));
                                }
                            })
                            .ok();
                        }),
                )
        });

        div()
            .size_full()
            // The kit clears the search on the first Escape and closes on the second
            .capture_action(cx.listener(|_, _: &Cancel, _, cx| {
                cx.stop_propagation();
                cx.emit(FinderEvent::Closed);
            }))
            .child(palette_layer(
                list,
                move |_, cx| {
                    dismissed
                        .update(cx, |_, cx| cx.emit(FinderEvent::Closed))
                        .ok();
                },
                cx,
            ))
    }
}

fn first_words(text: &str) -> String {
    let mut line = String::new();
    for word in text.split_whitespace() {
        if line.chars().count() >= DETAIL_CHARS {
            break;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.extend(word.chars().take(DETAIL_CHARS));
    }

    line
}

fn found_row(
    found: &Found,
    start: Option<SharedString>,
    marks: &[Range<usize>],
    cx: &App,
) -> impl IntoElement + use<> {
    let palette = *cx.global::<Palette>();
    let detail = match &found.pick {
        Pick::Command(action) => key_text(action.as_ref(), cx).unwrap_or_default(),
        Pick::Scratchpad => key_text(&OpenScratchpad, cx).unwrap_or_default(),
        _ => start.unwrap_or(found.detail.clone()),
    };

    h_flex()
        .w_full()
        .min_w_0()
        .gap(px(8.))
        .text_base()
        .child(
            Icon::new(found.icon)
                .size(px(14.))
                .text_color(palette.muted),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(palette.text)
                .child(
                    StyledText::new(found.label.clone()).with_highlights(marks.iter().map(
                        |mark| {
                            let style = HighlightStyle {
                                color: Some(palette.accent),
                                font_weight: Some(FontWeight::SEMIBOLD),
                                ..HighlightStyle::default()
                            };
                            (mark.clone(), style)
                        },
                    )),
                ),
        )
        .when(found.is_production, |row| {
            row.child(production_dot(palette))
        })
        .child(
            div()
                .flex_none()
                .max_w(relative(0.6))
                .truncate()
                .text_size(SMALL_TEXT)
                .text_color(palette.faint)
                .child(detail),
        )
}
