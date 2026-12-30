use gpui_kit::component::menu::PopupMenu;
use gpui_kit::component::table::TableState;
use gpui_kit::{
    App, ClipboardItem, Context, DismissEvent, Entity, Focusable as _, IntoElement,
    ParentElement as _, Pixels, Point, Subscription, Window, anchored, deferred, px,
};

use super::controls::menu_item;
use super::grid::{Grid, whole};

// A table that selects cells keeps the right click to itself, so no menu around it opens
pub struct CellMenu {
    menu: Entity<PopupMenu>,
    position: Point<Pixels>,
    _closed: Subscription,
}

impl CellMenu {
    pub fn open<V: 'static>(
        table: Entity<TableState<Grid>>,
        menu: Entity<PopupMenu>,
        window: &mut Window,
        cx: &mut Context<V>,
        closed: fn(&mut V, &mut Context<V>),
    ) -> Self {
        let subscription = cx.subscribe_in(
            &menu,
            window,
            move |this, _, _: &DismissEvent, window, cx| {
                closed(this, cx);
                table.focus_handle(cx).focus(window, cx);
                cx.notify();
            },
        );
        menu.focus_handle(cx).focus(window, cx);
        cx.notify();

        Self {
            menu,
            position: window.mouse_position(),
            _closed: subscription,
        }
    }

    pub fn layer(&self) -> impl IntoElement + use<> {
        deferred(
            anchored()
                .position(self.position)
                .snap_to_window_with_margin(px(8.))
                .child(self.menu.clone()),
        )
        .with_priority(1)
    }
}

pub type Copies = [(&'static str, Option<String>); 3];

pub fn copies(grid: &Grid, row: usize, column: usize) -> Copies {
    [
        ("Copy", grid.cell(row, column).and_then(whole)),
        ("Copy row as JSON", grid.row_json(row)),
        (
            "Copy column name",
            grid.column_name(column).map(str::to_string),
        ),
    ]
}

pub fn copy_items(menu: PopupMenu, copies: Copies) -> PopupMenu {
    copies.into_iter().fold(menu, |menu, (label, text)| {
        let is_disabled = text.is_none();
        let text = text.unwrap_or_default();
        menu.item(
            menu_item(label)
                .disabled(is_disabled)
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                }),
        )
    })
}

pub fn copy_selected(table: &Entity<TableState<Grid>>, cx: &mut App) {
    let grid = table.read(cx);
    let text = grid
        .selected_cell()
        .and_then(|(row, column)| grid.delegate().cell(row, column))
        .and_then(whole);
    if let Some(text) = text {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }
}

// The kit keeps the old place of the selected cell, and a copy would read another column
pub fn column_moved(table: &Entity<TableState<Grid>>, cx: &mut App) {
    table.update(cx, |grid, cx| {
        grid.refresh(cx);
        if grid.selected_cell().is_some()
            && let Some((row, column)) = grid.delegate().selected
        {
            grid.set_selected_cell(row, column, cx);
        }
    });
}

// False when there is nothing to select, or when the rows have the focus already
pub fn focus_rows(table: &Entity<TableState<Grid>>, window: &mut Window, cx: &mut App) -> bool {
    let focus = table.focus_handle(cx);
    if table.read(cx).delegate().len() == 0 || focus.contains_focused(window, cx) {
        return false;
    }

    table.update(cx, |grid, cx| {
        if grid.selected_cell().is_none() {
            // The first column numbers the rows
            grid.set_selected_cell(0, 1, cx);
        }
    });
    focus.focus(window, cx);

    true
}
