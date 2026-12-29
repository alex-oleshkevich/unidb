use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::{
    App, Context, IntoElement, ParentElement as _, SharedString, Styled as _, Window, div, px,
};
use rever_ui::Palette;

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
    widths: Vec<f32>,
    rows: Vec<Row>,
}

impl Grid {
    pub fn set_columns(&mut self, columns: Vec<db::Column>) {
        self.widths = columns
            .iter()
            .map(|column| width(column.name.chars().count()))
            .collect();
        self.columns = columns;
        self.rows.clear();
    }

    pub fn push(&mut self, rows: Vec<Row>) {
        let measured = MEASURED_ROWS.saturating_sub(self.rows.len());
        for row in rows.iter().take(measured) {
            for (cell, current) in row.iter().zip(&mut self.widths) {
                *current = current.max(width(shown(cell).chars().count()));
            }
        }
        self.rows.extend(rows);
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
        let Some(index) = index.checked_sub(1) else {
            return Column::new("row", "")
                .width(px(56.))
                .text_right()
                .fixed_left()
                .movable(false)
                .resizable(false)
                .selectable(false);
        };

        let column = Column::new(index.to_string(), self.columns[index].name.clone())
            .width(px(self.widths[index]))
            .movable(false);
        if self.is_number(index) {
            column.text_right()
        } else {
            column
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
        let Some(column) = column.checked_sub(1) else {
            return text.text_color(palette.faint).child((row + 1).to_string());
        };

        let Some(cell) = self.rows.get(row).and_then(|row| row.get(column)) else {
            return text;
        };
        let color = match cell {
            Cell::Null | Cell::Bytes { .. } => palette.faint,
            Cell::Text(_) | Cell::CutText { .. } => palette.text,
        };
        text.text_color(color).child(shown(cell))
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
        let cell = self.rows.get(row)?.get(column.checked_sub(1)?)?;
        Some(shown(cell).into())
    }

    fn cell_text(&self, row: usize, column: usize, _: &App) -> String {
        let cell = column
            .checked_sub(1)
            .and_then(|column| self.rows.get(row)?.get(column));
        match cell {
            Some(Cell::Text(text) | Cell::CutText { head: text, .. }) => text.clone(),
            Some(cell @ Cell::Bytes { .. }) => shown(cell),
            Some(Cell::Null) | None => String::new(),
        }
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
            let hex: String = head
                .iter()
                .take(SHOWN_BYTES)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let more = if *len > SHOWN_BYTES { "…" } else { "" };
            format!("0x{hex}{more}")
        }
    }
}
