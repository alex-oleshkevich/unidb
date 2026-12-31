mod mysql;
mod postgres;
mod run;
mod sqlite;
mod target;
mod tls;

use std::sync::Once;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;

pub use run::{Cell, Column, Control, End, Event, Limits, Row, Run};
pub use target::{
    Access, Engine, Password, Server, Target, TargetError, Tls, TlsMode, is_local_host, names_tls,
};
pub use tls::{CertFile, ClientCert};

use run::Sink;

pub const MAX_CELL_BYTES: usize = 64 * 1024;
pub const MAX_VALUE_BYTES: usize = 8 * 1024 * 1024;

const MAX_MESSAGE_CHARS: usize = 2_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
// The system asks a silent server whether it is there, so a long statement on a live one goes on
const KEEPALIVE_AFTER: Duration = Duration::from_secs(30);
const KEEPALIVE_AGAIN: Duration = Duration::from_secs(10);
const KEEPALIVE_TIMES: u32 = 3;
const CANCEL_TIMEOUT: Duration = Duration::from_secs(10);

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
}

enum Db {
    Postgres(postgres::Postgres),
    MySql(mysql::MySql),
    Sqlite(sqlite::Sqlite),
}

enum Canceller {
    Postgres(postgres::Canceller),
    MySql(mysql::Canceller),
    Sqlite(sqlite::Canceller),
}

impl Db {
    async fn open(
        target: &Target,
        password: Option<&Password>,
        access: Access,
        schema: Option<&str>,
    ) -> Result<Self, DbError> {
        match target {
            Target::Postgres(server) => postgres::Postgres::open(server, password, access, schema)
                .await
                .map(Self::Postgres),
            Target::MySql(server) => mysql::MySql::open(server, password, access, schema)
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
        }
    }

    async fn run(&mut self, sql: &str, sink: &mut Sink) -> Result<Option<u64>, DbError> {
        match self {
            Self::Postgres(db) => db.run(sql, sink).await,
            Self::MySql(db) => db.run(sql, sink).await,
            Self::Sqlite(db) => db.run(sql, sink),
        }
    }
}

impl Canceller {
    async fn cancel(self) {
        match self {
            Self::Postgres(canceller) => canceller.cancel().await,
            Self::MySql(canceller) => canceller.cancel().await,
            Self::Sqlite(canceller) => canceller.cancel(),
        }
    }
}

struct Job {
    sql: String,
    sink: Sink,
    cancelled: watch::Receiver<bool>,
}

pub struct Session {
    jobs: mpsc::UnboundedSender<Job>,
    owner: AbortHandle,
}

impl Session {
    pub async fn open(
        target: Target,
        password: Option<Password>,
        access: Access,
    ) -> Result<Self, DbError> {
        Self::open_in(target, password, access, None).await
    }

    // The schema that names without one belong to; SQLite has no such choice
    pub async fn open_in(
        target: Target,
        password: Option<Password>,
        access: Access,
        schema: Option<String>,
    ) -> Result<Self, DbError> {
        install_crypto();

        let (opened, wait_opened) = oneshot::channel();
        let (jobs, mut queue) = mpsc::unbounded_channel::<Job>();
        let owner = tokio::spawn(async move {
            let open = Db::open(&target, password.as_ref(), access, schema.as_deref());
            let mut db = match tokio::time::timeout(CONNECT_TIMEOUT, open).await {
                Ok(Ok(db)) => db,
                Ok(Err(error)) => {
                    let _ = opened.send(Err(error.capped()));
                    return;
                }
                Err(_) => {
                    let _ = opened.send(Err(DbError::lost("the server did not answer in time")));
                    return;
                }
            };
            let _ = opened.send(Ok(()));

            while let Some(job) = queue.recv().await {
                perform(&mut db, job).await;
            }
        })
        .abort_handle();

        // Dropping the guard aborts the owner when the caller gives up on connecting
        let session = Self { jobs, owner };
        wait_opened
            .await
            .unwrap_or_else(|_| Err(DbError::lost("the connection task stopped")))?;

        Ok(session)
    }

    pub fn run(&self, sql: impl Into<String>, limit: usize) -> Run {
        self.run_within(sql, Limits::of(limit))
    }

    pub fn run_within(&self, sql: impl Into<String>, limits: Limits) -> Run {
        self.start(sql.into(), limits, MAX_CELL_BYTES)
    }

    // Closes the result at the limit, so that the next statement does not wait
    pub fn run_closed(&self, sql: impl Into<String>, limit: usize) -> Run {
        self.run_within(sql, Limits::of(limit).closed())
    }

    // Cells as long as the value panel shows; a second row tells that the first is not the only one
    pub fn run_value(&self, sql: impl Into<String>) -> Run {
        self.start(sql.into(), Limits::of(2).closed(), MAX_VALUE_BYTES)
    }

    fn start(&self, sql: String, limits: Limits, cell_bytes: usize) -> Run {
        let (run, sink, cancelled) = run::channel(limits, cell_bytes);
        let job = Job {
            sql,
            sink,
            cancelled,
        };
        // A failed send drops the sink, and the run ends with a lost connection
        let _ = self.jobs.send(job);

        run
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.owner.abort();
    }
}

async fn perform(db: &mut Db, job: Job) {
    let Job {
        sql,
        mut sink,
        mut cancelled,
    } = job;
    if *cancelled.borrow() || cancelled.has_changed().is_err() {
        sink.finish(End::Cancelled).await;
        return;
    }

    let timeout = sink.timeout();
    let deadline = sink.start();
    let canceller = db.canceller();
    let mut signal = cancelled.clone();
    let (done, finished) = oneshot::channel::<()>();
    let watcher = tokio::spawn(async move {
        let timed_out = tokio::select! {
            biased;
            _ = finished => return false,
            // An error means the run's owner is gone, which stops the query too
            _ = signal.wait_for(|cancelled| *cancelled) => false,
            () = run::passed(deadline) => true,
        };
        canceller.cancel().await;
        timed_out
    });

    let result = db.run(&sql, &mut sink).await;

    let was_cancelled = *cancelled.borrow_and_update() || cancelled.has_changed().is_err();
    drop(done);
    // A cancel still on its way would hit the next statement
    let timed_out = watcher.await.unwrap_or_default();

    let end = match result {
        Ok(_) if sink.stopped() && !was_cancelled => End::Stopped,
        Ok(affected) if !sink.stopped() => End::Complete { affected },
        Err(error) if timed_out && !was_cancelled && !error.connection_lost => {
            let seconds = timeout.map_or(0, |timeout| timeout.as_secs());
            End::Failed(DbError::new(format!(
                "stopped: it ran longer than the statement timeout of {seconds} s"
            )))
        }
        Err(error) if !was_cancelled || error.connection_lost => End::Failed(error.capped()),
        _ => End::Cancelled,
    };
    sink.finish(end).await;
}

pub(crate) fn install_crypto() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

// A stopped read can be cancelled; a stopped write must run to its end or it would be rolled back
fn only_reads(sql: &str) -> bool {
    let mut rest = sql.trim_start();
    loop {
        if let Some(comment) = rest.strip_prefix("--") {
            rest = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/").map_or("", |(_, rest)| rest);
        } else {
            break;
        }
        rest = rest.trim_start();
    }
    let word: String = rest
        .trim_start_matches('(')
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect();

    ["select", "table", "values", "show"]
        .iter()
        .any(|read| word.eq_ignore_ascii_case(read))
}
