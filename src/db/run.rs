use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::{DbError, Leaving, MAX_MESSAGE_CHARS, MAX_VALUE_BYTES, raised};

const HOLD: Duration = Duration::from_secs(30);
const BATCH_ROWS: usize = 200;
const BATCH_AGE: Duration = Duration::from_millis(50);
const BATCH_BYTES: usize = 1024 * 1024;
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

// Behind the type of a column whose numbers the server rounds as it prints them
pub(super) const ROUNDED: &str = " (rounded)";

impl Column {
    pub fn is_rounded(&self) -> bool {
        self.type_name.ends_with(ROUNDED)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cell {
    Null,
    // As the server writes it. In SQLite 1 and '1' are two values of one column
    Number(String),
    Text(String),
    CutText {
        head: String,
        len: usize,
    },
    // is_text marks a text of SQLite that is not UTF-8
    Bytes {
        head: Vec<u8>,
        len: usize,
        is_text: bool,
    },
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

    fn size(&self) -> usize {
        match self {
            Self::Null => 0,
            Self::Number(text) | Self::Text(text) | Self::CutText { head: text, .. } => text.len(),
            Self::Bytes { head, .. } => head.len(),
        }
    }

    pub(super) fn bytes(value: &[u8], cap: usize) -> Self {
        Self::Bytes {
            head: value[..value.len().min(cap)].to_vec(),
            len: value.len(),
            is_text: false,
        }
    }

    pub(super) fn broken_text(value: &[u8], cap: usize) -> Self {
        Self::Bytes {
            head: value[..value.len().min(cap)].to_vec(),
            len: value.len(),
            is_text: true,
        }
    }
}

pub type Row = Vec<Cell>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    Complete { affected: Option<u64> },
    Stopped,
    Cancelled,
    // Stop came when the server had carried the statement out; not all of its rows were read
    CarriedOut,
    Failed(DbError),
}

// What the server answered to a statement that it did not refuse
pub(super) struct Answer {
    pub affected: Option<u64>,
    pub may_have_written: bool,
    // Broken off, although the server called it a success
    pub is_cut: bool,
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

// How many bytes of long values several results may keep together
#[derive(Clone)]
pub struct LongValues(Arc<Share>);

struct Share {
    left: Arc<AtomicUsize>,
    taken: AtomicUsize,
}

impl LongValues {
    pub fn new(bytes: usize) -> Self {
        Self::of(Arc::new(AtomicUsize::new(bytes)))
    }

    fn of(left: Arc<AtomicUsize>) -> Self {
        Self(Arc::new(Share {
            left,
            taken: AtomicUsize::new(0),
        }))
    }

    // For one of the results: what it takes comes back when it is dropped
    pub fn part(&self) -> Self {
        Self::of(self.0.left.clone())
    }

    fn take(&self, bytes: usize) -> bool {
        let is_taken = self
            .0
            .left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(bytes)
            })
            .is_ok();
        if is_taken {
            self.0.taken.fetch_add(bytes, Ordering::Relaxed);
        }

        is_taken
    }

    // What was taken here now comes back only with the other one
    fn pass_to(&self, other: &Self) {
        let taken = self.0.taken.swap(0, Ordering::Relaxed);
        other.0.taken.fetch_add(taken, Ordering::Relaxed);
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let taken = *self.taken.get_mut();
        self.left.fetch_add(taken, Ordering::Relaxed);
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

// How the watcher of a statement has stopped it
#[derive(Clone, Copy, Default)]
pub(super) struct Stopping {
    pub timed_out: bool,
    // One of the cancels can still come to the server
    pub is_unanswered: bool,
}

pub(super) struct Sink {
    // By the user, the timeout or the end of the session; the server may not know yet
    pub stop_asked: watch::Sender<bool>,
    pub cancel_sent: watch::Sender<bool>,
    // The watcher is gone before the statement is over, so nothing else is going to stop it
    pub abandoned: Arc<AtomicBool>,
    pub leaving: Leaving,
    // The rest of a read at the row limit, which the watcher cancels
    pub rest_dropped: watch::Sender<bool>,
    // The statement has ended, so nothing may cancel any more
    pub over: watch::Sender<bool>,
    pub watcher: Option<JoinHandle<Stopping>>,
    pub stopping: Stopping,
    cell_bytes: usize,
    long: LongValues,
    // What the row being read has taken; it comes back unless the row is kept
    row_long: LongValues,
    events: mpsc::Sender<Event>,
    more: mpsc::Receiver<usize>,
    limits: Limits,
    deadline: watch::Sender<Option<tokio::time::Instant>>,
    sent: usize,
    batch: Vec<Row>,
    batch_bytes: usize,
    flushed: Instant,
    stopped: bool,
}

pub(super) fn channel(
    limits: Limits,
    cell_bytes: usize,
    long: LongValues,
    leaving: Leaving,
) -> (Run, Sink, watch::Receiver<bool>) {
    // One row of whole long values can be a batch of many megabytes
    let batches = if cell_bytes > BATCH_BYTES {
        1
    } else {
        BATCHES_IN_FLIGHT
    };
    let (events, receive_events) = mpsc::channel(batches);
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
        stop_asked: watch::Sender::new(false),
        cancel_sent: watch::Sender::new(false),
        abandoned: Arc::default(),
        leaving,
        rest_dropped: watch::Sender::new(false),
        over: watch::Sender::new(false),
        watcher: None,
        stopping: Stopping::default(),
        row_long: long.part(),
        long,
        events,
        more: wait_more,
        limits,
        deadline: watch::channel(None).0,
        sent: 0,
        batch: Vec::new(),
        batch_bytes: 0,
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

    pub fn drop_rest(&self) {
        self.rest_dropped
            .send_if_modified(|is_dropped| !std::mem::replace(is_dropped, true));
    }

    pub fn is_rest_dropped(&self) -> bool {
        *self.rest_dropped.borrow()
    }

    // To be called once the statement has ended and before anything else is sent: a cancel that is
    // still on its way would hit that. False when one of them stays on its way
    pub async fn settle(&mut self) -> bool {
        self.over.send_replace(true);
        if let Some(watcher) = self.watcher.take() {
            self.stopping = watcher.await.unwrap_or_default();
        }
        // Nothing is left to cancel, so what is still sent does not wait for it
        self.cancel_sent.send_replace(true);

        !self.stopping.is_unanswered
    }

    // Cancelled, and nobody is left to read the rest
    pub fn is_left(&self) -> bool {
        *self.cancel_sent.borrow() && self.leaving.is_set()
    }

    // A statement that was not sent yet must not start any more
    pub fn is_unwanted(&self) -> bool {
        *self.cancel_sent.borrow() || self.leaving.is_set()
    }

    // The cap of a cell, and what is left for those that are longer
    pub fn room(&self) -> (usize, usize) {
        (self.cell_bytes, self.long.0.left.load(Ordering::Relaxed))
    }

    // How many bytes of a value to keep
    pub fn cap(&mut self, len: usize) -> usize {
        // No more rows are kept, so nothing of this one is copied
        if self.stopped {
            return 0;
        }

        let whole = len.min(MAX_VALUE_BYTES);
        if whole <= self.cell_bytes || !self.row_long.take(whole) {
            return self.cell_bytes;
        }

        whole
    }

    pub async fn columns(&mut self, columns: Vec<Column>) {
        self.send(Event::Columns(columns)).await;
    }

    // False once no more rows are wanted
    pub async fn row(&mut self, row: Row) -> bool {
        self.stopped |= self.is_left();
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
                Some(rows) = self.more.recv() => Some(rows),
                // Not before the cancel is sent: a write would go on to its end and commit
                _ = raised(&self.cancel_sent) => None,
                _ = tokio::time::sleep(self.limits.hold) => None,
            };
            let Some(rows) = wanted else {
                self.row_long = self.long.part();
                self.stopped = true;
                return false;
            };
            self.limits.rows = rows;
            self.set_deadline();
            self.sent = 0;
        }

        self.sent += 1;
        self.row_long.pass_to(&self.long);
        self.batch_bytes += row.iter().map(Cell::size).sum::<usize>();
        self.batch.push(row);
        if self.batch.len() >= BATCH_ROWS
            || self.batch_bytes >= BATCH_BYTES
            || self.flushed.elapsed() >= BATCH_AGE
        {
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
        let was_stopped = self.stopped;
        self.flush().await;
        if self.stopped && !was_stopped {
            // The last rows found no reader, and an export must not take the result for whole
            return;
        }
        tokio::select! {
            biased;
            _ = self.events.send(Event::Finished(end)) => {}
            () = left(&self.leaving, &self.cancel_sent) => {}
        }
    }

    async fn flush(&mut self) {
        self.flushed = Instant::now();
        self.batch_bytes = 0;
        if !self.batch.is_empty() {
            let rows = std::mem::take(&mut self.batch);
            self.send(Event::Rows(rows)).await;
        }
    }

    async fn send(&mut self, event: Event) {
        let is_sent = tokio::select! {
            biased;
            sent = self.events.send(event) => sent.is_ok(),
            () = left(&self.leaving, &self.cancel_sent) => false,
        };
        if !is_sent {
            raised(&self.cancel_sent).await;
            self.stopped = true;
        }
    }
}

// Nobody reads the events any more, and a full channel would hold the statement up
async fn left(leaving: &Leaving, cancel_sent: &watch::Sender<bool>) {
    leaving.wait().await;
    raised(cancel_sent).await;
}
