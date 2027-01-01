use std::cell::Cell as Shared;
use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::menu::ShowContextMenu;
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, FocusableExt as _, Icon, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, Div, Entity, EventEmitter, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, MouseMoveEvent, ParentElement as _, Pixels, Point, RenderOnce,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Window, canvas, div, px,
};
use rever_ui::Palette;

use super::theme::{Colors, RowHeight};
use super::{MarkAll, MarkDown, MarkLeft, MarkRight, MarkUp};

use crate::db::{self, Cell, Row};
pub use crate::export::is_whole;
use crate::text::CellStyle;
use crate::value::is_number;

// A character of the code font, in parts of its size
const CHAR_WIDTH: f32 = 8. / 13.;
const CELL_PADDING: f32 = 18.;
const MIN_WIDTH: f32 = 72.;
const MAX_WIDTH: f32 = 320.;
const ICON_WIDTH: f32 = 17.;
const ARROW_WIDTH: f32 = 14.;
const ROUNDED_WIDTH: f32 = 58.;
const HEADER_HEIGHT: f32 = 28.;
const MEASURED_ROWS: usize = 100;
const TYPE_CHARS: usize = 200;

#[derive(Clone, Copy)]
pub enum GridEvent {
    Sort(usize),
    Menu(usize),
}

impl EventEmitter<GridEvent> for TableState<Grid> {}

pub fn grid_state(
    grid: Grid,
    window: &mut Window,
    cx: &mut Context<TableState<Grid>>,
) -> TableState<Grid> {
    // The arrow keys and the value panel follow one cell. A second click on it would select its
    // row, and one on a header its column
    TableState::new(grid, window, cx)
        .cell_selectable(true)
        .row_selectable(false)
        .col_selectable(false)
        .row_header(false)
        .sortable(false)
}

#[derive(IntoElement)]
pub struct GridView(pub Entity<TableState<Grid>>);

impl RenderOnce for GridView {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let has_focus =
            self.0.focus_handle(cx).is_focused(window) && window.last_input_was_keyboard();

        let table = &self.0;
        let step = |rows: isize, columns: isize| {
            let table = table.clone();
            move |cx: &mut App| table.update(cx, |table, cx| extend(table, rows, columns, cx))
        };
        let (up, down, left, right) = (step(-1, 0), step(1, 0), step(0, -1), step(0, 1));
        let (all, keyed) = (table.clone(), table.clone());
        let release = |table: &Entity<TableState<Grid>>| {
            let table = table.clone();
            move |cx: &mut App| table.update(cx, |table, _| table.delegate_mut().pressed = None)
        };
        let (begin, end, end_outside) = (release(table), release(table), release(table));

        div()
            .relative()
            .size_full()
            .on_action(move |_: &MarkUp, _, cx| up(cx))
            .on_action(move |_: &MarkDown, _, cx| down(cx))
            .on_action(move |_: &MarkLeft, _, cx| left(cx))
            .on_action(move |_: &MarkRight, _, cx| right(cx))
            .on_action(move |_: &MarkAll, _, cx| all.update(cx, mark_all))
            .on_action(move |_: &ShowContextMenu, _, cx| keyed.update(cx, ask_menu))
            .capture_any_mouse_down(move |_, _, cx| begin(cx))
            .capture_any_mouse_up(move |_, _, cx| end(cx))
            .on_mouse_up_out(MouseButton::Left, move |_, _, cx| end_outside(cx))
            .child(
                DataTable::new(&self.0)
                    .bordered(false)
                    .fixed_cols_border(false)
                    .header_row_height(px(HEADER_HEIGHT))
                    .with_size(px(cx.global::<RowHeight>().0))
                    // The kit's ring lies outside the table, where the pane cuts it off
                    .focus_ring(false),
            )
            .when(has_focus, |view| {
                view.child(
                    div()
                        .absolute()
                        .inset_0()
                        .border_1()
                        .border_color(cx.theme().ring),
                )
            })
    }
}

// The other end of the marked cells stays where it is
fn extend(
    table: &mut TableState<Grid>,
    rows: isize,
    columns: isize,
    cx: &mut Context<TableState<Grid>>,
) {
    let grid = table.delegate();
    let Some((row, column)) = grid.selected.filter(|(row, _)| *row < grid.len()) else {
        return;
    };
    let row = row.saturating_add_signed(rows).min(grid.len() - 1);
    let column = column
        .saturating_add_signed(columns)
        .clamp(1, grid.order.len().max(1));

    mark_to(table, row, column, cx);
    reveal(table, row, column, cx);
}

fn reveal(
    table: &mut TableState<Grid>,
    row: usize,
    column: usize,
    cx: &mut Context<TableState<Grid>>,
) {
    table.scroll_to_row(row, cx);
    // A pinned column is always there, and the kit would scroll to the first one beside it
    if !table.delegate().is_pinned(column) {
        table.scroll_to_col(column, cx);
    }
}

fn mark_to(
    table: &mut TableState<Grid>,
    row: usize,
    column: usize,
    cx: &mut Context<TableState<Grid>>,
) {
    table.delegate_mut().extends = true;
    table.set_selected_cell(row, column, cx);
}

fn mark_all(table: &mut TableState<Grid>, cx: &mut Context<TableState<Grid>>) {
    let grid = table.delegate_mut();
    if grid.len() == 0 {
        return;
    }

    grid.anchor = Some((grid.len() - 1, grid.order.len()));
    mark_to(table, 0, 1, cx);
}

// The same event as a right click on the selected cell, once the cell is painted
fn ask_menu(table: &mut TableState<Grid>, cx: &mut Context<TableState<Grid>>) {
    let grid = table.delegate();
    if let Some((row, column)) = grid.selected.filter(|(row, _)| *row < grid.rows.len()) {
        grid.menu_asked.set(true);
        reveal(table, row, column, cx);
        cx.notify();
    }
}

pub struct Header {
    pub icon: Option<Lucide>,
    pub type_name: String,
}

#[derive(Default)]
pub struct Grid {
    // Tells a cell of these rows from the same place in the rows before
    pub version: usize,
    pub selected: Option<(usize, usize)>,
    // The other corner of the marked cells; none when only one is selected
    anchor: Option<(usize, usize)>,
    // The next selected cell keeps the anchor
    extends: bool,
    // Where the mouse button went down
    pressed: Option<(usize, usize)>,
    // A column looked at in the selected row that may have no cell on the screen
    pub inspected: Option<usize>,
    pub is_done: bool,
    // The menu about to open was asked for with a key
    pub is_menu_keyed: bool,
    // A key asked for the menu of a cell that is still to be painted
    menu_asked: Rc<Shared<bool>>,
    // Where the selected cell was painted last
    pub selected_corner: Rc<Shared<Point<Pixels>>>,
    // The place of the first row in the whole table
    pub first_row: usize,
    // Only a table sorts by a click on a header
    is_table: bool,
    pub hides_types: bool,
    style: CellStyle,
    pub sorted: Vec<(String, bool)>,
    pub headers: HashMap<String, Header>,
    columns: Vec<db::Column>,
    // The column shown at each place, changed by dragging a header; a hidden one is not here
    order: Vec<usize>,
    pinned: usize,
    // The next page keeps the widths of this one
    is_measured: bool,
    widths: Vec<f32>,
    // Shared with the text view, which is written in the background
    rows: Vec<Arc<Row>>,
}

impl Grid {
    pub fn for_table() -> Self {
        Self {
            is_table: true,
            ..Self::default()
        }
    }

    pub fn set_columns(&mut self, columns: Vec<db::Column>) {
        let names = |columns: &[db::Column]| -> Vec<String> {
            columns.iter().map(|column| column.name.clone()).collect()
        };
        self.is_measured = !columns.is_empty() && names(&columns) == names(&self.columns);
        if !self.is_measured {
            self.widths = columns
                .iter()
                .map(|column| self.header_width(column))
                .collect();
            self.order = (0..columns.len()).collect();
            self.pinned = 0;
        }
        self.version += 1;
        self.columns = columns;
        self.rows.clear();
        self.selected = None;
        self.anchor = None;
        self.pressed = None;
        self.inspected = None;
        self.menu_asked.set(false);
        self.is_done = false;
    }

    fn header_width(&self, column: &db::Column) -> f32 {
        let has_icon = self
            .headers
            .get(&column.name)
            .is_some_and(|header| header.icon.is_some());
        let icon = if has_icon { ICON_WIDTH } else { 0. };
        let arrow = if self.is_table { ARROW_WIDTH } else { 0. };

        let sign = if column.is_rounded() {
            ROUNDED_WIDTH
        } else {
            0.
        };

        (width(column.name.chars().count(), self.style.code_size) + icon + arrow + sign)
            .min(MAX_WIDTH)
    }

    // Every column with its name and whether it is shown
    pub fn all_columns(&self) -> Vec<(String, bool)> {
        self.columns
            .iter()
            .enumerate()
            .map(|(index, column)| (column.name.clone(), self.order.contains(&index)))
            .collect()
    }

    // Rows that came since the menu opened may no longer have the column
    pub fn toggle(&mut self, name: &str) {
        let Some(column) = self.columns.iter().position(|column| column.name == name) else {
            return;
        };

        let place = self.order.iter().position(|shown| *shown == column);
        self.reorder(|this| match place {
            Some(_) if this.order.len() == 1 => {}
            Some(place) => {
                this.order.remove(place);
                this.pinned -= usize::from(place < this.pinned);
            }
            None => {
                let next = this.order[this.pinned..]
                    .iter()
                    .position(|shown| *shown > column)
                    .map_or(this.order.len(), |place| place + this.pinned);
                this.order.insert(next, column);
            }
        });
    }

    // The marked cells stay the same columns, or only the selected one stays: a column that comes
    // between the ends was never chosen. A hidden end moves inward
    fn reorder(&mut self, change: impl FnOnce(&mut Self)) {
        let ends = [self.selected, self.anchor].map(|cell| cell.map(|(_, place)| place));
        let columns = ends.map(|place| self.data_column(place?));
        let mut marked = self.marked_columns();
        change(self);
        marked.retain(|column| self.order.contains(column));

        let [selected, anchor] = columns.map(|column| self.shown_place(column?));
        if let Some((_, place)) = &mut self.selected {
            let is_last = ends[1].is_some_and(|other| other < *place);
            let next = (*place - usize::from(is_last)).min(self.order.len());
            *place = selected.unwrap_or(next);
        }
        if let Some((_, place)) = &mut self.anchor {
            let is_last = ends[0].is_some_and(|other| other < *place);
            let next = (*place - usize::from(is_last)).min(self.order.len());
            *place = anchor.unwrap_or(next);
        }
        if self.marked_columns() != marked {
            self.anchor = None;
        }
    }

    fn marked_columns(&self) -> Vec<usize> {
        let places = self.marked().map(|(_, places)| places);
        let mut columns: Vec<usize> = places
            .into_iter()
            .flatten()
            .filter_map(|place| self.data_column(place))
            .collect();
        columns.sort_unstable();

        columns
    }

    // The next selected cell is again one end of the marked cells
    pub fn keep_marked(&mut self) {
        self.extends = self.anchor.is_some();
    }

    pub fn unmark(&mut self) {
        self.anchor = None;
    }

    pub fn select(&mut self, row: usize, column: usize, is_shift_held: bool) {
        let extends = std::mem::take(&mut self.extends) || is_shift_held;
        self.anchor = self.anchor.or(self.selected).filter(|_| extends);
        self.selected = Some((row, column));
        self.inspected = None;
        self.menu_asked.set(false);
    }

    pub fn is_pinned(&self, shown_column: usize) -> bool {
        (1..=self.pinned).contains(&shown_column)
    }

    pub fn toggle_pin(&mut self, name: &str) {
        let Some(place) = self.place_of(name).map(|place| place - 1) else {
            return;
        };

        self.reorder(|this| {
            let column = this.order.remove(place);
            if place < this.pinned {
                this.pinned -= 1;
                this.order.insert(this.pinned, column);
            } else {
                this.order.insert(this.pinned, column);
                this.pinned += 1;
            }
        });
    }

    // The columns on the screen with their names, a pinned one with true
    pub fn shown_columns(&self) -> Vec<(String, bool)> {
        self.order
            .iter()
            .enumerate()
            .map(|(place, column)| (self.columns[*column].name.clone(), place < self.pinned))
            .collect()
    }

    // Pinned columns stay before the others, so nothing moves across that line
    pub fn can_shift(&self, place: usize, is_down: bool) -> bool {
        if is_down {
            place + 1 < self.order.len() && place + 1 != self.pinned
        } else {
            place > 0 && place != self.pinned
        }
    }

    pub fn shift(&mut self, place: usize, is_down: bool) {
        if self.can_shift(place, is_down) {
            let other = if is_down { place + 1 } else { place - 1 };
            self.reorder(|this| this.order.swap(place, other));
        }
    }

    // Whether the columns have to be laid out again
    pub fn set_style(&mut self, style: CellStyle) -> bool {
        if self.style == style {
            return false;
        }

        self.style = style;
        for row in self.rows.iter().take(MEASURED_ROWS) {
            for ((cell, column), current) in row.iter().zip(&self.columns).zip(&mut self.widths) {
                let text = self.style.shown(cell, &column.type_name);
                *current = current.max(width(text.chars().count(), self.style.code_size));
            }
        }

        true
    }

    // True when a column became wider
    pub fn push(&mut self, rows: Vec<Row>) -> bool {
        let measured = if self.is_measured {
            0
        } else {
            MEASURED_ROWS.saturating_sub(self.rows.len())
        };
        let widths = self.widths.clone();
        for row in rows.iter().take(measured) {
            for ((cell, column), current) in row.iter().zip(&self.columns).zip(&mut self.widths) {
                let text = self.style.shown(cell, &column.type_name);
                *current = current.max(width(text.chars().count(), self.style.code_size));
            }
        }
        self.rows.extend(rows.into_iter().map(Arc::new));

        widths != self.widths
    }

    pub fn resized(&mut self, shown: &[Pixels]) {
        for (column, width) in self.order.iter().zip(shown.iter().skip(1)) {
            self.widths[*column] = width.as_f32();
        }
    }

    pub fn cell(&self, row: usize, shown_column: usize) -> Option<&Cell> {
        let column = self.data_column(shown_column)?;
        self.rows.get(row)?.get(column)
    }

    pub fn column_name(&self, shown_column: usize) -> Option<&str> {
        let column = self.data_column(shown_column)?;
        Some(&self.columns[column].name)
    }

    // The row and the place of its column among all columns, hidden ones too
    pub fn selected_place(&self) -> Option<(usize, usize)> {
        let (row, shown_column) = self.selected?;
        let column = match self.inspected {
            Some(column) => column,
            None => self.data_column(shown_column)?,
        };

        (row < self.rows.len()).then_some((row, column))
    }

    pub fn shown_place(&self, column: usize) -> Option<usize> {
        let place = self.order.iter().position(|shown| *shown == column)?;
        Some(place + 1)
    }

    pub fn columns(&self) -> &[db::Column] {
        &self.columns
    }

    pub fn row(&self, row: usize) -> Option<&Row> {
        self.rows.get(row).map(Arc::as_ref)
    }

    // The columns, those on the screen in their order, and the first rows
    pub fn snapshot(&self, rows: usize) -> (Vec<db::Column>, Vec<usize>, Vec<Arc<Row>>) {
        let first = self.rows[..self.rows.len().min(rows)].to_vec();

        (self.columns.clone(), self.order.clone(), first)
    }

    pub fn cell_named(&self, row: usize, name: &str) -> Option<&Cell> {
        let column = self.columns.iter().position(|column| column.name == name)?;
        self.rows.get(row)?.get(column)
    }

    // Like `snapshot`, with one row
    pub fn only_row(&self, row: usize) -> (Vec<db::Column>, Vec<usize>, Vec<Arc<Row>>) {
        let rows = self.rows.get(row).cloned().into_iter().collect();

        (self.columns.clone(), self.order.clone(), rows)
    }

    // Half a value must not pass for the whole one
    pub fn is_row_whole(&self, row: usize) -> bool {
        self.rows
            .get(row)
            .is_some_and(|row| self.order.iter().all(|column| is_whole(&row[*column])))
    }

    // The marked rows and the places of the marked columns; the row numbers are never marked
    pub fn marked(&self) -> Option<(RangeInclusive<usize>, RangeInclusive<usize>)> {
        let (row, column) = self.selected.filter(|(row, _)| *row < self.rows.len())?;
        let (other_row, other_column) = self.anchor.unwrap_or((row, column));

        Some((
            row.min(other_row)..=row.max(other_row),
            column.min(other_column).max(1)..=column.max(other_column).min(self.order.len()),
        ))
    }

    fn has_range(&self) -> bool {
        self.anchor
            .is_some_and(|anchor| Some(anchor) != self.selected)
    }

    pub fn is_marked(&self, row: usize, column: usize) -> bool {
        self.marked()
            .is_some_and(|(rows, columns)| rows.contains(&row) && columns.contains(&column))
    }

    // Like `snapshot`, with the marked rows; and with the marked columns alone for the cells
    pub fn marked_rows(&self, only_cells: bool) -> (Vec<db::Column>, Vec<usize>, Vec<Arc<Row>>) {
        let Some((rows, places)) = self.marked() else {
            return self.snapshot(0);
        };
        let last = (*rows.end()).min(self.rows.len() - 1);
        let order = if only_cells {
            places.filter_map(|place| self.data_column(place)).collect()
        } else {
            self.order.clone()
        };

        (
            self.columns.clone(),
            order,
            self.rows[*rows.start()..=last].to_vec(),
        )
    }

    pub fn place_of(&self, name: &str) -> Option<usize> {
        (1..=self.order.len()).find(|place| self.column_name(*place) == Some(name))
    }

    fn data_column(&self, shown_column: usize) -> Option<usize> {
        self.order.get(shown_column.checked_sub(1)?).copied()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn has_columns(&self) -> bool {
        !self.columns.is_empty()
    }

    fn type_name(&self, shown_column: usize) -> Option<SharedString> {
        let column = &self.columns[self.data_column(shown_column)?];
        let type_name = self
            .headers
            .get(&column.name)
            .map_or(&column.type_name, |header| &header.type_name);

        let text = format!("{} {}", short(&column.name), short(type_name));

        Some(text.trim_end().to_string().into())
    }

    fn header(&self, shown_column: usize, palette: Palette) -> Option<impl IntoElement + use<>> {
        let name = self.column_name(shown_column)?;
        let icon = self.headers.get(name).and_then(|header| header.icon);
        let is_rounded = self
            .data_column(shown_column)
            .is_some_and(|index| self.columns[index].is_rounded());
        let arrow = self
            .sorted
            .iter()
            .find(|(sorted, _)| sorted == name)
            .map(|(_, is_descending)| if *is_descending { "↓" } else { "↑" });

        Some(
            h_flex()
                .min_w_0()
                .gap(px(5.))
                .children(icon.map(|icon| {
                    Icon::new(icon)
                        .size(px(12.))
                        .flex_none()
                        .text_color(palette.faint)
                }))
                .child(div().min_w_0().truncate().child(short(name)))
                .when(is_rounded, |header| {
                    header.child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(palette.muted)
                            .child("rounded"),
                    )
                })
                .children(arrow.map(|arrow| {
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(palette.faint)
                        .child(arrow)
                })),
        )
    }

    fn written(&self, shown_column: usize, cell: &Cell) -> String {
        let type_name = self
            .data_column(shown_column)
            .map_or("", |index| self.columns[index].type_name.as_str());

        self.style.shown(cell, type_name)
    }

    fn is_number(&self, index: usize) -> bool {
        is_number(&self.columns[index].type_name)
    }
}

impl TableDelegate for Grid {
    fn columns_count(&self, _: &App) -> usize {
        // The first column numbers the rows
        if self.columns.is_empty() {
            0
        } else {
            self.order.len() + 1
        }
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, shown_column: usize, _: &App) -> Column {
        let Some(index) = self.data_column(shown_column) else {
            return Column::new("row", "")
                .width(px(52.))
                .p_0()
                .text_right()
                .fixed_left()
                .movable(false)
                .resizable(false)
                .selectable(false);
        };

        let column = Column::new(index.to_string(), self.columns[index].name.clone())
            .p_0()
            .width(px(self.widths[index]))
            .when(self.is_pinned(shown_column), Column::fixed_left);
        if self.is_number(index) {
            column.text_right()
        } else {
            column
        }
    }

    fn move_column(
        &mut self,
        from: usize,
        to: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) {
        if let Some(from) = from.checked_sub(1)
            && from < self.order.len()
        {
            self.reorder(|this| {
                let column = this.order.remove(from);
                let to = to.saturating_sub(1).min(this.order.len());
                this.order.insert(to, column);
            });
        }
    }

    fn render_tr(
        &mut self,
        row: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        // The kit's own line under a row cuts the lines between the cells
        div().id(("row", row)).border_b_0()
    }

    fn render_th(
        &mut self,
        column: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let palette = *cx.global::<Palette>();

        div()
            .h_full()
            .flex_1()
            .min_w_0()
            // The kit keeps 8 px for a sort icon that is never drawn
            .mr(px(-8.))
            .px(px(8.))
            .line_height(px(HEADER_HEIGHT - 1.))
            .truncate()
            .text_left()
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .bg(palette.panel)
            .border_r_1()
            .border_color(palette.line)
            .id(("header", column))
            .children(self.header(column, palette))
            .when_some(
                self.type_name(column).filter(|_| !self.hides_types),
                |header, text| {
                    header.tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
                },
            )
            .when(self.is_table && column > 0, |header| {
                header
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(GridEvent::Sort(column))))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.emit(GridEvent::Menu(column));
                        }),
                    )
            })
    }

    fn render_td(
        &mut self,
        row: usize,
        column: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let line = palette.line.alpha(0.55);
        let row_height = cx.global::<RowHeight>().0;
        // One cell lights up its row, several only themselves
        let is_selected = if self.has_range() {
            self.marked().is_some_and(|(rows, columns)| {
                rows.contains(&row) && (column == 0 || columns.contains(&column))
            })
        } else {
            self.selected.is_some_and(|(selected, _)| selected == row)
        };
        let text = div()
            .size_full()
            .px(px(8.))
            .line_height(px(row_height - 1.))
            .truncate()
            .border_r_1()
            .border_b_1()
            .border_color(line)
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(cx.theme().mono_font_size)
            .when(is_selected, |text| text.bg(cx.global::<Colors>().soft))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |table, _, _, cx| {
                    table.delegate_mut().pressed = Some((row, column.max(1)));
                    cx.notify();
                }),
            )
            // Only while the button is down, because every cell on the screen gets one
            .when(self.pressed.is_some(), |text| {
                text.on_mouse_move(cx.listener(move |table, event: &MouseMoveEvent, _, cx| {
                    let here = (row, column.max(1));
                    let grid = table.delegate_mut();
                    let Some(pressed) = grid.pressed.filter(|_| event.dragging()) else {
                        return;
                    };
                    let is_new = pressed != here || grid.has_range();
                    if is_new && (grid.selected != Some(here) || grid.anchor != Some(pressed)) {
                        grid.anchor = Some(pressed);
                        mark_to(table, row, here.1, cx);
                    }
                }))
            });
        if column == 0 {
            return text
                .when(!is_selected, |text| text.bg(palette.panel))
                .text_size(px(12.))
                .text_color(palette.faint)
                .child((self.first_row + row + 1).to_string());
        }
        let text = text.when(self.selected == Some((row, column)), |text| {
            let (corner, asked) = (self.selected_corner.clone(), self.menu_asked.clone());
            let table = cx.entity();
            let place = canvas(
                move |bounds, window, cx| {
                    corner.set(bounds.bottom_left());
                    if asked.take() {
                        window.defer(cx, move |_, cx| {
                            table.update(cx, |table, cx| {
                                table.delegate_mut().is_menu_keyed = true;
                                cx.emit(TableEvent::RightClickedCell(row, column));
                            });
                        });
                    }
                },
                |_, _, _, _| {},
            );
            text.relative()
                .child(place.absolute().inset_0())
                .border_2()
                .px(px(6.))
                .line_height(px(row_height - 4.))
                .border_color(palette.accent)
        });

        let Some(cell) = self.cell(row, column) else {
            return text;
        };
        let color = match cell {
            Cell::Null | Cell::Bytes { .. } => palette.faint,
            Cell::Number(_) | Cell::Text(_) | Cell::CutText { .. } => palette.text,
        };
        text.text_color(color)
            .when(matches!(cell, Cell::Null), |text| text.italic())
            .child(self.written(column, cell))
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div()
            .p(px(12.))
            .text_color(cx.global::<Palette>().muted)
            .when(self.is_done, |text| text.child("No rows"))
    }

    fn cell_label(&self, row: usize, column: usize, _: &App) -> Option<SharedString> {
        self.cell(row, column)
            .map(|cell| self.written(column, cell).into())
    }

    fn cell_text(&self, row: usize, column: usize, _: &App) -> String {
        self.cell(row, column).and_then(whole).unwrap_or_default()
    }
}

// The value to copy; none when only its beginning was read
pub fn whole(cell: &Cell) -> Option<String> {
    match cell {
        Cell::Null => Some(String::new()),
        Cell::Number(text) | Cell::Text(text) => Some(text.clone()),
        Cell::Bytes { head, len, .. } if head.len() == *len => Some(hex::encode(head)),
        Cell::CutText { .. } | Cell::Bytes { .. } => None,
    }
}

pub fn short(name: &str) -> String {
    name.chars().take(TYPE_CHARS).collect()
}

fn width(chars: usize, code_size: u32) -> f32 {
    let text = chars as f32 * CHAR_WIDTH * code_size as f32;

    (text + CELL_PADDING).clamp(MIN_WIDTH, MAX_WIDTH)
}
