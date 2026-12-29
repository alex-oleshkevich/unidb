use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, IntoElement, ParentElement as _, Pixels, SharedString, Styled as _, Window, div,
    px,
};
use rever_ui::Palette;
use serde_json::{Map, Value};

use crate::db::{self, Cell, Row};

const CHAR_WIDTH: f32 = 8.;
const CELL_PADDING: f32 = 20.;
const MIN_WIDTH: f32 = 72.;
const MAX_WIDTH: f32 = 320.;
const MEASURED_ROWS: usize = 100;
const SHOWN_CHARS: usize = 300;
const SHOWN_BYTES: usize = 32;

#[derive(Default)]
pub struct Grid {
    columns: Vec<db::Column>,
    // The column shown at each place, changed by dragging a header
    order: Vec<usize>,
    widths: Vec<f32>,
    rows: Vec<Row>,
}

impl Grid {
    pub fn set_columns(&mut self, columns: Vec<db::Column>) {
        self.widths = columns
            .iter()
            .map(|column| width(column.name.chars().count()))
            .collect();
        self.order = (0..columns.len()).collect();
        self.columns = columns;
        self.rows.clear();
    }

    // True when a column became wider
    pub fn push(&mut self, rows: Vec<Row>) -> bool {
        let measured = MEASURED_ROWS.saturating_sub(self.rows.len());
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

    fn data_column(&self, shown_column: usize) -> Option<usize> {
        self.order.get(shown_column.checked_sub(1)?).copied()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn has_columns(&self) -> bool {
        !self.columns.is_empty()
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
            self.columns.len() + 1
        }
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, index: usize, _: &App) -> Column {
        let Some(index) = self.data_column(index) else {
            return Column::new("row", "")
                .width(px(56.))
                .text_right()
                .fixed_left()
                .movable(false)
                .resizable(false)
                .selectable(false);
        };

        let column = Column::new(index.to_string(), self.columns[index].name.clone())
            .width(px(self.widths[index]));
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
            let column = self.order.remove(from);
            let to = to.saturating_sub(1).min(self.order.len());
            self.order.insert(to, column);
        }
    }

    fn render_td(
        &mut self,
        row: usize,
        column: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let palette = *cx.global::<Palette>();
        let text = div()
            .truncate()
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(cx.theme().mono_font_size);
        if column == 0 {
            return text.text_color(palette.faint).child((row + 1).to_string());
        }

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
            .child("No rows")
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
