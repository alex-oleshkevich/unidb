use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use super::{DbError, MAX_MESSAGE_CHARS};

const HOLD: Duration = Duration::from_secs(30);
const BATCH_ROWS: usize = 200;
const BATCH_AGE: Duration = Duration::from_millis(50);
const BATCHES_IN_FLIGHT: usize = 8;
pub(super) const MAX_MESSAGES: usize = 200;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub rows: usize,
    // How long a result waits at the row limit; zero closes it there
    pub hold: Duration,
    pub timeout: Option<Duration>,
}

impl Limits {
    pub fn of(rows: usize) -> Self {
        Self {
            rows,
            hold: HOLD,
            timeout: None,
        }
    }

    pub fn closed(self) -> Self {
        Self {
            hold: Duration::ZERO,
            ..self
        }
    }
}

// Ends when the statement has used up its time; the time it waits for the user does not count
pub(super) async fn passed(mut deadline: watch::Receiver<Option<tokio::time::Instant>>) {
    loop {
        let ends = *deadline.borrow_and_update();
        let changed = tokio::select! {
            changed = deadline.changed() => changed,
            () = tokio::time::sleep_until(ends.unwrap_or_else(tokio::time::Instant::now)),
                if ends.is_some() => return,
        };
        if changed.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub type_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cell {
    Null,
    // As the server writes it. In SQLite 1 and '1' are two values of one column
    Number(String),
    Text(String),
    CutText { head: String, len: usize },
    Bytes { head: Vec<u8>, len: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Number,
    Text,
    Bytes,
}

impl Cell {
    pub(super) fn text(value: &str, cap: usize) -> Self {
        if value.len() <= cap {
            return Self::Text(value.to_string());
        }

        Self::CutText {
            head: value[..value.floor_char_boundary(cap)].to_string(),
            len: value.len(),
        }
    }

    // A numeric of PostgreSQL can have 147,000 digits
    pub(super) fn number(value: &str, cap: usize) -> Self {
        match Self::text(value, cap) {
            Self::Text(text) => Self::Number(text),
            cut => cut,
        }
    }

    pub(super) fn bytes(value: &[u8], cap: usize) -> Self {
        Self::Bytes {
            head: value[..value.len().min(cap)].to_vec(),
            len: value.len(),
        }
    }
}

pub type Row = Vec<Cell>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    Complete { affected: Option<u64> },
    Stopped,
    Cancelled,
    Failed(DbError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Columns(Vec<Column>),
    Rows(Vec<Row>),
    LimitReached,
    // What the server said besides the result: notices and warnings
    Messages(Vec<String>),
    Finished(End),
}

#[derive(Default)]
pub(super) struct Messages {
    lines: Vec<String>,
    left_out: usize,
}

impl Messages {
    // The server sets the length of each part, so only what is kept gets copied
    pub fn push(&mut self, parts: &[&str]) {
        if self.lines.len() < MAX_MESSAGES {
            let line = parts.iter().flat_map(|part| part.chars());
            self.lines.push(line.take(MAX_MESSAGE_CHARS).collect());
        } else {
            self.left_out += 1;
        }
    }

    pub fn leave_out(&mut self, count: usize) {
        self.left_out += count;
    }

    pub fn take(&mut self) -> Vec<String> {
        let Self {
            mut lines,
            left_out,
        } = std::mem::take(self);
        if left_out > 0 {
            lines.push(format!("{left_out} more messages left out"));
        }

        lines
    }
}

pub struct Run {
    events: mpsc::Receiver<Event>,
    more: mpsc::Sender<usize>,
    cancel: Arc<watch::Sender<bool>>,
    finished: bool,
}

// Weak, so that dropping the run still stops the query
#[derive(Clone)]
pub struct Control {
    more: mpsc::WeakSender<usize>,
    cancel: Weak<watch::Sender<bool>>,
}

impl Control {
    pub fn more(&self, rows: usize) {
        if let Some(more) = self.more.upgrade() {
            let _ = more.try_send(rows);
        }
    }

    pub fn cancel(&self) {
        if let Some(cancel) = self.cancel.upgrade() {
            cancel.send_replace(true);
        }
    }
}

impl Run {
    pub async fn next(&mut self) -> Option<Event> {
        if self.finished {
            return None;
        }

        let event = self.events.recv().await.unwrap_or_else(|| {
            Event::Finished(End::Failed(DbError::lost("the connection is closed")))
        });
        self.finished = matches!(event, Event::Finished(_));

        Some(event)
    }

    pub fn control(&self) -> Control {
        Control {
            more: self.more.downgrade(),
            cancel: Arc::downgrade(&self.cancel),
        }
    }

    pub fn more(&self, rows: usize) {
        self.control().more(rows);
    }

    pub fn cancel(&self) {
        self.control().cancel();
    }
}

pub(super) struct Sink {
    pub cell_bytes: usize,
    events: mpsc::Sender<Event>,
    more: mpsc::Receiver<usize>,
    cancelled: watch::Receiver<bool>,
    limits: Limits,
    deadline: watch::Sender<Option<tokio::time::Instant>>,
    sent: usize,
    batch: Vec<Row>,
    flushed: Instant,
    stopped: bool,
}

pub(super) fn channel(limits: Limits, cell_bytes: usize) -> (Run, Sink, watch::Receiver<bool>) {
    let (events, receive_events) = mpsc::channel(BATCHES_IN_FLIGHT);
    let (more, wait_more) = mpsc::channel(1);
    let (cancel, cancelled) = watch::channel(false);

    let run = Run {
        events: receive_events,
        more,
        cancel: Arc::new(cancel),
        finished: false,
    };
    let sink = Sink {
        cell_bytes,
        events,
        more: wait_more,
        cancelled: cancelled.clone(),
        limits,
        deadline: watch::channel(None).0,
        sent: 0,
        batch: Vec::new(),
        flushed: Instant::now(),
        stopped: false,
    };

    (run, sink, cancelled)
}

impl Sink {
    // A closed run is one that another statement of the same session follows
    pub fn is_closed(&self) -> bool {
        self.limits.hold.is_zero()
    }

    pub fn timeout(&self) -> Option<Duration> {
        self.limits.timeout
    }

    pub fn start(&self) -> watch::Receiver<Option<tokio::time::Instant>> {
        self.set_deadline();
        self.deadline.subscribe()
    }

    fn set_deadline(&self) {
        let ends = self
            .limits
            .timeout
            .map(|it| tokio::time::Instant::now() + it);
        self.deadline.send_replace(ends);
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    pub async fn columns(&mut self, columns: Vec<Column>) {
        self.send(Event::Columns(columns)).await;
    }

    // False once no more rows are wanted
    pub async fn row(&mut self, row: Row) -> bool {
        if self.stopped {
            return false;
        }

        if self.sent == self.limits.rows.max(1) {
            // A request left over from an earlier page must not open this one
            while self.more.try_recv().is_ok() {}
            self.flush().await;
            self.send(Event::LimitReached).await;
            self.deadline.send_replace(None);

            let wanted = tokio::select! {
                more = self.more.recv() => more,
                _ = self.cancelled.wait_for(|cancelled| *cancelled) => None,
                _ = tokio::time::sleep(self.limits.hold) => None,
            };
            let Some(rows) = wanted else {
                self.stopped = true;
                return false;
            };
            self.limits.rows = rows;
            self.set_deadline();
            self.sent = 0;
        }

        self.sent += 1;
        self.batch.push(row);
        if self.batch.len() >= BATCH_ROWS || self.flushed.elapsed() >= BATCH_AGE {
            self.flush().await;
        }

        !self.stopped
    }

    pub async fn messages(&mut self, lines: Vec<String>) {
        if !lines.is_empty() {
            self.flush().await;
            self.send(Event::Messages(lines)).await;
        }
    }

    pub async fn finish(mut self, end: End) {
        self.flush().await;
        let _ = self.events.send(Event::Finished(end)).await;
    }

    async fn flush(&mut self) {
        self.flushed = Instant::now();
        if !self.batch.is_empty() {
            let rows = std::mem::take(&mut self.batch);
            self.send(Event::Rows(rows)).await;
        }
    }

    async fn send(&mut self, event: Event) {
        if self.events.send(event).await.is_err() {
            self.stopped = true;
        }
    }
}
