mod bridge;
mod copy;
mod mysql;
mod postgres;
mod remote;
mod run;
mod sqlite;
mod target;
mod tls;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Once};
use std::time::{Duration, Instant};

use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot, watch};

pub use copy::{CopyProgress, copy_remote};
pub use remote::{RemoteFile, RemoteFolder, remote_folder};
pub use run::{Cell, Column, Control, End, Event, Limits, LongValues, Row, Run};
pub use target::{
    Access, Engine, Password, Server, Target, TargetError, Tls, TlsMode, is_local_host, names_tls,
};
pub use tls::{CertFile, ClientCert};

use crate::ssh::Tunnel;
use run::{Answer, Sink, Stopping};

pub const MAX_CELL_BYTES: usize = 64 * 1024;
pub const MAX_VALUE_BYTES: usize = 8 * 1024 * 1024;
// A result can not be read again, so its long values stay whole while they fit in here
pub const MAX_RESULT_LONG_BYTES: usize = 256 * 1024 * 1024;

const MAX_MESSAGE_CHARS: usize = 2_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
// The system asks a silent server whether it is there, so a long statement on a live one goes on
const KEEPALIVE_AFTER: Duration = Duration::from_secs(30);
const KEEPALIVE_AGAIN: Duration = Duration::from_secs(10);
const KEEPALIVE_TIMES: u32 = 3;
pub const QUIT_TIMEOUT: Duration = Duration::from_secs(2);
const CANCEL_AGAIN: Duration = Duration::from_millis(50);
const MAX_CANCEL_AGAIN: Duration = Duration::from_secs(1);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(10);
// A session used just now is not asked whether it is there
const PING_AFTER: Duration = Duration::from_secs(1);
const PING_TIMEOUT: Duration = Duration::from_secs(5);

static QUITTING: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::Sender::new(false));
static BUSY: LazyLock<watch::Sender<usize>> = LazyLock::new(|| watch::Sender::new(0));

// A statement that runs, or the request to stop one
struct Busy;

impl Busy {
    fn new() -> Self {
        BUSY.send_modify(|count| *count += 1);
        Self
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.send_modify(|count| *count -= 1);
    }
}

// Only for the end of the program: the statements of every session are stopped, and later ones too
pub fn shut_down(runtime: Runtime) {
    QUITTING.send_replace(true);
    runtime.block_on(async {
        let mut busy = BUSY.subscribe();
        let _ = tokio::time::timeout(QUIT_TIMEOUT, busy.wait_for(|count| *count == 0)).await;
    });

    // Dropping it would wait for a statement that did not stop in time
    runtime.shutdown_background();
}

// The session was closed or the program ends: nobody reads what a statement still gives
#[derive(Clone)]
struct Leaving(watch::Receiver<()>);

impl Leaving {
    fn is_set(&self) -> bool {
        self.0.has_changed().is_err() || *QUITTING.borrow()
    }

    async fn wait(&self) {
        let mut session = self.0.clone();
        tokio::select! {
            // Nothing is ever sent, so this is the end of the session
            _ = session.changed() => {}
            () = raised(&QUITTING) => {}
        }
    }
}

async fn raised(flag: &watch::Sender<bool>) {
    let _ = flag.subscribe().wait_for(|is_raised| *is_raised).await;
}

#[derive(Clone, Debug, Default, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct DbError {
    pub message: String,
    pub code: Option<String>,
    pub detail: Option<String>,
    pub hint: Option<String>,
    // Byte offset in the SQL that was run
    pub position: Option<usize>,
    pub connection_lost: bool,
    // Stopped by unidb at the statement timeout
    pub timed_out: bool,
}

impl DbError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    pub(crate) fn lost(message: impl Into<String>) -> Self {
        Self {
            connection_lost: true,
            ..Self::new(message)
        }
    }

    // A server can send megabytes, and every screen lays the text out
    fn capped(mut self) -> Self {
        let texts = [
            Some(&mut self.message),
            self.detail.as_mut(),
            self.hint.as_mut(),
        ];
        for text in texts.into_iter().flatten() {
            if let Some((end, _)) = text.char_indices().nth(MAX_MESSAGE_CHARS) {
                text.truncate(end);
            }
        }

        self
    }

    pub fn is_login_refused(&self) -> bool {
        matches!(self.code.as_deref(), Some("28P01" | "28000" | "1045"))
    }

    // What PostgreSQL, MySQL and SQLite say of a statement that a cancel has broken off
    fn is_interrupted(&self) -> bool {
        matches!(self.code.as_deref(), Some("57014" | "1317" | "9"))
    }
}

enum Db {
    Postgres(postgres::Postgres),
    MySql(mysql::MySql),
    Sqlite(sqlite::Sqlite),
    Remote(remote::Remote),
}

enum Canceller {
    Postgres(postgres::Canceller),
    MySql(mysql::Canceller),
    Sqlite(sqlite::Canceller),
    Remote(remote::Canceller),
}

impl Db {
    async fn open(
        target: &Target,
        password: Option<&Password>,
        access: Access,
        schema: Option<&str>,
        way: &Way,
    ) -> Result<Self, DbError> {
        if let (Target::Sqlite(path), Some(tunnel)) = (target, &way.tunnel) {
            let remote = remote::Remote::open(tunnel, path, access).await;
            return remote.map(Self::Remote);
        }

        let socket = way.socket().await?;
        let socket = socket.as_deref();
        match target {
            Target::Postgres(server) => {
                postgres::Postgres::open(server, password, access, schema, socket)
                    .await
                    .map(Self::Postgres)
            }
            Target::MySql(server) => mysql::MySql::open(server, password, access, schema, socket)
                .await
                .map(Self::MySql),
            Target::Sqlite(path) => sqlite::Sqlite::open(path, access).map(Self::Sqlite),
        }
    }

    fn canceller(&self) -> Canceller {
        match self {
            Self::Postgres(db) => Canceller::Postgres(db.canceller()),
            Self::MySql(db) => Canceller::MySql(db.canceller()),
            Self::Sqlite(db) => Canceller::Sqlite(db.canceller()),
            Self::Remote(db) => Canceller::Remote(db.canceller()),
        }
    }

    async fn is_alive(&mut self, idle: Duration) -> bool {
        match self {
            Self::Postgres(db) => !db.is_closed(),
            Self::MySql(db) => idle < PING_AFTER || db.answers().await,
            Self::Sqlite(_) => true,
            Self::Remote(db) => idle < PING_AFTER || db.answers().await,
        }
    }

    async fn run(&mut self, sql: &str, sink: &mut Sink) -> Result<Answer, DbError> {
        match self {
            Self::Postgres(db) => db.run(sql, sink).await,
            Self::MySql(db) => db.run(sql, sink).await,
            Self::Sqlite(db) => db.run(sql, sink),
            Self::Remote(db) => db.run(sql, sink).await,
        }
    }
}

// What became of a request to stop a statement
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cancel {
    // Or the server refused it
    NotSent,
    // The server has acted on it, so it hits nothing that is sent from now on
    Landed,
    // It can still come to the server at any time
    Unanswered,
}

impl Canceller {
    // For a driver that holds its thread. The others end with their tasks
    fn interrupt(&self) {
        match self {
            Self::Postgres(_) | Self::MySql(_) => {}
            Self::Sqlite(canceller) => canceller.cancel(),
            Self::Remote(canceller) => canceller.cancel(),
        }
    }

    async fn cancel(&self, over: &mut watch::Receiver<bool>) -> Cancel {
        match self {
            Self::Postgres(canceller) => canceller.cancel(over).await,
            Self::MySql(canceller) => canceller.cancel(over).await,
            // Takes only what runs at this moment
            Self::Sqlite(canceller) => {
                canceller.cancel();
                Cancel::Landed
            }
            // Names the statement, and the server spares any other
            Self::Remote(canceller) => {
                canceller.cancel();
                Cancel::Landed
            }
        }
    }
}

// How a session gets to its server
struct Way {
    tunnel: Option<Tunnel>,
    // None for a file on the server
    place: Option<(String, u16)>,
    // What `ssh` had been refused before this session
    refusals: u64,
}

impl Way {
    fn new(target: &Target, tunnel: Option<Tunnel>) -> Self {
        Self {
            refusals: tunnel.as_ref().map_or(0, Tunnel::refusals),
            tunnel,
            place: target
                .server()
                .map(|server| (server.host.clone(), server.port)),
        }
    }

    async fn socket(&self) -> Result<Option<PathBuf>, DbError> {
        match self.tunnel.as_ref().zip(self.place.as_ref()) {
            None => Ok(None),
            Some((tunnel, (host, port))) => tunnel
                .forward(host, *port)
                .await
                .map(Some)
                .map_err(|error| DbError::lost(error.text)),
        }
    }

    fn set_silent(&self, is_silent: bool) {
        if let Some(tunnel) = &self.tunnel {
            tunnel.set_silent(is_silent);
        }
    }

    // The driver only knows that the connection has closed
    async fn explain(&self, error: DbError) -> DbError {
        let Some(tunnel) = self.tunnel.as_ref().filter(|_| error.code.is_none()) else {
            return error;
        };

        let place = self.place.as_ref();
        let place = place.map(|(host, port)| format!("{host}:{port}"));
        match tunnel.reason(self.refusals, place.as_deref()).await {
            Some(message) => DbError { message, ..error },
            None => error,
        }
    }
}

struct Job {
    sql: String,
    sink: Sink,
    cancelled: watch::Receiver<bool>,
}

enum Request {
    Run(Box<Job>),
    Check(oneshot::Sender<()>),
}

pub struct Session {
    requests: mpsc::UnboundedSender<Request>,
    // Dropped with the session, which stops what it runs
    open: watch::Sender<()>,
}

impl Session {
    pub async fn open(
        target: Target,
        password: Option<Password>,
        access: Access,
    ) -> Result<Self, DbError> {
        Self::open_in(target, password, access, None, None).await
    }

    // The schema that names without one belong to; SQLite has no such choice
    pub async fn open_in(
        target: Target,
        password: Option<Password>,
        access: Access,
        schema: Option<String>,
        tunnel: Option<Tunnel>,
    ) -> Result<Self, DbError> {
        install_crypto();

        let (opened, wait_opened) = oneshot::channel();
        let (requests, mut queue) = mpsc::unbounded_channel::<Request>();
        let session = Self {
            requests,
            open: watch::Sender::new(()),
        };
        let leaving = Leaving(session.open.subscribe());
        tokio::spawn(async move {
            // Kept to the end of the session: a cancel goes through it too
            let way = Way::new(&target, tunnel);
            let open = Db::open(&target, password.as_ref(), access, schema.as_deref(), &way);
            let opening = tokio::select! {
                () = leaving.wait() => return,
                opening = tokio::time::timeout(CONNECT_TIMEOUT, open) => opening,
            };
            let mut db = match opening {
                Ok(Ok(db)) => db,
                Ok(Err(error)) => {
                    let error = way.explain(error).await;
                    let _ = opened.send(Err(error.capped()));
                    return;
                }
                Err(_) => {
                    way.set_silent(true);
                    let _ = opened.send(Err(DbError::lost("the server did not answer in time")));
                    return;
                }
            };
            way.set_silent(false);
            let _ = opened.send(Ok(()));

            let mut last_used = Instant::now();
            while let Some(request) = queue.recv().await {
                let job = match request {
                    Request::Run(job) => *job,
                    Request::Check(alive) => {
                        if !db.is_alive(last_used.elapsed()).await {
                            return;
                        }
                        let _ = alive.send(());
                        continue;
                    }
                };
                // Not at once: without the cancel the driver reads on, and a write commits
                let too_long = async {
                    leaving.wait().await;
                    tokio::time::sleep(CANCEL_TIMEOUT).await;
                };
                let is_usable = tokio::select! {
                    is_usable = perform(&mut db, job, &way, &mut queue) => is_usable,
                    () = too_long => false,
                };
                if !is_usable {
                    if let Db::Postgres(db) = &db {
                        db.hang_up();
                    }
                    return;
                }
                last_used = Instant::now();
            }
        });

        // Dropped here when the caller gives up on connecting, which ends the task
        wait_opened
            .await
            .unwrap_or_else(|_| Err(DbError::lost("the connection task stopped")))?;

        Ok(session)
    }

    // Asked before anything of the user's is sent; a dead session ends here
    pub async fn is_alive(&self) -> bool {
        let (alive, answer) = oneshot::channel();
        let _ = self.requests.send(Request::Check(alive));

        answer.await.is_ok()
    }

    pub fn is_closed(&self) -> bool {
        self.requests.is_closed()
    }

    pub fn run(&self, sql: impl Into<String>, limit: usize) -> Run {
        self.run_within(
            sql,
            Limits::of(limit),
            &LongValues::new(MAX_RESULT_LONG_BYTES),
        )
    }

    // Closed limits end the result there, so that the next statement does not wait
    pub fn run_within(&self, sql: impl Into<String>, limits: Limits, long: &LongValues) -> Run {
        self.start(sql.into(), limits, MAX_CELL_BYTES, long.clone())
    }

    // Long values come cut: a table reads one again when it is looked at
    pub fn run_page(&self, sql: impl Into<String>, limits: Limits) -> Run {
        self.start(sql.into(), limits, MAX_CELL_BYTES, LongValues::new(0))
    }

    // Without the statement timeout: a whole table takes its time, and the user can stop it
    pub fn run_export(&self, sql: impl Into<String>) -> Run {
        let limits = Limits::of(usize::MAX).closed();
        self.start(sql.into(), limits, MAX_VALUE_BYTES, LongValues::new(0))
    }

    // Cells as long as the value panel shows; a second row tells that the first is not the only one
    pub fn run_value(&self, sql: impl Into<String>) -> Run {
        let limits = Limits::of(2).closed();
        self.start(sql.into(), limits, MAX_VALUE_BYTES, LongValues::new(0))
    }

    fn start(&self, sql: String, limits: Limits, cell_bytes: usize, long: LongValues) -> Run {
        let leaving = Leaving(self.open.subscribe());
        let (run, sink, cancelled) = run::channel(limits, cell_bytes, long, leaving);
        let job = Job {
            sql,
            sink,
            cancelled,
        };
        // A failed send drops the sink, and the run ends with a lost connection
        let _ = self.requests.send(Request::Run(Box::new(job)));

        run
    }
}

// What the watcher of a statement holds. The thread that runs the statement waits for its word, and
// a closing runtime drops the watcher before it has said it
struct Watch {
    canceller: Canceller,
    // Never a sender: the watcher ends when the statement's own one is gone
    over: watch::Receiver<bool>,
    cancel_sent: watch::Sender<bool>,
    abandoned: Arc<AtomicBool>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let is_over = *self.over.borrow() || self.over.has_changed().is_err();
        if !is_over {
            self.abandoned.store(true, Ordering::SeqCst);
            self.canceller.interrupt();
        }
        self.cancel_sent.send_replace(true);
    }
}

// False when the session is closed, for nothing else keeps a late cancel from the next statement
async fn perform(
    db: &mut Db,
    job: Job,
    way: &Way,
    queue: &mut mpsc::UnboundedReceiver<Request>,
) -> bool {
    let Job {
        sql,
        mut sink,
        mut cancelled,
    } = job;
    let _busy = Busy::new();
    let leaving = sink.leaving.clone();
    if *cancelled.borrow() || cancelled.has_changed().is_err() || leaving.is_set() {
        sink.finish(End::Cancelled).await;
        return true;
    }

    let timeout = sink.timeout();
    let deadline = sink.start();
    let canceller = db.canceller();
    let mut signal = cancelled.clone();
    let stop_asked = sink.stop_asked.clone();
    let cancel_sent = sink.cancel_sent.clone();
    let mut over = sink.over.subscribe();
    let mut rest_dropped = sink.rest_dropped.subscribe();
    let busy = Busy::new();
    let guard = Watch {
        canceller,
        over: sink.over.subscribe(),
        abandoned: Arc::clone(&sink.abandoned),
        cancel_sent,
    };
    sink.watcher = Some(tokio::spawn(async move {
        let _busy = busy;
        let timed_out = tokio::select! {
            biased;
            _ = over.wait_for(|is_over| *is_over) => return Stopping::default(),
            // An error means the run's owner is gone, which stops the query too
            _ = signal.wait_for(|cancelled| *cancelled) => false,
            () = leaving.wait() => false,
            _ = rest_dropped.wait_for(|is_dropped| *is_dropped) => false,
            () = run::passed(deadline) => true,
        };

        stop_asked.send_replace(true);
        let started = Instant::now();
        let mut pause = CANCEL_AGAIN;
        let mut is_unanswered = false;
        loop {
            let cancel = guard.canceller.cancel(&mut over).await;
            is_unanswered |= cancel == Cancel::Unanswered;
            // A server that takes no cancel must not hold the statement for good
            if cancel == Cancel::Landed || started.elapsed() >= CANCEL_TIMEOUT {
                guard.cancel_sent.send_replace(true);
            }
            // One that came before the statement had started is lost
            tokio::select! {
                biased;
                _ = over.wait_for(|is_over| *is_over) => return Stopping { timed_out, is_unanswered },
                () = tokio::time::sleep(pause) => {}
            }
            pause = (pause * 2).min(MAX_CANCEL_AGAIN);
        }
    }));

    let result = db.run(&sql, &mut sink).await;

    let was_cancelled =
        *cancelled.borrow_and_update() || cancelled.has_changed().is_err() || sink.leaving.is_set();
    let is_usable = sink.settle().await;
    let timed_out = sink.stopping.timed_out;

    // The server tells how the statement ended, and the request to stop it only why
    let is_broken_off = match &result {
        Ok(answer) => answer.is_cut,
        Err(error) => error.is_interrupted(),
    };
    let end = match result {
        Err(error) if error.connection_lost => End::Failed(way.explain(error).await.capped()),
        _ if is_broken_off && was_cancelled => End::Cancelled,
        _ if is_broken_off && timed_out => {
            let seconds = timeout.map_or(0, |timeout| timeout.as_secs());
            let message =
                format!("stopped: it ran longer than the statement timeout of {seconds} s");
            End::Failed(DbError {
                timed_out: true,
                ..DbError::new(message)
            })
        }
        Err(_) if is_broken_off && sink.is_rest_dropped() => End::Stopped,
        Err(error) => End::Failed(error.capped()),
        Ok(Answer { affected, .. }) if !sink.stopped() => End::Complete { affected },
        Ok(answer) if was_cancelled && answer.may_have_written => End::CarriedOut,
        Ok(_) if was_cancelled => End::Cancelled,
        Ok(_) => End::Stopped,
    };
    if !is_usable {
        // Before the end is told, so that whoever hears it can tell and opens another session
        queue.close();
    }
    sink.finish(end).await;

    is_usable
}

pub(crate) fn install_crypto() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

// A stopped read can be cancelled; a stopped write must run to its end or it would be rolled back
pub fn only_reads(sql: &str) -> bool {
    ["select", "table", "values", "show"].contains(&first_word(sql).as_str())
}

fn first_word(sql: &str) -> String {
    let mut rest = sql.trim_start();
    loop {
        // Only MySQL has the second one, and no statement of the others begins so
        if let Some(comment) = rest.strip_prefix("--").or(rest.strip_prefix('#')) {
            rest = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").map_or("", |(_, rest)| rest);
        } else {
            break;
        }
        rest = rest.trim_start();
    }

    rest.trim_start_matches('(')
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .map(|letter| letter.to_ascii_lowercase())
        .collect()
}
