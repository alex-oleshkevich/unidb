use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Error, ErrorCode, InterruptHandle, OpenFlags, Statement};
use tokio::runtime::Handle;
use tokio::task::block_in_place;

use super::run::{Answer, Cell, Column, Sink};
use super::{Access, DbError};

const READING_PRAGMAS: [&str; 10] = [
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "foreign_key_check",
    "integrity_check",
    "quick_check",
];

pub struct Sqlite {
    conn: Connection,
}

pub struct Canceller(InterruptHandle);

impl Canceller {
    pub fn cancel(&self) {
        self.0.interrupt();
    }
}

// Instructions of SQLite between two looks at whether the statement is still wanted
const STEPS: i32 = 10_000;

impl Sqlite {
    pub fn open(path: &Path, access: Access) -> Result<Self, DbError> {
        let mode = match access {
            Access::ReadOnly => OpenFlags::SQLITE_OPEN_READ_ONLY,
            // No CREATE: a mistyped path must not leave an empty database behind
            Access::Write => OpenFlags::SQLITE_OPEN_READ_WRITE,
        };

        block_in_place(|| {
            // A pipe would hold the thread for ever, and no cancel reaches it
            if fs::metadata(path).is_ok_and(|found| !found.is_file()) {
                let path = path.display();
                return Err(DbError::new(format!("{path} is not a file")));
            }

            let mut conn =
                Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)
                    .map_err(db_error)?;
            // SQLite opens any file; only reading the schema tells whether it is a database
            conn.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
                .map_err(db_error)?;
            if access == Access::ReadOnly {
                conn.authorizer(Some(authorize)).map_err(db_error)?;
            }

            Ok(Self { conn })
        })
    }

    pub fn canceller(&self) -> Canceller {
        Canceller(self.conn.get_interrupt_handle())
    }

    pub fn run(&mut self, sql: &str, sink: &mut Sink) -> Result<Answer, DbError> {
        block_in_place(|| {
            // An interrupt is lost before the first step, and a dropped watcher sends no second one
            // Not for a cancel: one that came during a commit would name a saved write cancelled
            let abandoned = Arc::clone(&sink.abandoned);
            let is_abandoned = move || abandoned.load(Ordering::SeqCst);
            let handler = self.conn.progress_handler(STEPS, Some(is_abandoned));
            handler.map_err(db_error)?;
            let answer = self.read(sql, sink);
            let handler = self.conn.progress_handler(0, None::<fn() -> bool>);
            handler.map_err(db_error)?;

            answer
        })
    }

    fn read(&mut self, sql: &str, sink: &mut Sink) -> Result<Answer, DbError> {
        let runtime = Handle::current();
        let mut statement = self.conn.prepare(sql).map_err(db_error)?;
        let writes = !statement.readonly();
        let mut width = None;

        let mut rows = statement.raw_query();
        while let Some(row) = rows.next().map_err(db_error)? {
            // The first step compiles the statement again when the schema has changed,
            // so its columns are known only now
            let width = *width.get_or_insert_with(|| {
                let columns = columns(row.as_ref());
                let width = columns.len();
                runtime.block_on(sink.columns(columns));
                width
            });
            let cells = (0..width)
                .map(|index| row.get_ref(index).map(|value| cell(value, sink)))
                .collect::<Result<_, _>>()
                .map_err(db_error)?;
            if !runtime.block_on(sink.row(cells)) && !writes {
                break;
            }
        }
        drop(rows);

        let width = width.unwrap_or_else(|| {
            let columns = columns(&statement);
            let width = columns.len();
            if width > 0 {
                runtime.block_on(sink.columns(columns));
            }
            width
        });
        drop(statement);

        Ok(Answer {
            affected: (width == 0 && writes).then(|| self.conn.changes()),
            may_have_written: writes,
            is_cut: false,
        })
    }
}

fn columns(statement: &Statement<'_>) -> Vec<Column> {
    statement
        .columns()
        .map(|column| Column {
            name: column.name().to_string(),
            type_name: column.decl_type().unwrap_or_default().to_lowercase(),
        })
        .collect()
}

fn cell(value: ValueRef<'_>, sink: &mut Sink) -> Cell {
    match value {
        ValueRef::Null => Cell::Null,
        ValueRef::Integer(value) => Cell::Number(value.to_string()),
        ValueRef::Real(value) => Cell::Number(format!("{value:?}")),
        ValueRef::Text(value) => match str::from_utf8(value) {
            Ok(text) => Cell::text(text, sink.cap(text.len())),
            // Letters put in for the broken ones would pass for the value
            Err(_) => Cell::broken_text(value, sink.cap(value.len())),
        },
        ValueRef::Blob(value) => Cell::bytes(value, sink.cap(value.len())),
    }
}

pub(super) fn authorize(context: AuthContext<'_>) -> Authorization {
    match context.action {
        // An ATTACH whose file name is an expression arrives as Unknown
        AuthAction::Attach { .. } | AuthAction::Unknown { .. } => Authorization::Deny,
        AuthAction::Pragma {
            pragma_name,
            pragma_value: Some(_),
        } if !READING_PRAGMAS
            .iter()
            .any(|name| pragma_name.eq_ignore_ascii_case(name)) =>
        {
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }
}

fn db_error(error: Error) -> DbError {
    let (message, code, position) = match error {
        Error::SqlInputError {
            error, msg, offset, ..
        } => (msg, Some(error), usize::try_from(offset).ok()),
        Error::SqliteFailure(error, message) => (
            message.unwrap_or_else(|| error.to_string()),
            Some(error),
            None,
        ),
        error => (error.to_string(), None, None),
    };

    DbError {
        message,
        position,
        connection_lost: code.is_some_and(|error| error.code == ErrorCode::NotADatabase),
        code: code.map(|error| error.extended_code.to_string()),
        ..DbError::default()
    }
}
