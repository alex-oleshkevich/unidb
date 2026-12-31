use std::cmp::Reverse;
use std::ops::Range;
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
    Styled as _, StyledText, Window, div, px,
};
use rever_ui::{Palette, key_text, palette, palette_layer};

use super::controls::small;
use super::tree::production_dot;
use crate::completion::{fuzzy, matched};

const MAX_SHOWN: usize = 100;

pub enum Pick {
    Table { entry: usize, table: usize },
    Query(usize),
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

pub enum FinderEvent {
    Picked(usize),
    NewQuery(usize),
    Closed,
}

pub struct Finder {
    pub all: Vec<Rc<Found>>,
    shown: Vec<usize>,
    query: String,
    command: Entity<CommandState>,
}

impl EventEmitter<FinderEvent> for Finder {}

impl Finder {
    pub fn new(all: Vec<Found>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let command = cx.new(|cx| CommandState::new(window, cx));
        command.read(cx).focus_handle(cx).focus(window, cx);
        let mut this = Self {
            all: all.into_iter().map(Rc::new).collect(),
            shown: Vec::new(),
            query: String::new(),
            command,
        };
        this.search("", cx);

        this
    }

    // What takes a while to read comes after the rest is shown
    pub fn extend(&mut self, more: impl IntoIterator<Item = Found>, cx: &mut Context<Self>) {
        self.all.extend(more.into_iter().map(Rc::new));
        let query = self.query.clone();
        self.search(&query, cx);
    }

    fn search(&mut self, query: &str, cx: &mut Context<Self>) {
        let mut score = fuzzy(query);
        let mut scored: Vec<(u32, usize)> = self
            .all
            .iter()
            .enumerate()
            .filter_map(|(index, found)| score(&found.label).map(|score| (score, index)))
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
            CommandItem::new()
                .label(found.label.clone())
                .child(move |_, cx| found_row(&found, &marks, cx))
        });
        let list = palette(&self.command, window)
            .placeholder("Command or object")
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

fn found_row(found: &Found, marks: &[Range<usize>], cx: &App) -> impl IntoElement + use<> {
    let palette = *cx.global::<Palette>();
    let detail = match &found.pick {
        Pick::Command(action) => key_text(action.as_ref(), cx).unwrap_or_default(),
        _ => found.detail.clone(),
    };

    h_flex()
        .w_full()
        .min_w_0()
        .gap(px(8.))
        .text_size(px(14.))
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
                .text_size(px(12.))
                .text_color(palette.faint)
                .child(detail),
        )
}
