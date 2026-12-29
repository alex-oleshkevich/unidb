use std::time::Instant;

use gpui_kit::component::table::TableState;
use gpui_kit::{App, AppContext as _, Context, Entity, SharedString, Window};

use super::grid::Grid;
use super::query_tab::QueryTab;
use crate::db::{Control, End};

const LABEL_CHARS: usize = 120;

pub enum RunState {
    Waiting,
    Running { since: Instant, stopping: bool },
    AtLimit { millis: u128 },
    Finished { end: End, millis: u128 },
}

#[derive(Clone)]
pub struct Statement {
    pub sql: String,
    // Where it starts in the text, to place an error
    pub start: usize,
}

pub struct ResultPane {
    pub label: SharedString,
    pub statement: Statement,
    pub grid: Entity<TableState<Grid>>,
    pub state: RunState,
    pub control: Option<Control>,
    pub loads_all: bool,
}

impl ResultPane {
    pub fn new(statement: Statement, window: &mut Window, cx: &mut Context<QueryTab>) -> Self {
        let grid = cx.new(|cx| {
            TableState::new(Grid::default(), window, cx)
                .cell_selectable(true)
                .row_header(false)
                .sortable(false)
        });
        cx.subscribe_in(&grid, window, QueryTab::on_grid_event)
            .detach();
        let label: String = statement
            .sql
            .split_whitespace()
            .flat_map(|word| [word, " "])
            .flat_map(str::chars)
            .take(LABEL_CHARS)
            .collect();

        Self {
            label: label.into(),
            statement,
            grid,
            state: RunState::Waiting,
            control: None,
            loads_all: false,
        }
    }

    pub fn summary(&self, cx: &App) -> String {
        let rows = self.grid.read(cx).delegate().len();
        match &self.state {
            RunState::Waiting => String::new(),
            RunState::Running { since, .. } => {
                format!("{:.1} s", since.elapsed().as_secs_f32())
            }
            RunState::AtLimit { millis } => {
                format!("first {}, {}", count(rows), duration(*millis))
            }
            RunState::Finished { end, millis } => {
                let millis = duration(*millis);
                match end {
                    End::Complete {
                        affected: Some(affected),
                    } => format!("{} changed, {millis}", count(*affected as usize)),
                    End::Complete { affected: None } => format!("{}, {millis}", count(rows)),
                    End::Stopped => format!("first {}, {millis}", count(rows)),
                    End::Cancelled => format!("Stopped, {}", count(rows)),
                    End::Failed(_) => millis,
                }
            }
        }
    }
}

fn count(rows: usize) -> String {
    if rows == 1 {
        "1 row".to_string()
    } else {
        format!("{} rows", grouped(rows))
    }
}

pub fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }

    text
}

pub fn duration(millis: u128) -> String {
    if millis < 1_000 {
        format!("{millis} ms")
    } else {
        format!("{:.1} s", millis as f64 / 1_000.)
    }
}
