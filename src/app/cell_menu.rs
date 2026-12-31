use gpui_kit::component::menu::PopupMenu;
use gpui_kit::component::table::{TableEvent, TableState};
use gpui_kit::{
    App, Context, DismissEvent, Entity, FocusHandle, Focusable as _, IntoElement,
    ParentElement as _, Pixels, Point, Subscription, Window, anchored, deferred, px,
};

use super::ShowValue;
use super::clipboard::copy as copy_text;
use super::controls::menu_item;
use super::exporter::Exporter;
use super::grid::{Grid, whole};
use crate::export::{Format, Options};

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

pub fn open_value(menu: PopupMenu) -> PopupMenu {
    let open = menu_item("Open value")
        .on_click(|_, window, cx| window.dispatch_action(Box::new(ShowValue), cx));

    menu.item(open).separator()
}

pub fn copy_items(
    menu: PopupMenu,
    table: &Entity<TableState<Grid>>,
    exporter: &Entity<Exporter>,
    row: usize,
    column: usize,
    cx: &App,
) -> PopupMenu {
    let copy = menu_item("Copy").on_click({
        let (table, exporter) = (table.clone(), exporter.clone());
        move |_, _, cx| copy_marked(&table, &exporter, cx)
    });
    let formats = [
        ("Copy as CSV", Format::Csv),
        ("Copy as JSON", Format::Json),
        ("Copy as JSON Lines", Format::JsonLines),
        ("Copy as SQL", Format::Sql),
        ("Copy as Markdown", Format::Markdown),
    ];
    let menu = formats
        .into_iter()
        .fold(menu.item(copy), |menu, (label, format)| {
            let (table, exporter) = (table.clone(), exporter.clone());
            menu.item(menu_item(label).on_click(move |_, _, cx| {
                copy_as(&table, &exporter, Options::new(format), cx);
            }))
        });

    let grid = table.read(cx).delegate();
    let name = grid.column_name(column).map(str::to_string);
    let is_row_whole = grid.is_row_whole(row);
    let (table, exporter) = (table.clone(), exporter.clone());
    menu.item(
        menu_item("Copy row as JSON")
            .disabled(!is_row_whole)
            .on_click(move |_, _, cx| {
                let only = table.read(cx).delegate().only_row(row);
                exporter.update(cx, |exporter, cx| {
                    exporter.copy(Options::new(Format::JsonLines), only, cx);
                });
            }),
    )
    .item(
        menu_item("Copy column name")
            .disabled(name.is_none())
            .on_click(move |_, _, cx| {
                let name = name.clone().unwrap_or_default();
                copy_text(name, cx);
            }),
    )
}

// One cell goes as it is, several as a sheet takes them
pub fn copy_marked(table: &Entity<TableState<Grid>>, exporter: &Entity<Exporter>, cx: &mut App) {
    let grid = table.read(cx).delegate();
    let (_, order, rows) = grid.marked_rows(true);
    if let ([column], [row]) = (&order[..], &rows[..])
        && let Some(text) = whole(&row[*column])
    {
        copy_text(text, cx);
        return;
    }

    let options = Options {
        has_header: false,
        ..Options::new(Format::Tabs)
    };
    copy_as(table, exporter, options, cx);
}

fn copy_as(
    table: &Entity<TableState<Grid>>,
    exporter: &Entity<Exporter>,
    options: Options,
    cx: &mut App,
) {
    let marked = table.read(cx).delegate().marked_rows(true);
    exporter.update(cx, |exporter, cx| exporter.copy(options, marked, cx));
}

// The cell under a right click is selected, unless it is one of the marked ones
pub fn select_clicked(table: &Entity<TableState<Grid>>, row: usize, column: usize, cx: &mut App) {
    table.update(cx, |table, cx| {
        if !table.delegate().is_marked(row, column) {
            table.set_selected_cell(row, column, cx);
        }
    });
}

// Under the selected cell when a key opened the menu
pub fn menu_position(
    table: &Entity<TableState<Grid>>,
    window: &Window,
    cx: &mut App,
) -> Point<Pixels> {
    table.update(cx, |table, _| {
        let grid = table.delegate_mut();
        let is_keyed = std::mem::take(&mut grid.is_menu_keyed);

        if is_keyed {
            grid.selected_corner.get()
        } else {
            window.mouse_position()
        }
    })
}

// Everything around the rows follows one cell, so they never stay without it
pub fn follow(table: &Entity<TableState<Grid>>, event: &TableEvent, window: &Window, cx: &mut App) {
    match event {
        TableEvent::ColumnWidthsChanged(widths) => {
            table.update(cx, |grid, _| grid.delegate_mut().resized(widths));
        }
        // The first column numbers the rows
        TableEvent::SelectCell(row, 0) => {
            table.update(cx, |grid, cx| grid.set_selected_cell(*row, 1, cx));
        }
        TableEvent::SelectCell(row, column) => table.update(cx, |grid, cx| {
            let is_shift_held = window.modifiers().shift;
            grid.delegate_mut().select(*row, *column, is_shift_held);
            cx.notify();
        }),
        // Escape clears the kit's selection, and then the arrow keys select nothing
        TableEvent::ClearSelection => table.update(cx, |grid, cx| {
            grid.delegate_mut().unmark();
            reselect(grid, cx);
        }),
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
    let rows = grid.delegate_mut();
    if let Some((row, column)) = rows.selected.filter(|(row, _)| *row < rows.len()) {
        rows.keep_marked();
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
