use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::prelude::{Protocol, Queryable as _};
use mysql_async::{
    ClientIdentity, Conn, Error, Opts, OptsBuilder, QueryResult, SslOpts, Statement, Value,
};
use mysql_common::named_params::ParsedNamedParams;
use secrecy::ExposeSecret as _;
use std::borrow::Cow;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::time::timeout;

use super::MAX_MESSAGE_CHARS;
use super::bridge::Bridge;
use super::run::{Answer, Cell, Column, Kind, MAX_MESSAGES, Messages, ROUNDED, Sink};
use super::{
    Access, CANCEL_TIMEOUT, Cancel, DbError, Engine, KEEPALIVE_AFTER, MAX_RESULT_LONG_BYTES,
    PING_TIMEOUT, Password, Server, Tls, first_word, only_reads, tls,
};
use crate::split::{Scan, Token};
use crate::text::shortest;

const BINARY_CHARSET: u16 = 63;
// More decimals than a type can have: the server chooses them for each value
const ANY_DECIMALS: u8 = 31;
// No type is wider, and a hostile server names any width
const MAX_DISPLAY_WIDTH: usize = 255;

pub struct MySql {
    conn: Conn,
    server_id: String,
    access: Access,
    bridge: Option<Arc<Bridge>>,
    may_keep_warnings: bool,
}

// What a read-only connection asks the server before it sends a statement
#[derive(Default)]
struct Prepared {
    statement: Option<Statement>,
    warnings: Vec<String>,
    warned: usize,
}

pub struct Canceller {
    opts: Opts,
    thread_id: u32,
    server_id: String,
    // Its port is in the options
    bridge: Option<Arc<Bridge>>,
}

// The server shuts down, the session was killed (MariaDB, MySQL)
const ENDS_SESSION: [u16; 3] = [1053, 1927, 3169];
// MariaDB gives the same number to a missing trigger
const MYSQL_IDLE_TOO_LONG: &str = "4031";
// What the server answers to a write in a read-only transaction
const READ_ONLY_REFUSED: &str = "1792";
// The client's own limit: left to the driver it is the server's limit for what the server takes,
// 16 MB on MariaDB, and a longer row ends the connection
const MAX_ROW_BYTES: usize = MAX_RESULT_LONG_BYTES;
// All that a read-only connection sends. A list of what to refuse does not hold: MariaDB has
// many statements that turn the mode off or slip past it, as SET STATEMENT, CALL and XA do
const READING: [&str; 14] = [
    "analyze", "checksum", "desc", "describe", "do", "explain", "help", "select", "set", "show",
    "table", "use", "values", "with",
];

// Never print these options: the driver puts the bytes of the key in their debug form
fn ssl_opts(server: &Server) -> Result<Option<SslOpts>, DbError> {
    let ssl = match &server.tls {
        Tls::Off => None,
        Tls::Unverified => Some(
            SslOpts::default()
                .with_danger_accept_invalid_certs(true)
                .with_danger_skip_domain_validation(true),
        ),
        Tls::Verified { ca: None } => {
            let roots = tls::system_roots()?.into_iter().map(Into::into).collect();
            Some(
                SslOpts::default()
                    .with_disable_built_in_roots(true)
                    .with_root_certs(roots),
            )
        }
        Tls::Verified { ca: Some(ca) } => Some(
            SslOpts::default()
                .with_disable_built_in_roots(true)
                .with_root_certs(vec![ca.read()?.into()]),
        ),
    };
    let identity = server
        .client_cert
        .as_ref()
        .map(|client_cert| client_cert.read())
        .transpose()?
        .map(|identity| ClientIdentity::new(identity.cert_pem.into(), identity.key_pem.into()));

    Ok(ssl.map(|ssl| ssl.with_client_identity(identity)))
}

impl Canceller {
    pub async fn cancel(&self, over: &mut watch::Receiver<bool>) -> Cancel {
        let (opts, bridge) = (self.opts.clone(), self.bridge.clone());
        // Signs in to the end even when nobody waits for it: MySQL counts the clients that leave
        // before that, and after a hundred in a row it lets this computer in no more
        let sign_in = tokio::spawn(async move {
            let _bridge = bridge;
            timeout(CANCEL_TIMEOUT, Conn::new(opts)).await.ok()?.ok()
        });
        let conn = async {
            let mut conn = sign_in.await.ok()??;
            let server_id = timeout(CANCEL_TIMEOUT, server_id(&mut conn))
                .await
                .ok()?
                .ok()?;
            (server_id == self.server_id).then_some(conn)
        };
        let conn = tokio::select! {
            biased;
            _ = over.wait_for(|is_over| *is_over) => None,
            conn = conn => conn,
        };
        let Some(mut conn) = conn else {
            return Cancel::NotSent;
        };

        let kill = conn.query_drop(format!("KILL QUERY {}", self.thread_id));
        match timeout(CANCEL_TIMEOUT, kill).await {
            Ok(Ok(())) => Cancel::Landed,
            Ok(Err(Error::Server(_))) => Cancel::NotSent,
            Ok(Err(_)) | Err(_) => Cancel::Unanswered,
        }
    }
}

// One name or one balancer can stand for several servers, and each has its own thread 812.
// Empty behind a proxy, such as ProxySQL and MaxScale: it has thread numbers of its own, takes
// KILL QUERY with them, and may ask another server each time
async fn server_id(conn: &mut Conn) -> Result<String, Error> {
    let sql = format!(
        "SELECT IF(CONNECTION_ID() = {}, \
         HEX(CONCAT_WS('/', @@hostname, @@port, @@server_id, @@datadir)), '')",
        conn.id()
    );
    let id = conn.query_first(sql).await;

    match id {
        // What only speaks the protocol may not know all of them
        Err(Error::Server(_)) => Ok(String::new()),
        id => id.map(Option::unwrap_or_default),
    }
}

impl MySql {
    pub async fn open(
        server: &Server,
        password: Option<&Password>,
        access: Access,
        schema: Option<&str>,
        socket: Option<&Path>,
    ) -> Result<Self, DbError> {
        let ssl = tls::read_files(server, ssl_opts).await?;
        let bridge = match socket {
            None => None,
            Some(socket) => {
                let bridge = Bridge::new(socket.to_path_buf()).await;
                let bridge = bridge
                    .map_err(|error| DbError::lost(format!("cannot reach the tunnel: {error}")))?;
                Some(Arc::new(bridge))
            }
        };
        let opts = OptsBuilder::default()
            .ip_or_hostname(&server.host)
            .tcp_port(bridge.as_ref().map_or(server.port, |bridge| bridge.port))
            // The name of the server stays, because TLS checks it
            .resolved_ips(
                bridge
                    .as_ref()
                    .map(|_| vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]),
            )
            .user(Some(&server.user))
            .pass(password.map(|password| password.expose_secret()))
            .db_name(schema.or(server.database.as_deref()))
            .prefer_socket(false)
            .max_allowed_packet(Some(MAX_ROW_BYTES))
            // The driver leaves the pause and the number of the questions to the system
            .tcp_keepalive(Some(KEEPALIVE_AFTER))
            .ssl_opts(ssl);

        let mut conn = Conn::new(opts).await.map_err(|error| db_error(error, ""))?;
        let server_id = server_id(&mut conn)
            .await
            .map_err(|error| db_error(error, ""))?;

        Ok(Self {
            conn,
            server_id,
            access,
            bridge,
            may_keep_warnings: false,
        })
    }

    pub fn canceller(&self) -> Canceller {
        Canceller {
            opts: self.conn.opts().clone(),
            thread_id: self.conn.id(),
            server_id: self.server_id.clone(),
            bridge: self.bridge.clone(),
        }
    }

    pub async fn answers(&mut self) -> bool {
        matches!(timeout(PING_TIMEOUT, self.conn.ping()).await, Ok(Ok(())))
    }

    fn is_mariadb(&self) -> bool {
        self.conn.server_version().0 >= 10
    }

    pub async fn run(&mut self, sql: &str, sink: &mut Sink) -> Result<Answer, DbError> {
        let mut prepared = Prepared::default();
        let mut result = self.statement(sql, &mut prepared, sink).await;
        let may_send = sink.settle().await;
        // A statement killed at the limit warns only about being killed
        let was_killed = sink.stopped() && (self.access == Access::ReadOnly || only_reads(sql));
        let warned = usize::from(self.conn.get_warnings());
        self.may_keep_warnings = result.is_err() || prepared.warned > 0 || warned > 0;
        if may_send && result.is_ok() && !was_killed {
            // SHOW WARNINGS would change what the next statement sees, as in ROW_COUNT()
            let is_read = !sink.is_closed() || prepared.warned > 0;
            let later = if warned > 0 && is_read {
                self.warnings().await
            } else {
                Vec::new()
            };
            // A server repeats some of them when the prepared statement runs
            let mut messages = std::mem::take(&mut prepared.warnings);
            let before = messages.len();
            messages.retain(|message| !later.contains(message));
            let total = prepared.warned - (before - messages.len()) + warned;
            messages.extend(later);
            if sink.is_closed() {
                let noun = if total == 1 { "warning" } else { "warnings" };
                messages.clear();
                if total > 0 {
                    messages.push(format!(
                        "{total} {noun}, not read: another statement follows"
                    ));
                }
            }
            sink.messages(messages).await;
        }
        // Without an answer to a cancel the session ends here anyway
        if let Some(statement) = prepared.statement.filter(|_| may_send) {
            let _ = self.conn.close(statement).await;
        }
        if let Err(error) = &mut result {
            error.connection_lost |=
                !self.is_mariadb() && error.code.as_deref() == Some(MYSQL_IDLE_TOO_LONG);
        }

        result
    }

    async fn statement(
        &mut self,
        sql: &str,
        prepared: &mut Prepared,
        sink: &mut Sink,
    ) -> Result<Answer, DbError> {
        // Not where it can write: on MariaDB a prepare already runs some of the functions, and a
        // deadlock in it would end the transaction before the statement
        if self.access == Access::ReadOnly {
            self.guard(sql, prepared).await?;
        }

        let access = self.access;
        // A prepared statement sends a FLOAT as it is stored, and a plain one six digits of it
        let exact = prepared.statement.as_ref();
        if let Some(exact) = exact.filter(|statement| has_exact(statement, sql)) {
            let result = self
                .conn
                .exec_iter(exact, ())
                .await
                .map_err(|error| db_error(error, sql))?;
            return read(result, sql, access, true, sink).await;
        }
        let result = self
            .conn
            .query_iter(sql)
            .await
            .map_err(|error| db_error(error, sql))?;

        read(result, sql, access, false, sink).await
    }

    // Read once the rows of a run's last statement are through; the statement is not sent again
    async fn warnings(&mut self) -> Vec<String> {
        let total = usize::from(self.conn.get_warnings());
        let mut messages = Messages::default();
        if let Err(error) = self.read_warnings(Some(total), &mut messages).await {
            // A server's message can be as long as it likes, so it is not copied whole
            let said = match &error {
                Error::Server(server) => Cow::Borrowed(server.message.as_str()),
                other => Cow::Owned(said_once(other)),
            };
            messages.push(&["The warnings could not be read: ", &said]);
        }

        messages.take()
    }

    // One row at a time, so that no more than one long message is held besides the kept ones
    async fn read_warnings(
        &mut self,
        total: Option<usize>,
        messages: &mut Messages,
    ) -> Result<usize, Error> {
        let mut result = self
            .conn
            .query_iter(format!("SHOW WARNINGS LIMIT {MAX_MESSAGES}"))
            .await?;
        let mut read = 0;
        while let Some(row) = result.next().await? {
            // The text protocol sends every value as bytes; a character has at most four
            let part = |place| match row.as_ref(place) {
                Some(Value::Bytes(bytes)) => {
                    let end = bytes.len().min(4 * MAX_MESSAGE_CHARS);
                    String::from_utf8_lossy(&bytes[..end])
                }
                _ => Cow::Borrowed(""),
            };
            messages.push(&[&part(0), " ", &part(1), ": ", &part(2)]);
            read += 1;
        }
        drop(result);

        let total = match total {
            Some(total) => total,
            None if read < MAX_MESSAGES => read,
            None => {
                let total: Option<usize> = self.conn.query_first("SHOW COUNT(*) WARNINGS").await?;
                total.unwrap_or(read)
            }
        };
        messages.leave_out(total.saturating_sub(read));

        Ok(total)
    }

    async fn guard(&mut self, sql: &str, prepared: &mut Prepared) -> Result<(), DbError> {
        // On MariaDB a prepare runs some of the functions, and one of them may write
        self.forbid_writes().await?;
        // A prepare without a warning leaves the list of the statement before, and few statements
        // clear it. This one does not change FOUND_ROWS()
        if self.is_mariadb() && self.may_keep_warnings {
            self.conn
                .query_drop("SHOW CREATE TABLE information_schema.engines")
                .await
                .map_err(|error| db_error(error, ""))?;
        }
        // The driver always allows several statements in one text; a prepare on the server does not
        let statement = self.conn.prep(sql).await;
        let statement = statement.map_err(|error| db_error(error, sql))?;
        let is_exact = has_exact(&statement, sql);
        prepared.statement = Some(statement);

        // After the prepare, so that a mistake in the words is told by the server
        if !is_reading(sql) {
            return Err(DbError {
                code: Some(READ_ONLY_REFUSED.into()),
                ..DbError::new(
                    "Not run: a read-only connection takes only statements that read, as select, \
                     show, explain and set do, and no /*! ... */ comment in their first words",
                )
            });
        }

        // Running the prepared statement does not repeat all of them
        if is_exact {
            let mut messages = Messages::default();
            prepared.warned = self
                .read_warnings(None, &mut messages)
                .await
                .map_err(|error| db_error(error, ""))?;
            prepared.warnings = messages.take();
        }

        // Once more, for such a function can also lift the mode
        self.forbid_writes().await
    }

    // With completion_type=1 a plain ROLLBACK opens the next transaction, one that can write
    async fn forbid_writes(&mut self) -> Result<(), DbError> {
        // Not in one text: a KILL QUERY between the two takes away the answer to the second
        for sql in [
            "ROLLBACK AND NO CHAIN NO RELEASE",
            "SET SESSION TRANSACTION READ ONLY",
        ] {
            self.conn
                .query_drop(sql)
                .await
                .map_err(|error| db_error(error, ""))?;
        }

        Ok(())
    }
}

async fn read<P: Protocol>(
    mut result: QueryResult<'_, '_, P>,
    sql: &str,
    access: Access,
    is_exact: bool,
    sink: &mut Sink,
) -> Result<Answer, DbError> {
    let droppable = access == Access::ReadOnly || only_reads(sql);
    let described = result.columns().unwrap_or_default();
    let has_rows = !described.is_empty();
    let answer = Answer {
        affected: (!has_rows).then(|| result.affected_rows()),
        may_have_written: access == Access::Write,
        // Without a table to read, KILL QUERY only cuts sleep() short, and no error tells it
        is_cut: *sink.stop_asked.borrow()
            && (access == Access::ReadOnly || may_hide_stop(sql, has_rows)),
    };
    if !has_rows {
        result
            .drop_result()
            .await
            .map_err(|error| db_error(error, sql))?;
        return Ok(answer);
    }

    let columns = described
        .iter()
        .map(|column| {
            let type_name = type_name(column.column_type(), column.character_set());
            Column {
                name: column.name_str().into_owned(),
                type_name: if !is_exact && is_rounded_as_text(column) {
                    format!("{type_name}{ROUNDED}")
                } else {
                    type_name.to_string()
                },
            }
        })
        .collect();
    sink.columns(columns).await;

    loop {
        match result.next().await {
            Ok(Some(row)) => {
                let cells = row
                    .unwrap()
                    .into_iter()
                    .zip(&*described)
                    .map(|(value, column)| cell(value, column, sink))
                    .collect();
                if !sink.row(cells).await && droppable {
                    sink.drop_rest();
                }
            }
            Ok(None) => break,
            Err(error) => return Err(db_error(error, sql)),
        }
    }
    result
        .drop_result()
        .await
        .map_err(|error| db_error(error, sql))?;

    Ok(answer)
}

fn has_exact(statement: &Statement, sql: &str) -> bool {
    statement.columns().iter().any(is_rounded_as_text)
        && statement.num_params() == 0
        && is_sent_as_written(sql)
}

// The driver prepares another text when it takes a part of this one, as :name, for a parameter
fn is_sent_as_written(sql: &str) -> bool {
    ParsedNamedParams::parse(sql.as_bytes()).is_ok_and(|parsed| parsed.params().is_empty())
}

fn is_rounded_as_text(column: &mysql_async::Column) -> bool {
    column.column_type() == ColumnType::MYSQL_TYPE_FLOAT && column.decimals() >= ANY_DECIMALS
}

// A write is not among them: MySQL saves what it had, and says so
fn may_hide_stop(sql: &str, has_rows: bool) -> bool {
    match first_word(sql).as_str() {
        "do" | "set" | "explain" | "desc" | "describe" => true,
        "with" => has_rows,
        _ => only_reads(sql),
    }
}

// The first words decide. A comment the server runs, "/*! ... */", is no word and is refused
fn is_reading(sql: &str) -> bool {
    let mut scan = Scan::new(sql, Engine::MySql);
    let mut first = scan.next();
    while first == Some(Token::Symbol('(')) {
        first = scan.next();
    }
    let Some(Token::Word(first)) = first else {
        // Nothing but comments: the server says that the query is empty
        return first.is_none();
    };
    let first = first.to_ascii_lowercase();
    if !READING.contains(&first.as_str()) {
        return false;
    }

    match first.as_str() {
        "set" => sets_the_session(sql, scan),
        // ANALYZE TABLE writes statistics, on MariaDB also under the read-only mode
        "analyze" => match scan.next() {
            Some(Token::Word(next)) => !["table", "tables", "local", "no_write_to_binlog"]
                .iter()
                .any(|maintenance| next.eq_ignore_ascii_case(maintenance)),
            next => next == Some(Token::Symbol('(')),
        },
        _ => true,
    }
}

// SET STATEMENT runs another statement with the mode lifted, SET PASSWORD and SET DEFAULT ROLE
// change an account (MySQL 8.4 crashes on the second in this mode), and PERSIST writes the
// server's own file. A comment the server runs hides words, and what is a string depends on the
// sql_mode, so the comment and PERSIST are looked for in the whole text
fn sets_the_session(sql: &str, mut scan: Scan) -> bool {
    let text = sql.to_ascii_lowercase();
    if ["/*!", "/*m!", "persist"]
        .iter()
        .any(|hidden| text.contains(hidden))
    {
        return false;
    }

    match scan.next() {
        Some(Token::Word(next)) => !["statement", "default", "password"]
            .iter()
            .any(|word| next.eq_ignore_ascii_case(word)),
        next => matches!(next, Some(Token::Name | Token::Symbol('@'))),
    }
}

fn cell(value: Value, column: &mysql_async::Column, sink: &mut Sink) -> Cell {
    let Some(bytes) = printed(value, column) else {
        return Cell::Null;
    };

    let cap = sink.cap(bytes.len());
    match kind(column.column_type(), column.character_set()) {
        Kind::Bytes => Cell::bytes(&bytes, cap),
        Kind::Number => Cell::number(&String::from_utf8_lossy(&bytes), cap),
        Kind::Text => match str::from_utf8(&bytes) {
            Ok(text) => Cell::text(text, cap),
            // Letters put in for the broken ones would pass for the value
            Err(_) => Cell::bytes(&bytes, cap),
        },
    }
}

// The value as the server prints it for a plain statement, but for a FLOAT, which comes whole.
// None for NULL
fn printed(value: Value, column: &mysql_async::Column) -> Option<Vec<u8>> {
    let decimals = column.decimals();
    let text = match value {
        Value::NULL => return None,
        Value::Bytes(bytes) => return Some(bytes),
        Value::Int(number) => number.to_string(),
        Value::UInt(number) => number.to_string(),
        Value::Float(number) => float(number, decimals),
        Value::Double(number) if decimals < ANY_DECIMALS => fixed(number, decimals),
        Value::Double(number) => shortest(number),
        Value::Date(year, month, day, hour, minute, second, micros) => {
            let date = format!("{year:04}-{month:02}-{day:02}");
            if column.column_type() == ColumnType::MYSQL_TYPE_DATE {
                date
            } else {
                let fraction = fraction(micros, decimals);
                format!("{date} {hour:02}:{minute:02}:{second:02}{fraction}")
            }
        }
        Value::Time(is_negative, days, hours, minutes, seconds, micros) => {
            let sign = if is_negative { "-" } else { "" };
            let hours = u64::from(days) * 24 + u64::from(hours);
            let fraction = fraction(micros, decimals);
            format!("{sign}{hours:02}:{minutes:02}:{seconds:02}{fraction}")
        }
    };

    let is_filled = column.flags().contains(ColumnFlags::ZEROFILL_FLAG);
    let width = if is_filled {
        (column.column_length() as usize).min(MAX_DISPLAY_WIDTH)
    } else {
        0
    };
    Some(format!("{text:0>width$}").into_bytes())
}

// The shortest text that the server reads as the same number. It reads a DOUBLE first: for a few
// numbers that one rounds to the FLOAT next to it, and one above the largest FLOAT is refused
fn float(number: f32, decimals: u8) -> String {
    let is_same = |text: &String| {
        text.parse::<f64>()
            .is_ok_and(|read| read as f32 == number && read.abs() <= f64::from(f32::MAX))
    };
    let fixed = (decimals < ANY_DECIMALS).then(|| fixed(f64::from(number), decimals));

    fixed
        .into_iter()
        .chain([shortest(number)])
        .find(is_same)
        .unwrap_or_else(|| shortest(f64::from(number)))
}

// Zeros follow the last digit that tells the number from the next one
fn fixed(number: f64, decimals: u8) -> String {
    let short = number.to_string();
    let (whole, part) = short.split_once('.').unwrap_or((&short, ""));
    let decimals = usize::from(decimals);

    if part.len() > decimals {
        format!("{number:.decimals$}")
    } else if decimals == 0 {
        short
    } else {
        format!("{whole}.{part:0<decimals$}")
    }
}

fn fraction(micros: u32, decimals: u8) -> String {
    let digits = usize::from(decimals.min(6));
    if digits == 0 {
        return String::new();
    }

    format!(".{}", &format!("{micros:06}")[..digits])
}

fn kind(column_type: ColumnType, charset: u16) -> Kind {
    use ColumnType::*;

    match column_type {
        MYSQL_TYPE_TINY
        | MYSQL_TYPE_SHORT
        | MYSQL_TYPE_INT24
        | MYSQL_TYPE_LONG
        | MYSQL_TYPE_LONGLONG
        | MYSQL_TYPE_DECIMAL
        | MYSQL_TYPE_NEWDECIMAL
        | MYSQL_TYPE_FLOAT
        | MYSQL_TYPE_DOUBLE => Kind::Number,
        _ if is_binary(column_type, charset) => Kind::Bytes,
        _ => Kind::Text,
    }
}

fn is_binary(column_type: ColumnType, charset: u16) -> bool {
    use ColumnType::*;

    match column_type {
        MYSQL_TYPE_BIT | MYSQL_TYPE_GEOMETRY | MYSQL_TYPE_VECTOR => true,
        MYSQL_TYPE_VARCHAR
        | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_STRING
        | MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
        | MYSQL_TYPE_BLOB => charset == BINARY_CHARSET,
        _ => false,
    }
}

fn type_name(column_type: ColumnType, charset: u16) -> &'static str {
    use ColumnType::*;

    let binary = is_binary(column_type, charset);
    match column_type {
        MYSQL_TYPE_TINY => "tinyint",
        MYSQL_TYPE_SHORT => "smallint",
        MYSQL_TYPE_INT24 => "mediumint",
        MYSQL_TYPE_LONG => "int",
        MYSQL_TYPE_LONGLONG => "bigint",
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => "decimal",
        MYSQL_TYPE_FLOAT => "float",
        MYSQL_TYPE_DOUBLE => "double",
        MYSQL_TYPE_BIT => "bit",
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => "date",
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => "time",
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => "datetime",
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => "timestamp",
        MYSQL_TYPE_YEAR => "year",
        MYSQL_TYPE_JSON => "json",
        MYSQL_TYPE_ENUM => "enum",
        MYSQL_TYPE_SET => "set",
        MYSQL_TYPE_GEOMETRY => "geometry",
        MYSQL_TYPE_STRING if binary => "binary",
        MYSQL_TYPE_STRING => "char",
        MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING if binary => "varbinary",
        MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING => "varchar",
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB
            if binary =>
        {
            "blob"
        }
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB => {
            "text"
        }
        _ => "",
    }
}

// An outer error of the driver repeats the words of the inner one
fn said_once(error: &Error) -> String {
    match error {
        Error::Io(error) => error.to_string(),
        error => error.to_string(),
    }
}

fn db_error(error: Error, sql: &str) -> DbError {
    let Error::Server(server) = error else {
        return DbError::lost(said_once(&error));
    };

    // MySQL names the place only by quoting the text that follows it
    let position = server
        .message
        .split_once("near '")
        .and_then(|(_, rest)| rest.rsplit_once("' at line"))
        .filter(|(near, _)| !near.is_empty())
        .and_then(|(near, _)| {
            // The quote runs to the end of the statement, or stops after 80 characters
            sql.strip_suffix(near)
                .map(str::len)
                .or_else(|| sql.find(near))
        });

    DbError {
        position,
        code: Some(server.code.to_string()),
        message: server.message,
        connection_lost: ENDS_SESSION.contains(&server.code),
        ..DbError::default()
    }
}
