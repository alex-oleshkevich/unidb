use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::ErrorKind;
use std::ops::Range;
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
const COMMENT_DEPTH: usize = 3;
const HEAD_CHARS: i64 = 300;
const DAY: i64 = 24 * 60 * 60 * 1_000;
// How long another window or program may hold the file
const PATIENCE: Duration = Duration::from_secs(5);

static CREATING: Mutex<()> = Mutex::new(());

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

const SECRETS: [&str; 8] = [
    "crypt",
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "secret",
    "identified",
    "authentication_string",
];
const WRITES: [&str; 5] = ["insert", "update", "delete", "merge", "replace"];
// What may follow the brackets of "values" in the same insert
const AFTER_VALUES: [&str; 13] = [
    "values",
    "value",
    "row",
    "as",
    "on",
    "conflict",
    "do",
    "nothing",
    "duplicate",
    "key",
    "update",
    "where",
    "returning",
];
// Words that start another command, when a ";" is missing before it
const STARTS: [&str; 6] = ["alter", "create", "grant", "change", "pragma", "attach"];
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
    }

    // False when there was nothing to store
    pub fn flush(&self) -> Result<bool> {
        let _writer = lock(&self.writer);
        // The queue is free again before the texts are checked: push runs on the main thread
        let waiting = std::mem::take(&mut *lock(&self.queue));
        let commands: Vec<(i64, Command)> = waiting
            .into_iter()
            .filter(|(_, command)| !sets_password(&command.sql, command.engine))
            .collect();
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
        settings: Settings,
        command: &Command,
    ) -> rusqlite::Result<()> {
        let keeps_text = !command.is_production || settings.keeps_production_sql;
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

    // Old commands go when the program starts, even if nobody looks at them
    pub fn tidy(&self) -> Result<()> {
        self.with(|_, _| Ok(()))
    }

    fn with<T>(
        &self,
        work: impl FnOnce(&Transaction, Settings) -> rusqlite::Result<T>,
    ) -> Result<T> {
        let mut db = self.open().context("cannot open the history")?;
        let transaction = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("cannot use the history")?;
        // Under the lock: another window may have just turned the texts of production off
        let settings = self.local.read()?.history;
        let run = || {
            transaction.execute_batch(TABLES)?;
            let before = prune(&transaction, settings)?;
            let result = work(&transaction, settings)?;
            let after = prune(&transaction, settings)?;
            if before + after > 0 {
                mark_removed(&transaction)?;
            }
            Ok(result)
        };
        let done: rusqlite::Result<T> = run();
        let result = done.context("cannot use the history")?;
        transaction.commit().context("cannot use the history")?;

        // The change itself is already made, and the next use tries again
        clean(&db).ok();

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
    let removals: i32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;

    db.pragma_update(None, "user_version", removals.wrapping_add(1))
}

// SQLite moves rows between pages and leaves copies behind, which only a vacuum takes away
fn clean(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    let removals: i32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let cleaned: i32 = db.pragma_query_value(None, "application_id", |row| row.get(0))?;
    if removals == cleaned {
        return Ok(());
    }

    db.execute_batch("vacuum")?;
    db.pragma_update(None, "application_id", removals)
}

// Of every project, so that a removed one does not keep its commands. Returns how many changed
fn prune(db: &Transaction, settings: Settings) -> rusqlite::Result<usize> {
    let now = now();
    // A Clear made while the clock was ahead would keep new commands out
    db.execute("update clears set at = ?1 where at > ?1", [now])?;

    let mut removed = db.execute(
        "delete from commands where at < ?1",
        [now - i64::from(settings.keep_days) * DAY],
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

// Errs on the side of true: a command that is missed costs less than a password on the disk
pub fn sets_password(sql: &str, engine: Engine) -> bool {
    has_password(sql, engine, COMMENT_DEPTH)
}

// What one statement holds
#[derive(Default)]
struct Seen<'a> {
    words: Vec<&'a str>,
    writes: bool,
    inserts: bool,
    updates: bool,
    has_second: bool,
    depth: usize,
    has_values: bool,
    names_key: bool,
    // The columns of an insert stand between the first "(" and the values, or before "=" after "set"
    opened: bool,
    has_set: bool,
    past_columns: bool,
    has_secret_column: bool,
    sets_secret: bool,
    has_secret: bool,
    has_key: bool,
    has_string: bool,
    has_number: bool,
}

impl Seen<'_> {
    fn secret_name(&mut self) {
        self.has_secret = true;
        self.has_secret_column |= self.opened && !self.has_set && !self.past_columns;
    }

    fn sets_password(&self) -> bool {
        let is = |place: usize, all: &[&str]| {
            self.words
                .get(place)
                .is_some_and(|word| is_one_of(word, all))
        };
        // The owner's decision: an insert into a password column is kept with its values
        if is(0, &["insert", "replace"])
            && self.has_secret_column
            && !self.updates
            && !self.has_second
        {
            return false;
        }
        if self.sets_secret {
            return true;
        }

        let only_reads = is(0, &READS) || (is(0, &["with", "explain"]) && !self.writes);
        // Here a password without quotes is a typo, and it is still a password
        let is_account = self.has_key
            || is(0, &["set"])
            || (is(0, &["create", "alter"]) && is(1, &["user", "role"]));
        // The text there is the default of some column
        let is_table = is(0, &["create"])
            && is(1, &["table", "temp", "temporary", "unlogged"])
            && !self.past_columns
            && !self.has_second;
        let has_value = self.has_string || (self.has_number && self.inserts);

        self.has_secret && (is_account || (has_value && !only_reads && !is_table))
    }
}

fn has_password(sql: &str, engine: Engine, depth: usize) -> bool {
    let mut scan = Scan::new(sql, engine);
    let mut seen = Seen::default();
    // Up to the first plain word: in "password = crypt(" a function name comes after a symbol
    let mut follows_secret = false;
    let mut follows_symbol = false;
    let mut after_name = false;

    while let Some(token) = scan.next() {
        let text = &sql[scan.start..scan.offset];
        let after_symbol = std::mem::replace(&mut follows_symbol, false);
        let is_value = match token {
            Token::Word(word) => {
                let is_set = is_one_of(word, &["set"]);
                seen.has_second |= !seen.words.is_empty() && is_one_of(word, &STARTS)
                    || is_set && (seen.has_set || seen.past_columns)
                    || seen.has_values && seen.depth == 0 && !is_one_of(word, &AFTER_VALUES);
                seen.has_values |= seen.depth == 0 && is_one_of(word, &["values", "value"]);
                // Any column name can follow
                seen.has_values &= !is_one_of(word, &["returning"]);
                seen.names_key |= is_one_of(word, &["pragma", "attach"]);
                if seen.words.len() < 2 {
                    seen.words.push(word);
                }
                seen.inserts |= is_one_of(word, &["insert", "replace", "merge"]);
                seen.has_set |= is_set;
                seen.writes |= is_one_of(word, &WRITES);
                seen.updates |= is_one_of(word, &["update"]);
                seen.past_columns |= is_one_of(word, &["values", "value", "select", "with"]);
                // The bundled SQLite has no encryption, but the command can be typed
                let is_key = engine == Engine::Sqlite
                    && seen.names_key
                    && is_one_of(word, &["key", "rekey", "hexkey", "hexrekey"]);
                let is_secret = is_key || is_secret_name(word);
                seen.has_key |= is_key;
                if is_secret {
                    seen.secret_name();
                }
                after_name = is_secret;
                follows_secret = is_secret || (follows_secret && after_symbol);
                continue;
            }
            Token::Symbol(_) => {
                seen.opened |= text == "(";
                match text {
                    "(" => seen.depth += 1,
                    ")" => seen.depth = seen.depth.saturating_sub(1),
                    _ => {}
                }
                seen.has_secret_column |=
                    text == "=" && after_name && seen.has_set && !seen.past_columns;
                after_name = false;
                follows_symbol = true;
                continue;
            }
            Token::End => {
                if seen.sets_password() {
                    return true;
                }
                seen = Seen::default();
                follows_secret = false;
                continue;
            }
            // SQLite reads "text" as a string when there is no such column
            Token::Name => engine == Engine::Sqlite && text.starts_with('"'),
            Token::Literal => text != "''",
        };

        if holds_secret(text) {
            return true;
        }
        seen.sets_secret |= is_value && follows_secret;
        let is_secret = match token {
            Token::Name => is_secret_name(text),
            _ => names_secret(text),
        };
        let is_number = text.starts_with(|first: char| first.is_ascii_digit());
        if is_secret {
            seen.secret_name();
        }
        after_name = is_secret && matches!(token, Token::Name);
        seen.has_string |= is_value && !is_number;
        seen.has_number |= is_value && is_number;
        follows_secret = is_secret || (follows_secret && after_symbol);
    }
    if seen.sets_password() {
        return true;
    }

    // A command that is commented out is stored along with the next one
    depth > 0
        && commented_out(sql, scan.comments.iter().map(|(range, _)| range.clone()))
            .iter()
            .any(|comment| has_password(comment, engine, depth - 1))
}

// Each comment alone, and the line comments that follow one another also as one text
fn commented_out(sql: &str, comments: impl Iterator<Item = Range<usize>>) -> Vec<String> {
    let mut texts = Vec::new();
    let mut block = String::new();
    let mut lines = 0;
    let mut end = 0;

    for range in comments {
        let comment = &sql[range.clone()];
        let text = comment.trim_matches(['-', '#', '/', '*', '!', ' ', '\n', '\r']);
        texts.push(text.to_string());

        if comment.starts_with("/*") || !sql[end..range.start].trim().is_empty() {
            if lines > 1 {
                texts.push(std::mem::take(&mut block));
            }
            block.clear();
            lines = 0;
        }
        if !comment.starts_with("/*") {
            block.push_str(text);
            block.push('\n');
            lines += 1;
        }
        end = range.end;
    }
    if lines > 1 {
        texts.push(block);
    }

    texts
}

fn is_one_of(word: &str, all: &[&str]) -> bool {
    all.iter().any(|other| word.eq_ignore_ascii_case(other))
}

fn names_secret(text: &str) -> bool {
    let text = text.to_ascii_lowercase();

    SECRETS.iter().any(|secret| text.contains(secret))
}

// "user_pass" is a secret and "passenger" is not
fn is_secret_name(name: &str) -> bool {
    names_secret(name)
        || name
            .split(|next: char| !next.is_alphanumeric())
            .any(|part| is_one_of(part, &["pass", "pw", "userpass"]))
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
