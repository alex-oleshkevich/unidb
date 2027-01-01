use std::time::{Duration, Instant};

use gpui_kit::component::table::TableState;
use gpui_kit::{App, AppContext as _, Context, Entity, SharedString, Window};

use super::grid::{Grid, grid_state};
use super::query_tab::QueryTab;
use crate::completion::TableFix;
use crate::db::{Control, End, LongValues};
use crate::history::Outcome;
pub use crate::text::grouped;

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
    pub messages: Vec<String>,
    pub offer: Option<Offer>,
    pub only_reads: bool,
    // Its connection ended after it was sent and before its end was heard
    pub may_have_written: bool,
    // It has ended, and its session with it, because a cancel can still come to the server
    pub is_session_closed: bool,
    // How long its run lets it wait at the row limit
    pub hold: Duration,
    // Gives its room for long values back when the result is dropped
    pub _long: Option<LongValues>,
}

impl ResultPane {
    // For a statement that nobody listens to any more; None when its end was heard
    pub fn let_go(&self) -> Option<Outcome> {
        match self.state {
            RunState::Waiting | RunState::Closed { .. } | RunState::Finished { .. } => None,
            RunState::AtLimit { .. } if self.only_reads => Some(Outcome::Done),
            RunState::Running { .. } if self.only_reads || self.control.is_none() => {
                Some(Outcome::Stopped)
            }
            RunState::Running { .. } | RunState::AtLimit { .. } => Some(Outcome::Unknown),
        }
    }

    pub fn new(
        statement: Statement,
        only_reads: bool,
        window: &mut Window,
        cx: &mut Context<QueryTab>,
    ) -> Self {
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
            _long: None,
            messages: Vec::new(),
            offer: None,
            only_reads,
            may_have_written: false,
            is_session_closed: false,
            hold: Duration::ZERO,
        }
    }

    pub fn summary(&self, cx: &App) -> String {
        let rows = self.grid.read(cx).delegate().len();
        match &self.state {
            RunState::Waiting => String::new(),
            RunState::Running { since, .. } => {
                format!("{:.1} s", since.elapsed().as_secs_f32())
            }
            RunState::Closed { millis, .. } if !self.grid.read(cx).delegate().has_columns() => {
                duration(*millis)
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
                    End::CarriedOut => format!("Carried out, first {}", count(rows)),
                    End::Failed(_) => millis,
                }
            }
        }
    }
}

pub fn count(rows: usize) -> String {
    if rows == 1 {
        "1 row".to_string()
    } else {
        format!("{} rows", grouped(rows))
    }
}

pub fn duration(millis: u128) -> String {
    if millis < 1_000 {
        format!("{millis} ms")
    } else {
        format!("{:.1} s", millis as f64 / 1_000.)
    }
}
