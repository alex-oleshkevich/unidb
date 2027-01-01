use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Entity, EventEmitter, FocusHandle, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseButton, ParentElement as _, Render, ScrollHandle, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use rever_ui::{Palette, icon_button};

use super::controls::normal;
use super::dialogs::{DialogEvent, dialog_foot, dialog_frame, dialog_head};
use super::grid::{Grid, short};
use super::table_tab::TableTab;
use super::{CloseForm, MoveColumnDown, MoveColumnUp};

// Every change shows in the table behind at once
pub struct ColumnOrder {
    tab: Entity<TableTab>,
    selected: usize,
    focus: FocusHandle,
    scroll: ScrollHandle,
}

impl EventEmitter<DialogEvent<()>> for ColumnOrder {}

impl ColumnOrder {
    pub fn new(tab: Entity<TableTab>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle().tab_stop(true);
        focus.focus(window, cx);
        // The table can be read again meanwhile
        cx.observe(&tab, |_, _, cx| cx.notify()).detach();
        let grid = tab.read(cx).grid.read(cx).delegate();
        let selected = grid
            .selected
            .map_or(0, |(_, place)| place.saturating_sub(1));
        let scroll = ScrollHandle::new();
        scroll.scroll_to_item(selected);

        Self {
            tab,
            selected,
            focus,
            scroll,
        }
    }

    fn change(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Grid)) {
        self.tab
            .update(cx, |tab, cx| tab.change_columns(cx, change));
        cx.notify();
    }

    fn select(&mut self, place: usize, cx: &mut Context<Self>) {
        self.selected = place;
        self.scroll.scroll_to_item(place);
        cx.notify();
    }

    fn shift(&mut self, is_down: bool, cx: &mut Context<Self>) {
        let place = self.selected;
        let grid = self.tab.read(cx).grid.clone();
        if !grid.read(cx).delegate().can_shift(place, is_down) {
            return;
        }

        self.change(cx, |grid| grid.shift(place, is_down));
        self.select(if is_down { place + 1 } else { place - 1 }, cx);
    }

    fn toggle_pin(&mut self, cx: &mut Context<Self>) {
        let grid = self.tab.read(cx).grid.clone();
        let columns = grid.read(cx).delegate().shown_columns();
        let Some((name, _)) = columns.get(self.selected) else {
            return;
        };

        self.change(cx, |grid| grid.toggle_pin(name));
        let place = grid.read(cx).delegate().place_of(name);
        self.select(place.map_or(0, |place| place - 1), cx);
    }

    fn on_key(&mut self, event: &KeyDownEvent, count: usize, cx: &mut Context<Self>) {
        let last = count.saturating_sub(1);
        match event.keystroke.key.as_str() {
            "up" => self.select(self.selected.saturating_sub(1), cx),
            "down" => self.select((self.selected + 1).min(last), cx),
            "home" => self.select(0, cx),
            "end" => self.select(last, cx),
            "space" => self.toggle_pin(cx),
            "enter" => cx.emit(DialogEvent::Closed),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for ColumnOrder {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let grid = self.tab.read(cx).grid.read(cx).delegate();
        let columns = grid.shown_columns();
        self.selected = self.selected.min(columns.len().saturating_sub(1));
        let can_go_up = grid.can_shift(self.selected, false);
        let can_go_down = grid.can_shift(self.selected, true);
        let is_pinned = columns
            .get(self.selected)
            .is_some_and(|(_, is_pinned)| *is_pinned);
        let count = columns.len();
        let has_focus = self.focus.is_focused(window);

        let rows = columns
            .into_iter()
            .enumerate()
            .map(|(place, (name, is_pinned))| {
                let is_selected = place == self.selected;
                h_flex()
                    .id(("column", place))
                    .h(px(26.))
                    .flex_none()
                    .px(px(10.))
                    .gap(px(8.))
                    .when(is_selected, |row| row.bg(palette.active))
                    .when(!is_selected, |row| row.hover(|row| row.bg(palette.hover)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| this.select(place, cx)),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(short(&name)))
                    .when(is_pinned, |row| {
                        row.child(
                            Icon::new(Lucide::Pin)
                                .size(px(13.))
                                .flex_none()
                                .text_color(palette.muted),
                        )
                    })
            });
        let list = v_flex()
            .id("column-order")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(move |this, event, _, cx| this.on_key(event, count, cx)))
            .max_h(px(320.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .py(px(4.))
            .border_1()
            .border_color(if has_focus {
                cx.theme().ring
            } else {
                gpui_kit::transparent_black()
            })
            .children(rows);

        dialog_frame(400., cx)
            .key_context("ConnectionForm ColumnOrder")
            .on_action(cx.listener(|_, _: &CloseForm, _, cx| cx.emit(DialogEvent::Closed)))
            .on_action(cx.listener(|this, _: &MoveColumnUp, _, cx| this.shift(false, cx)))
            .on_action(cx.listener(|this, _: &MoveColumnDown, _, cx| this.shift(true, cx)))
            .child(dialog_head(palette).child("Order columns"))
            .child(list)
            .child(
                dialog_foot(palette)
                    .child(
                        icon_button("column-up", Lucide::ArrowUp, false, cx)
                            .tooltip("Move up (Alt+Up)")
                            .accessibility_label("Move up")
                            .disabled(!can_go_up)
                            .on_click(cx.listener(|this, _, _, cx| this.shift(false, cx))),
                    )
                    .child(
                        icon_button("column-down", Lucide::ArrowDown, false, cx)
                            .tooltip("Move down (Alt+Down)")
                            .accessibility_label("Move down")
                            .disabled(!can_go_down)
                            .on_click(cx.listener(|this, _, _, cx| this.shift(true, cx))),
                    )
                    .child(
                        normal(Button::new("column-pin"))
                            .outline()
                            .label(if is_pinned { "Unpin" } else { "Pin" })
                            .tooltip("Space")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_pin(cx))),
                    )
                    .child(div().flex_1())
                    .child(
                        normal(Button::new("done"))
                            .primary()
                            .label("Done")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DialogEvent::Closed))),
                    ),
            )
    }
}
