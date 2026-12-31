use gpui_kit::component::menu::PopupMenu;
use gpui_kit::component::table::{TableEvent, TableState};
use gpui_kit::{
    App, ClipboardItem, Context, DismissEvent, Entity, FocusHandle, Focusable as _, IntoElement,
    ParentElement as _, Pixels, Point, Subscription, Window, anchored, deferred, px,
};

use super::ShowValue;
use super::controls::menu_item;
use super::grid::{Grid, whole};

// A table that selects cells keeps the right click to itself, so no menu around it opens
pub struct CellMenu {
    menu: Entity<PopupMenu>,
    position: Point<Pixels>,
    focus: FocusHandle,
    _closed: Subscription,
}

impl CellMenu {
    // The focus goes back to what the menu was opened on
    pub fn open<V: 'static>(
        focus: FocusHandle,
        position: Point<Pixels>,
        menu: Entity<PopupMenu>,
        window: &mut Window,
        cx: &mut Context<V>,
        closed: fn(&mut V, &mut Context<V>),
    ) -> Self {
        let focus_before = focus.clone();
        let subscription = cx.subscribe_in(
            &menu,
            window,
            move |this, _, _: &DismissEvent, window, cx| {
                closed(this, cx);
                focus_before.focus(window, cx);
                cx.notify();
            },
        );
        menu.focus_handle(cx).focus(window, cx);
        cx.notify();

        Self {
            menu,
            position,
            focus,
            _closed: subscription,
        }
    }

    pub fn close(self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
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
        ("Copy row as JSON", grid.shown_json(row)),
        (
            "Copy column name",
            grid.column_name(column).map(str::to_string),
        ),
    ]
}

pub fn open_value(menu: PopupMenu) -> PopupMenu {
    let open = menu_item("Open value")
        .on_click(|_, window, cx| window.dispatch_action(Box::new(ShowValue), cx));

    menu.item(open).separator()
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

// Everything around the rows follows one cell, so they never stay without it
pub fn follow(table: &Entity<TableState<Grid>>, event: &TableEvent, cx: &mut App) {
    match event {
        TableEvent::ColumnWidthsChanged(widths) => {
            table.update(cx, |grid, _| grid.delegate_mut().resized(widths));
        }
        // The first column numbers the rows
        TableEvent::SelectCell(row, 0) => {
            table.update(cx, |grid, cx| grid.set_selected_cell(*row, 1, cx));
        }
        TableEvent::SelectCell(row, column) => table.update(cx, |grid, cx| {
            let rows = grid.delegate_mut();
            rows.selected = Some((*row, *column));
            rows.inspected = None;
            cx.notify();
        }),
        // Escape clears the kit's selection, and then the arrow keys select nothing
        TableEvent::ClearSelection => table.update(cx, reselect),
        // The kit can drop a column before the row numbers, which stay first
        TableEvent::MoveColumn(..) => table.update(cx, |grid, cx| {
            grid.refresh(cx);
            reselect(grid, cx);
        }),
        _ => {}
    }
}

// The kit keeps the old place of the selected cell when the columns change
pub fn reselect(grid: &mut TableState<Grid>, cx: &mut Context<TableState<Grid>>) {
    let rows = grid.delegate();
    if let Some((row, column)) = rows.selected.filter(|(row, _)| *row < rows.len()) {
        grid.set_selected_cell(row, column, cx);
    }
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
