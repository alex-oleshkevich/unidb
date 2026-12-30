use std::time::Instant;

use gpui_kit::component::table::TableState;
use gpui_kit::{App, AppContext as _, Context, Entity, SharedString, Window};

use super::grid::{Grid, grid_state};
use super::query_tab::QueryTab;
use crate::completion::TableFix;
use crate::db::{Control, End};

const LABEL_CHARS: usize = 120;

pub enum RunState {
    Waiting,
    Running { since: Instant, stopping: bool },
    AtLimit { millis: u128 },
    // Closed at the row limit: there was more to read
    Closed { why: Closed, millis: u128 },
    Finished { end: End, millis: u128 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Closed {
    // The next statement did not wait for it
    AtLimit,
    Expired,
    // Its session ended: another connection or schema, or writes allowed or locked
    Disconnected,
}

// What a failed statement can be answered with
pub enum Offer {
    Rename(TableFix),
    OpenOn { connection_id: String, name: String },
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
    pub messages: Vec<String>,
    pub offer: Option<Offer>,
}

impl ResultPane {
    pub fn new(statement: Statement, window: &mut Window, cx: &mut Context<QueryTab>) -> Self {
        let grid = cx.new(|cx| grid_state(Grid::default(), window, cx));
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
            messages: Vec::new(),
            offer: None,
        }
    }

    pub fn summary(&self, cx: &App) -> String {
        let rows = self.grid.read(cx).delegate().len();
        match &self.state {
            RunState::Waiting => String::new(),
            RunState::Running { since, .. } => {
                format!("{:.1} s", since.elapsed().as_secs_f32())
            }
            RunState::AtLimit { millis } | RunState::Closed { millis, .. } => {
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
