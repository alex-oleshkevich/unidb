use std::collections::HashMap;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, Div, EventEmitter, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, Pixels, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use rever_ui::Palette;
use serde_json::{Map, Value};

use super::theme::Colors;

use crate::db::{self, Cell, Row};

const CHAR_WIDTH: f32 = 8.;
const CELL_PADDING: f32 = 18.;
const MIN_WIDTH: f32 = 72.;
const MAX_WIDTH: f32 = 320.;
const ICON_WIDTH: f32 = 17.;
const ARROW_WIDTH: f32 = 14.;
pub const ROW_HEIGHT: f32 = 24.;
pub const HEADER_HEIGHT: f32 = 28.;
const MEASURED_ROWS: usize = 100;
const SHOWN_CHARS: usize = 300;
const SHOWN_BYTES: usize = 32;
const TYPE_CHARS: usize = 200;

#[derive(Clone, Copy)]
pub enum GridEvent {
    Sort(usize),
    Menu(usize),
}

impl EventEmitter<GridEvent> for TableState<Grid> {}

pub struct Header {
    pub icon: Option<Lucide>,
    pub type_name: String,
}

#[derive(Default)]
pub struct Grid {
    pub selected: Option<(usize, usize)>,
    pub is_done: bool,
    // The place of the first row in the whole table
    pub first_row: usize,
    // Only a table sorts by a click on a header
    is_table: bool,
    pub hides_types: bool,
    pub sorted: Vec<(String, bool)>,
    pub headers: HashMap<String, Header>,
    columns: Vec<db::Column>,
    // The column shown at each place, changed by dragging a header; a hidden one is not here
    order: Vec<usize>,
    pinned: usize,
    // The next page keeps the widths of this one
    is_measured: bool,
    widths: Vec<f32>,
    rows: Vec<Row>,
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
        self.columns = columns;
        self.rows.clear();
        self.selected = None;
        self.is_done = false;
    }

    fn header_width(&self, column: &db::Column) -> f32 {
        let has_icon = self
            .headers
            .get(&column.name)
            .is_some_and(|header| header.icon.is_some());
        let icon = if has_icon { ICON_WIDTH } else { 0. };
        let arrow = if self.is_table { ARROW_WIDTH } else { 0. };

        (width(column.name.chars().count()) + icon + arrow).min(MAX_WIDTH)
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
        match place {
            Some(_) if self.order.len() == 1 => {}
            Some(place) => {
                self.order.remove(place);
                self.pinned -= usize::from(place < self.pinned);
            }
            None => {
                let next = self.order[self.pinned..]
                    .iter()
                    .position(|shown| *shown > column)
                    .map_or(self.order.len(), |place| place + self.pinned);
                self.order.insert(next, column);
            }
        }
        self.selected = None;
    }

    pub fn is_pinned(&self, shown_column: usize) -> bool {
        (1..=self.pinned).contains(&shown_column)
    }

    pub fn toggle_pin(&mut self, name: &str) {
        let Some(place) = self.place_of(name).map(|place| place - 1) else {
            return;
        };

        let column = self.order.remove(place);
        if place < self.pinned {
            self.pinned -= 1;
            self.order.insert(self.pinned, column);
        } else {
            self.order.insert(self.pinned, column);
            self.pinned += 1;
        }
        self.selected = None;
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
            for (cell, current) in row.iter().zip(&mut self.widths) {
                *current = current.max(width(shown(cell).chars().count()));
            }
        }
        self.rows.extend(rows);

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

    pub fn row_json(&self, row: usize) -> Option<String> {
        let row = self.rows.get(row)?;
        let mut object = Map::new();
        for column in &self.order {
            let value = match &row[*column] {
                Cell::Null => Value::Null,
                // A number JSON would round stays text
                Cell::Text(text) if self.is_number(*column) => serde_json::from_str(text)
                    .ok()
                    .filter(|number: &Value| {
                        serde_json::to_string(number).is_ok_and(|json| json == *text)
                    })
                    .unwrap_or_else(|| text.as_str().into()),
                Cell::Text(text) => text.as_str().into(),
                Cell::Bytes { head, len } if head.len() == *len => hex::encode(head).into(),
                // Half a value must not pass for the whole one
                Cell::CutText { .. } | Cell::Bytes { .. } => return None,
            };
            object.insert(self.columns[*column].name.clone(), value);
        }

        Some(Value::Object(object).to_string())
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
                .children(arrow.map(|arrow| {
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(palette.faint)
                        .child(arrow)
                })),
        )
    }

    fn is_number(&self, index: usize) -> bool {
        let name = self.columns[index].type_name.as_str();
        [
            "int", "serial", "numeric", "decimal", "float", "double", "real", "money", "number",
        ]
        .iter()
        .any(|number| name.contains(number))
            && !name.starts_with('_')
            && !name.contains("interval")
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
            let selected = self.selected.and_then(|(_, place)| self.data_column(place));
            let column = self.order.remove(from);
            let to = to.saturating_sub(1).min(self.order.len());
            self.order.insert(to, column);

            if let Some((_, place)) = &mut self.selected
                && let Some(moved) = self.order.iter().position(|next| Some(*next) == selected)
            {
                *place = moved + 1;
            }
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
        let is_selected = self.selected.is_some_and(|(selected, _)| selected == row);
        let text = div()
            .size_full()
            .px(px(8.))
            .line_height(px(ROW_HEIGHT - 1.))
            .truncate()
            .border_r_1()
            .border_b_1()
            .border_color(line)
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(cx.theme().mono_font_size)
            .when(is_selected, |text| text.bg(cx.global::<Colors>().soft));
        if column == 0 {
            return text
                .when(!is_selected, |text| text.bg(palette.panel))
                .text_size(px(12.))
                .text_color(palette.faint)
                .child((self.first_row + row + 1).to_string());
        }
        let text = text.when(self.selected == Some((row, column)), |text| {
            text.border_2()
                .px(px(6.))
                .line_height(px(ROW_HEIGHT - 4.))
                .border_color(palette.accent)
        });

        let Some(cell) = self.cell(row, column) else {
            return text;
        };
        let color = match cell {
            Cell::Null | Cell::Bytes { .. } => palette.faint,
            Cell::Text(_) | Cell::CutText { .. } => palette.text,
        };
        text.text_color(color)
            .when(matches!(cell, Cell::Null), |text| text.italic())
            .child(shown(cell))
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
        self.cell(row, column).map(|cell| shown(cell).into())
    }

    fn cell_text(&self, row: usize, column: usize, _: &App) -> String {
        self.cell(row, column).and_then(whole).unwrap_or_default()
    }
}

// The value to copy; none when only its beginning was read
pub fn whole(cell: &Cell) -> Option<String> {
    match cell {
        Cell::Null => Some(String::new()),
        Cell::Text(text) => Some(text.clone()),
        Cell::Bytes { head, len } if head.len() == *len => Some(hex::encode(head)),
        Cell::CutText { .. } | Cell::Bytes { .. } => None,
    }
}

pub fn short(name: &str) -> String {
    name.chars().take(TYPE_CHARS).collect()
}

fn width(chars: usize) -> f32 {
    (chars as f32 * CHAR_WIDTH + CELL_PADDING).clamp(MIN_WIDTH, MAX_WIDTH)
}

fn shown(cell: &Cell) -> String {
    let line = |text: &str| -> String {
        text.chars()
            .take(SHOWN_CHARS)
            .map(|next| if next.is_control() { ' ' } else { next })
            .collect()
    };

    match cell {
        Cell::Null => "NULL".to_string(),
        Cell::Text(text) => line(text),
        Cell::CutText { head, .. } => format!("{}…", line(head)),
        Cell::Bytes { head, len } => {
            let hex = hex::encode(&head[..head.len().min(SHOWN_BYTES)]);
            let more = if *len > SHOWN_BYTES { "…" } else { "" };
            format!("0x{hex}{more}")
        }
    }
}
