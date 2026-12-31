use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use rusqlite::{OptionalExtension as _, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::db::Engine;
use crate::local::Local;
use crate::split::{Scan, Token};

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

const TABLE: &str = "create table if not exists commands (
    command_id integer primary key autoincrement,
    project_id text not null,
    connection_id text not null,
    connection_name text not null,
    is_production integer not null,
    at integer not null,
    millis integer not null,
    outcome text not null,
    sql text
)";

const SECRETS: [&str; 7] = [
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "secret",
    "identified",
    "authentication_string",
];
const READS: [&str; 6] = ["select", "table", "values", "show", "describe", "desc"];

// Kept on this computer and never read from a project file
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub keep_days: u32,
    pub keeps_production_sql: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            keep_days: 30,
            keeps_production_sql: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Stopped,
    Failed,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }

    fn named(name: &str) -> Self {
        match name {
            "done" => Self::Done,
            "stopped" => Self::Stopped,
            _ => Self::Failed,
        }
    }
}

// No Debug: the SQL can hold a password until it is checked
#[derive(Clone)]
pub struct Command {
    pub connection_id: String,
    pub connection_name: String,
    pub engine: Engine,
    pub is_production: bool,
    // Milliseconds since 1970
    pub at: i64,
    pub millis: u128,
    pub outcome: Outcome,
    pub sql: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text {
    pub connection_id: String,
    pub sql: String,
}

// The commands of one project. The file is shared by all projects, windows and programs
#[derive(Clone)]
pub struct History {
    local: Local,
    project_id: String,
    queue: Arc<Mutex<Vec<Command>>>,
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
        lock(&self.queue).push(command);
    }

    // False when there was nothing to store
    pub fn flush(&self) -> Result<bool> {
        let _writer = lock(&self.writer);
        let commands: Vec<Command> = std::mem::take(&mut *lock(&self.queue))
            .into_iter()
            .filter(|command| !sets_password(&command.sql, command.engine))
            .collect();
        if commands.is_empty() {
            return Ok(false);
        }

        let stored = self.with(|db, settings| {
            for command in &commands {
                self.insert(db, settings, command)?;
            }
            prune(db, settings)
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
        settings: Settings,
        command: &Command,
    ) -> rusqlite::Result<()> {
        let keeps_text = !command.is_production || settings.keeps_production_sql;
        let sql = Some(&command.sql).filter(|sql| keeps_text && sql.len() <= MAX_SQL_BYTES);
        let name: String = command
            .connection_name
            .chars()
            .take(MAX_NAME_CHARS)
            .collect();
        db.execute(
            "insert into commands (project_id, connection_id, connection_name, is_production,
                 at, millis, outcome, sql)
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                self.project_id,
                command.connection_id,
                name,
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
        // Commands still on their way go too
        let _writer = lock(&self.writer);
        lock(&self.queue).clear();

        self.with(|db, _| {
            db.execute(
                "delete from commands where project_id = ?1",
                [&self.project_id],
            )
        })?;

        Ok(())
    }

    fn with<T>(
        &self,
        work: impl FnOnce(&Transaction, Settings) -> rusqlite::Result<T>,
    ) -> Result<T> {
        let settings = self.local.read()?.history;
        let mut db = self.open().context("cannot open the history")?;
        let run = || {
            let db = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            db.execute(TABLE, [])?;
            prune(&db, settings)?;
            let result = work(&db, settings)?;
            db.commit()?;
            Ok(result)
        };

        run().map_err(|error: rusqlite::Error| {
            anyhow::Error::new(error).context("cannot use the history")
        })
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
        // Never opened when it exists: closing it here would drop the locks SQLite holds on it
        let created = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        match created {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => {
                return Err(error).with_context(|| format!("cannot create {}", path.display()));
            }
            _ => {}
        }
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;

        let db = rusqlite::Connection::open(&path)?;
        db.busy_timeout(PATIENCE)?;
        // What is deleted is overwritten and leaves the file
        db.execute_batch("pragma secure_delete = on; pragma auto_vacuum = full")?;

        Ok(db)
    }
}

pub fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
    })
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

// Of every project, so that a removed one does not keep its commands
fn prune(db: &Transaction, settings: Settings) -> rusqlite::Result<()> {
    db.execute(
        "delete from commands where at < ?1",
        [now() - i64::from(settings.keep_days) * DAY],
    )?;
    if !settings.keeps_production_sql {
        db.execute(
            "update commands set sql = null where is_production and sql is not null",
            [],
        )?;
    }
    db.execute(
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
        [MAX_COMMANDS, MAX_TOTAL_BYTES],
    )?;

    Ok(())
}

// Errs on the side of true: a command that is missed costs less than a password on the disk
pub fn sets_password(sql: &str, engine: Engine) -> bool {
    let mut scan = Scan::new(sql, engine);
    if has_password(sql, &mut scan, engine) {
        return true;
    }

    // A command that is commented out is stored along with the next one
    scan.comments.iter().any(|(range, _)| {
        let comment = sql[range.clone()].trim_matches(['-', '#', '/', '*', '!', ' ']);
        has_password(comment, &mut Scan::new(comment, engine), engine)
    })
}

fn has_password(sql: &str, scan: &mut Scan, engine: Engine) -> bool {
    let mut first = None;
    let mut has_secret = false;
    let mut has_string = false;
    let mut has_number = false;
    // Only symbols stand between a secret word and this place, as in "password = ("
    let mut follows_secret = false;

    while let Some(token) = scan.next() {
        let text = &sql[scan.start..scan.offset];
        let is_value = match token {
            Token::Word(word) => {
                first.get_or_insert(word);
                follows_secret = names_secret(word);
                has_secret |= follows_secret;
                continue;
            }
            Token::Symbol(_) => continue,
            Token::End => {
                follows_secret = false;
                continue;
            }
            // SQLite reads "text" as a string when there is no such column
            Token::Name => engine == Engine::Sqlite && text.starts_with('"'),
            Token::Literal => true,
        };

        if (is_value && follows_secret) || holds_secret(text) {
            return true;
        }
        follows_secret = names_secret(text);
        has_secret |= follows_secret;
        let is_number = text.starts_with(|first: char| first.is_ascii_digit());
        has_string |= is_value && !is_number;
        has_number |= is_number;
    }

    let starts_with = |words: &[&str]| {
        first.is_some_and(|first| words.iter().any(|word| first.eq_ignore_ascii_case(word)))
    };
    // Elsewhere a number is a length or a limit, as in "password varchar(255)"
    let has_value = has_string || (has_number && starts_with(&["insert", "replace"]));

    !starts_with(&READS) && has_secret && has_value
}

fn names_secret(text: &str) -> bool {
    let text = text.to_ascii_lowercase();

    SECRETS.iter().any(|secret| text.contains(secret))
}

// A string that holds a secret itself: 'password=x', '{"password": "x"}', 'postgres://ann:x@host'
fn holds_secret(text: &str) -> bool {
    let inside = text.trim_matches(['\'', '"', '`', '$', '[', ']']);
    let has_login = inside.split("://").skip(1).any(|address| {
        address
            .split_once('@')
            .is_some_and(|(login, _)| login.contains(':'))
    });
    if has_login {
        return true;
    }

    let lower = inside.to_ascii_lowercase();
    SECRETS.iter().any(|secret| {
        lower
            .split_once(secret)
            .is_some_and(|(_, rest)| rest.contains(['=', ':', '\'', '"']))
    })
}
