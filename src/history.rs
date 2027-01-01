use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use rusqlite::{OptionalExtension as _, Transaction, TransactionBehavior, params};
use tokio::sync::watch;

use crate::local::Local;
use crate::settings::{Layer, Setting, Settings};

const FILE: &str = "history.db";
const MAX_SQL_BYTES: usize = 1024 * 1024;
const MAX_COMMANDS: i64 = 10_000;
const MAX_TOTAL_BYTES: i64 = 50 * 1024 * 1024;
const MAX_RECENT: i64 = 1_000;
const MAX_WAITING: usize = 1_000;
const MAX_NAME_CHARS: usize = 200;
const HEAD_CHARS: i64 = 300;
const DAY: i64 = 24 * 60 * 60 * 1_000;
// How long another window or program may hold the file
const PATIENCE: Duration = Duration::from_secs(5);

static CREATING: Mutex<()> = Mutex::new(());
// Those that got a command, one for each open project
static USED: Mutex<Vec<History>> = Mutex::new(Vec::new());
// Told after commands were deleted, one for each folder of the history
static REMOVALS: Mutex<BTreeMap<PathBuf, watch::Sender<()>>> = Mutex::new(BTreeMap::new());

const TABLES: &str = "create table if not exists commands (
    command_id integer primary key autoincrement,
    project_id text not null,
    connection_id text not null,
    connection_name text not null,
    is_production integer not null,
    at integer not null,
    millis integer not null,
    outcome text not null,
    sql text
);
create table if not exists clears (
    project_id text primary key,
    at integer not null
)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Stopped,
    TimedOut,
    Failed,
    // With the connection, so nobody knows what the server did
    Lost,
    // Let go before its end was heard
    Unknown,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Stopped => "stopped",
            Self::TimedOut => "timed out",
            Self::Failed => "failed",
            Self::Lost => "lost",
            Self::Unknown => "unknown",
        }
    }

    fn named(name: &str) -> Self {
        match name {
            "done" => Self::Done,
            "stopped" => Self::Stopped,
            "timed out" => Self::TimedOut,
            "lost" => Self::Lost,
            "unknown" => Self::Unknown,
            _ => Self::Failed,
        }
    }
}

// No Debug: the SQL can hold a password
#[derive(Clone)]
pub struct Command {
    pub connection_id: String,
    pub connection_name: String,
    pub is_production: bool,
    // Milliseconds since 1970
    pub at: i64,
    pub millis: u128,
    pub outcome: Outcome,
    pub sql: String,
}

// No Debug here either: it holds SQL
#[derive(Clone, PartialEq, Eq)]
pub struct Past {
    pub command_id: i64,
    pub connection_name: String,
    pub is_production: bool,
    pub at: i64,
    pub millis: u128,
    pub outcome: Outcome,
    // The start of the SQL, None when the text was not kept
    pub head: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Text {
    pub connection_id: String,
    pub sql: String,
}

// The commands of one project. The file is shared by all projects, windows and programs
#[derive(Clone)]
pub struct History {
    local: Local,
    project_id: String,
    // Each with the time it came: a Clear in another window may be later
    queue: Arc<Mutex<Vec<(i64, Command)>>>,
    writer: Arc<Mutex<()>>,
}

impl History {
    pub fn new(local: Local, project_id: impl Into<String>) -> Self {
        Self {
            local,
            project_id: project_id.into(),
            queue: Arc::default(),
            writer: Arc::default(),
        }
    }

    // Reads and writes no file, so it may run on the main thread
    pub fn push(&self, command: Command) {
        lock(&self.queue).push((now(), command));

        let mut used = lock(&USED);
        if !used
            .iter()
            .any(|other| Arc::ptr_eq(&other.queue, &self.queue))
        {
            used.push(self.clone());
        }
    }

    // False when there was nothing to store
    pub fn flush(&self) -> Result<bool> {
        let _writer = lock(&self.writer);
        let commands = std::mem::take(&mut *lock(&self.queue));
        if commands.is_empty() {
            return Ok(false);
        }

        let stored = self.with(|db, settings| {
            let cleared_at: Option<i64> = db
                .query_row(
                    "select at from clears where project_id = ?1",
                    [&self.project_id],
                    |row| row.get(0),
                )
                .optional()?;
            for (came_at, command) in &commands {
                if cleared_at.is_none_or(|cleared_at| *came_at >= cleared_at) {
                    self.insert(db, settings, command)?;
                }
            }
            Ok(())
        });
        if stored.is_err() {
            // They wait for the next write
            let mut queue = lock(&self.queue);
            queue.splice(0..0, commands);
            let left_out = queue.len().saturating_sub(MAX_WAITING);
            queue.drain(..left_out);
        }

        stored.map(|()| true)
    }

    fn insert(
        &self,
        db: &Transaction,
        settings: &Settings,
        command: &Command,
    ) -> rusqlite::Result<()> {
        let keeps_text = !command.is_production || settings.is_on(Setting::ProductionSql);
        let sql = Some(&command.sql).filter(|sql| keeps_text && sql.len() <= MAX_SQL_BYTES);
        let capped = |name: &str| name.chars().take(MAX_NAME_CHARS).collect::<String>();
        db.execute(
            "insert into commands (project_id, connection_id, connection_name, is_production,
                 at, millis, outcome, sql)
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                self.project_id,
                capped(&command.connection_id),
                capped(&command.connection_name),
                command.is_production,
                command.at,
                i64::try_from(command.millis).unwrap_or(i64::MAX),
                command.outcome.name(),
                sql,
            ],
        )?;

        Ok(())
    }

    // The last one first. An empty search finds every command
    pub fn list(&self, search: &str) -> Result<Vec<Past>> {
        self.with(|db, _| {
            db.prepare(
                "select command_id, connection_name, is_production, at, millis, outcome,
                     substr(sql, 1, ?3)
                 from commands
                 where project_id = ?1
                     and (?2 = '' or instr(lower(coalesce(sql, connection_name)), lower(?2)) > 0)
                 order by command_id desc",
            )?
            .query_map(params![self.project_id, search, HEAD_CHARS], past)?
            .collect()
        })
    }

    // Commands to run again: each text once
    pub fn recent(&self) -> Result<Vec<Past>> {
        self.with(|db, _| {
            db.prepare(
                "select max(command_id), connection_name, is_production, at, millis, outcome,
                     substr(sql, 1, ?3)
                 from (
                     select * from commands
                     where project_id = ?1 and sql is not null
                     order by command_id desc limit ?2
                 )
                 group by sql
                 order by 1 desc",
            )?
            .query_map(params![self.project_id, MAX_RECENT, HEAD_CHARS], past)?
            .collect()
        })
    }

    pub fn text(&self, command_id: i64) -> Result<Option<Text>> {
        self.with(|db, _| {
            db.query_row(
                "select connection_id, sql from commands
                 where project_id = ?1 and command_id = ?2 and sql is not null",
                params![self.project_id, command_id],
                |row| {
                    Ok(Text {
                        connection_id: row.get(0)?,
                        sql: row.get(1)?,
                    })
                },
            )
            .optional()
        })
    }

    pub fn clear(&self) -> Result<()> {
        let _writer = lock(&self.writer);
        let cleared_at = now();

        self.with(|db, _| {
            db.execute(
                "delete from commands where project_id = ?1",
                [&self.project_id],
            )?;
            db.execute(
                "insert into clears (project_id, at) values (?1, ?2)
                 on conflict (project_id) do update set at = max(at, excluded.at)",
                params![self.project_id, cleared_at],
            )?;
            mark_removed(db)
        })?;

        // Commands still on their way go too
        lock(&self.queue).retain(|(came_at, _)| *came_at > cleared_at);

        // Here a failure is told: the texts must be gone
        clean(&self.open()?).context("the history is cleared, but its file is not cleaned")
    }

    // Changes when this program deletes commands of any project in the same file
    pub fn removals(&self) -> watch::Receiver<()> {
        self.removed().subscribe()
    }

    fn removed(&self) -> watch::Sender<()> {
        let mut removals = lock(&REMOVALS);
        let folder = self.local.dir().to_path_buf();

        removals
            .entry(folder)
            .or_insert_with(|| watch::channel(()).0)
            .clone()
    }

    // Old commands go when the program starts, even if nobody looks at them
    pub fn tidy(&self) -> Result<()> {
        self.with(|_, _| Ok(()))
    }

    fn with<T>(
        &self,
        work: impl FnOnce(&Transaction, &Settings) -> rusqlite::Result<T>,
    ) -> Result<T> {
        let mut db = self.open().context("cannot open the history")?;
        let transaction = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("cannot use the history")?;
        // Under the lock: another window may have just turned the texts of production off
        let settings = Settings {
            user: self.local.read()?.settings,
            project: Layer::default(),
        };
        let run = || {
            transaction.execute_batch(TABLES)?;
            let was = removals_in(&transaction)?;
            let before = prune(&transaction, &settings)?;
            let result = work(&transaction, &settings)?;
            let after = prune(&transaction, &settings)?;
            if before + after > 0 {
                mark_removed(&transaction)?;
            }
            Ok((result, removals_in(&transaction)? != was))
        };
        let done: rusqlite::Result<(T, bool)> = run();
        let (result, has_removed) = done.context("cannot use the history")?;
        transaction.commit().context("cannot use the history")?;

        // The change itself is already made, and the next use tries again
        clean(&db).ok();
        if has_removed {
            self.removed().send_replace(());
        }

        Ok(result)
    }

    fn open(&self) -> Result<rusqlite::Connection> {
        let dir = self.local.dir().join("history");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;

        let path = dir.join(FILE);
        // Closing a file drops the locks SQLite holds on it in this process, so nobody opens it yet
        let creating = lock(&CREATING);
        let created = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map(drop);
        drop(creating);
        match created {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => {
                return Err(error).with_context(|| format!("cannot create {}", path.display()));
            }
            _ => {}
        }
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;

        let db = rusqlite::Connection::open(&path)?;
        db.busy_timeout(PATIENCE)?;
        // Texts go nowhere but to this file, and what is deleted is overwritten
        db.execute_batch("pragma secure_delete = on; pragma temp_store = memory")?;

        Ok(db)
    }
}

pub fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
}

// For the end of the program: waits for the writes under way and makes those still waiting
pub fn finish() {
    let used = std::mem::take(&mut *lock(&USED));
    for history in used {
        history.flush().ok();
    }
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn past(row: &rusqlite::Row) -> rusqlite::Result<Past> {
    let outcome: String = row.get(5)?;

    Ok(Past {
        command_id: row.get(0)?,
        connection_name: row.get(1)?,
        is_production: row.get(2)?,
        at: row.get(3)?,
        millis: u128::try_from(row.get::<_, i64>(4)?).unwrap_or_default(),
        outcome: Outcome::named(&outcome),
        head: row.get(6)?,
    })
}

// user_version counts removals and application_id holds the last cleaned one, so a failed vacuum is redone
fn mark_removed(db: &Transaction) -> rusqlite::Result<()> {
    let removals = removals_in(db)?;

    db.pragma_update(None, "user_version", removals.wrapping_add(1))
}

fn removals_in(db: &rusqlite::Connection) -> rusqlite::Result<i32> {
    db.pragma_query_value(None, "user_version", |row| row.get(0))
}

// SQLite moves rows between pages and leaves copies behind, which only a vacuum takes away
fn clean(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    let removals = removals_in(db)?;
    let cleaned: i32 = db.pragma_query_value(None, "application_id", |row| row.get(0))?;
    if removals == cleaned {
        return Ok(());
    }

    db.execute_batch("vacuum")?;
    db.pragma_update(None, "application_id", removals)
}

// Of every project, so that a removed one does not keep its commands. Returns how many changed
fn prune(db: &Transaction, settings: &Settings) -> rusqlite::Result<usize> {
    let now = now();
    // A Clear made while the clock was ahead would keep new commands out
    db.execute("update clears set at = ?1 where at > ?1", [now])?;

    let mut removed = db.execute(
        "delete from commands where at < ?1",
        [now - i64::from(settings.number(Setting::KeepHistory)) * DAY],
    )?;

    // A tenth more goes than has to, so that a full history is not rewritten at every command
    let (count, bytes): (i64, i64) = db.query_row(
        "select count(*), coalesce(sum(octet_length(sql)), 0) from commands",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if count > MAX_COMMANDS || bytes > MAX_TOTAL_BYTES {
        removed += db.execute(
            "delete from commands where command_id in (
                 select command_id from (
                     select command_id,
                         row_number() over latest as place,
                         sum(coalesce(octet_length(sql), 0)) over latest as bytes
                     from commands
                     window latest as (order by command_id desc)
                 )
                 where place > ?1 or bytes > ?2
             )",
            [MAX_COMMANDS / 10 * 9, MAX_TOTAL_BYTES / 10 * 9],
        )?;
    }

    Ok(removed)
}
