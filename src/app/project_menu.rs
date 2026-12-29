use std::rc::Rc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::Button;
use gpui_kit::component::command::{CommandGroup, CommandItem, CommandState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{Icon, Sizable as _, Size, h_flex};
use gpui_kit::{
    Anchor, App, AppContext as _, Context, Entity, EventEmitter, Focusable as _,
    ParentElement as _, SharedString, Styled as _, Window, px,
};
use rever_ui::{Palette, option_row, palette};

#[derive(Clone)]
pub struct ProjectRow {
    pub icon: Lucide,
    pub label: SharedString,
    pub detail: Option<SharedString>,
    pub is_current: bool,
}

pub enum ProjectPicked {
    Known(usize),
    New,
    OpenFolder,
}

pub struct ProjectMenu {
    command: Entity<CommandState>,
    is_open: bool,
}

impl EventEmitter<ProjectPicked> for ProjectMenu {}

impl ProjectMenu {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            command: cx.new(|cx| CommandState::new(window, cx)),
            is_open: false,
        }
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    fn set_open(&mut self, is_open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.is_open = is_open;
        if is_open {
            self.command
                .update(cx, |command, cx| command.set_query("", window, cx));
        }
        cx.notify();
    }
}

fn item(row: &ProjectRow) -> CommandItem {
    let shown = row.clone();

    CommandItem::new()
        .label(row.label.clone())
        .checked(row.is_current)
        .child(move |_, cx| {
            h_flex()
                .flex_1()
                .min_w_0()
                .gap(px(8.))
                .child(
                    Icon::new(shown.icon)
                        .size(px(14.))
                        .text_color(cx.global::<Palette>().muted),
                )
                .child(option_row(shown.label.clone(), shown.detail.clone(), cx))
        })
}

pub fn project_popover(
    trigger: Button,
    state: &Entity<ProjectMenu>,
    known: Vec<ProjectRow>,
    cx: &App,
) -> Popover {
    let menu = state.read(cx);
    let command = menu.command.clone();
    let focus = command.read(cx).focus_handle(cx);
    let known = Rc::new(known);
    let actions = [
        (Lucide::Plus, "New project"),
        (Lucide::FolderOpen, "Open folder…"),
    ]
    .map(|(icon, label)| ProjectRow {
        icon,
        label: label.into(),
        detail: None,
        is_current: false,
    });
    let opened = state.clone();
    let state = state.clone();

    Popover::new("projects")
        .anchor(Anchor::TopLeft)
        .trigger(trigger)
        .open(menu.is_open)
        .track_focus(&focus)
        .min_w(px(320.))
        .p_0()
        .on_open_change(move |is_open, window, cx| {
            opened.update(cx, |menu, cx| menu.set_open(*is_open, window, cx));
        })
        .content(move |_, window, _| {
            let confirmed = state.clone();
            let cancelled = state.clone();

            palette(&command, window)
                .with_size(Size::Medium)
                .placeholder("Find project")
                .group(CommandGroup::new().items(known.iter().map(item)))
                .separator()
                .group(CommandGroup::new().items(actions.iter().map(item)))
                .on_confirm(move |place, window, cx| {
                    let picked = match (place.section, place.row) {
                        (0, row) => ProjectPicked::Known(row),
                        (_, 0) => ProjectPicked::New,
                        _ => ProjectPicked::OpenFolder,
                    };
                    confirmed.update(cx, |menu, cx| {
                        menu.set_open(false, window, cx);
                        cx.emit(picked);
                    });
                })
                .on_cancel(move |window, cx| {
                    cancelled.update(cx, |menu, cx| menu.set_open(false, window, cx));
                })
        })
}
