use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::{StreamExt as _, stream};
use secrecy::ExposeSecret as _;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::task::AbortHandle;
use tokio::time::{sleep, timeout};
use tokio_postgres::config::SslMode;
use tokio_postgres::error::{ErrorPosition, Severity, SqlState};
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect, TlsStream};
use tokio_postgres::types::Type;
use tokio_postgres::{
    AsyncMessage, CancelToken, Client, Config, Connection, Error, SimpleQueryMessage,
};
use tokio_postgres_rustls::MakeRustlsConnect;

use super::run::{Answer, Cell, Column, Kind, Messages, Sink};
use super::{
    Access, CANCEL_TIMEOUT, DbError, KEEPALIVE_AFTER, KEEPALIVE_AGAIN, KEEPALIVE_TIMES, Password,
    Server, Tls, only_reads, tls,
};

// The server takes a cancel without an answer, so this is the time to act on it
const CANCEL_LANDS: Duration = Duration::from_millis(500);

// The certificate is of the server, whatever the way to it is
#[derive(Clone)]
struct Tunneled {
    socket: PathBuf,
    host: String,
}

impl Tunneled {
    async fn connect(
        &self,
        tls: &MakeRustlsConnect,
    ) -> Result<
        (
            UnixStream,
            impl TlsConnect<UnixStream, Stream: Send, Future: Send> + use<>,
        ),
        DbError,
    > {
        let tls = MakeTlsConnect::<UnixStream>::make_tls_connect(&mut tls.clone(), &self.host)
            .map_err(|error| DbError::new(format!("TLS: {error}")))?;
        let stream = UnixStream::connect(&self.socket)
            .await
            .map_err(|error| DbError::lost(format!("cannot reach the tunnel: {error}")))?;

        Ok((stream, tls))
    }
}

pub struct Postgres {
    client: Client,
    connection: AbortHandle,
    tls: MakeRustlsConnect,
    tunneled: Option<Tunneled>,
    access: Access,
    notices: Arc<Mutex<Messages>>,
}

pub struct Canceller {
    token: CancelToken,
    tls: MakeRustlsConnect,
    tunneled: Option<Tunneled>,
}

impl Canceller {
    pub async fn cancel(&self) -> bool {
        let request = async {
            let Some(tunneled) = &self.tunneled else {
                return self.token.cancel_query(self.tls.clone()).await.is_ok();
            };
            match tunneled.connect(&self.tls).await {
                Ok((stream, tls)) => self.token.cancel_query_raw(stream, tls).await.is_ok(),
                Err(_) => false,
            }
        };

        timeout(CANCEL_TIMEOUT, request).await.unwrap_or(false)
    }
}

impl Postgres {
    pub async fn open(
        server: &Server,
        password: Option<&Password>,
        access: Access,
        schema: Option<&str>,
        socket: Option<&Path>,
    ) -> Result<Self, DbError> {
        let mut config = Config::new();
        config
            .host(&server.host)
            .port(server.port)
            .user(&server.user)
            .application_name("unidb")
            .keepalives_idle(KEEPALIVE_AFTER)
            .keepalives_interval(KEEPALIVE_AGAIN)
            .keepalives_retries(KEEPALIVE_TIMES)
            // What was sent and never confirmed gets the same time; only Linux has it
            .tcp_user_timeout(KEEPALIVE_AFTER + KEEPALIVE_AGAIN * KEEPALIVE_TIMES)
            .ssl_mode(match server.tls {
                Tls::Off => SslMode::Disable,
                Tls::Unverified | Tls::Verified { .. } => SslMode::Require,
            });
        if let Some(database) = &server.database {
            config.dbname(database);
        }
        if let Some(password) = password {
            config.password(password.expose_secret());
        }

        if let Some(schema) = schema {
            // Spaces split the options, so they and the backslash itself are escaped
            let name = format!("\"{}\"", schema.replace('"', "\"\""))
                .replace('\\', "\\\\")
                .replace(' ', "\\ ");
            config.options(format!("-c search_path={name}"));
        }

        let tls = MakeRustlsConnect::new(tls::read_files(server, tls::client_config).await?);
        let tunneled = socket.map(|socket| Tunneled {
            socket: socket.to_path_buf(),
            // A folder with a socket has no name to check
            host: if server.host.starts_with('/') {
                "localhost".to_string()
            } else {
                server.host.clone()
            },
        });
        let notices = Arc::new(Mutex::new(Messages::default()));
        let (client, connection) = match &tunneled {
            None => {
                let opened = config.connect(tls.clone()).await;
                let (client, connection) = opened.map_err(|error| db_error(&error, ""))?;
                (client, listen(connection, notices.clone()))
            }
            Some(tunneled) => {
                let (stream, tls) = tunneled.connect(&tls).await?;
                let opened = config.connect_raw(stream, tls).await;
                let (client, connection) = opened.map_err(|error| db_error(&error, ""))?;
                (client, listen(connection, notices.clone()))
            }
        };

        Ok(Self {
            client,
            connection,
            tls,
            tunneled,
            access,
            notices,
        })
    }

    pub fn canceller(&self) -> Canceller {
        Canceller {
            token: self.client.cancel_token(),
            tls: self.tls.clone(),
            tunneled: self.tunneled.clone(),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    // Nothing more is read, not even the rest of an answer
    pub fn hang_up(&self) {
        self.connection.abort();
    }

    pub async fn run(&mut self, sql: &str, sink: &mut Sink) -> Result<Answer, DbError> {
        let may_have_written = self.access == Access::Write;
        let answer = |affected| Answer {
            affected,
            may_have_written,
            hides_stop: false,
        };
        if may_have_written {
            return self.statement(sql, sink).await.map(answer);
        }

        // The leading ROLLBACK covers a late cancel that hit the closing one.
        // SELECT 1 fixes the mode: SET TRANSACTION READ WRITE is refused after it
        self.client
            .batch_execute("ROLLBACK; BEGIN READ ONLY; SELECT 1")
            .await
            .map_err(|error| db_error(&error, ""))?;
        let result = self.statement(sql, sink).await;
        let _ = self.client.batch_execute("ROLLBACK").await;

        result.map(answer)
    }

    async fn statement(&self, sql: &str, sink: &mut Sink) -> Result<Option<u64>, DbError> {
        // The server refuses to prepare more than one statement, so the text below holds just one
        let prepared = self
            .client
            .prepare(sql)
            .await
            .map_err(|error| db_error(&error, sql))?;
        let columns: Vec<Column> = prepared
            .columns()
            .iter()
            .map(|column| Column {
                name: column.name().to_string(),
                type_name: column.type_().name().to_string(),
            })
            .collect();
        let width = columns.len();
        let kinds: Vec<Kind> = prepared
            .columns()
            .iter()
            .map(|column| kind(column.type_()))
            .collect();
        if width > 0 {
            sink.columns(columns).await;
        }

        // Opening the transaction and preparing can warn too, and none of that is the statement's
        lock(&self.notices).take();
        let result = self.rows(sql, width, &kinds, sink).await;
        let notices = lock(&self.notices).take();
        sink.messages(notices).await;

        result
    }

    async fn rows(
        &self,
        sql: &str,
        width: usize,
        kinds: &[Kind],
        sink: &mut Sink,
    ) -> Result<Option<u64>, DbError> {
        if sink.is_unwanted() {
            return Err(DbError {
                code: Some(SqlState::QUERY_CANCELED.code().to_string()),
                ..DbError::new("cancelled")
            });
        }

        let droppable = self.access == Access::ReadOnly || only_reads(sql);
        let stream = self
            .client
            .simple_query_raw(sql)
            .await
            .map_err(|error| db_error(&error, sql))?;
        let mut stream = pin!(stream);
        let mut affected = None;
        while let Some(message) = stream.next().await {
            match message {
                Ok(SimpleQueryMessage::Row(row)) => {
                    let cells = (0..row.len())
                        .map(|index| match row.try_get(index) {
                            Ok(Some(value)) => cell(value, kinds[index], sink),
                            Ok(None) => Cell::Null,
                            Err(error) => {
                                // Never a whole value, so nothing copies or exports it as one
                                let head = error.to_string();
                                let len = head.len() + 1;
                                Cell::CutText { head, len }
                            }
                        })
                        .collect();
                    let was_stopped = sink.stopped();
                    let wanted = sink.row(cells).await;
                    if sink.is_left() {
                        // Read to its end, a cancelled write that returns rows still commits
                        if !droppable {
                            sleep(CANCEL_LANDS).await;
                        }
                        self.hang_up();
                        return Err(DbError::lost("the connection is closed"));
                    }
                    let is_cancelled = *sink.cancel_sent.borrow();
                    if !wanted && !was_stopped && droppable && !is_cancelled {
                        sink.is_dropped = true;
                        self.canceller().cancel().await;
                    }
                }
                Ok(SimpleQueryMessage::CommandComplete(count)) if width == 0 => {
                    affected = Some(count);
                }
                Ok(_) => {}
                Err(error) => {
                    // Reading goes on until the server is ready again
                    while stream.next().await.is_some_and(|message| message.is_ok()) {}
                    return Err(db_error(&error, sql));
                }
            }
        }

        Ok(affected)
    }
}

// Carries the session and keeps what the server says beside the results
fn listen<S, T>(mut connection: Connection<S, T>, heard: Arc<Mutex<Messages>>) -> AbortHandle
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: TlsStream + Unpin + Send + 'static,
{
    let carrying = tokio::spawn(async move {
        let mut messages = stream::poll_fn(move |cx| connection.poll_message(cx));
        while let Some(Ok(message)) = messages.next().await {
            if let AsyncMessage::Notice(notice) = message {
                let mut parts = vec![notice.severity(), ": ", notice.message()];
                if let Some(detail) = notice.detail() {
                    parts.extend(["\nDETAIL: ", detail]);
                }
                if let Some(hint) = notice.hint() {
                    parts.extend(["\nHINT: ", hint]);
                }
                lock(&heard).push(&parts);
            }
        }
    });

    carrying.abort_handle()
}

fn lock(messages: &Mutex<Messages>) -> MutexGuard<'_, Messages> {
    messages.lock().unwrap_or_else(PoisonError::into_inner)
}

fn kind(column_type: &Type) -> Kind {
    match *column_type {
        Type::BYTEA => Kind::Bytes,
        Type::INT2
        | Type::INT4
        | Type::INT8
        | Type::OID
        | Type::NUMERIC
        | Type::FLOAT4
        | Type::FLOAT8 => Kind::Number,
        _ => Kind::Text,
    }
}

fn cell(value: &str, kind: Kind, sink: &mut Sink) -> Cell {
    // The usual form of a bytea takes two digits for each byte, the other one up to four
    let len = match (kind, value.strip_prefix("\\x")) {
        (Kind::Bytes, Some(digits)) => digits.len() / 2,
        (Kind::Bytes, None) => unescaped(value, 0).1,
        _ => value.len(),
    };
    let cap = sink.cap(len);

    match kind {
        Kind::Text => return Cell::text(value, cap),
        Kind::Number => return Cell::number(value, cap),
        Kind::Bytes => {}
    }
    // The other form of bytea_output writes a backslash twice, so it never begins like this
    let Some(digits) = value.strip_prefix("\\x") else {
        let (head, len) = unescaped(value, cap);
        return Cell::Bytes { head, len };
    };

    let end = digits.len().min(cap * 2);
    match digits
        .get(..end)
        .and_then(|digits| hex::decode(digits).ok())
    {
        Some(head) => Cell::Bytes {
            head,
            len: digits.len() / 2,
        },
        None => Cell::text(value, cap),
    }
}

// bytea_output = escape: \\ is a backslash and \001 a byte in octal
fn unescaped(value: &str, cap: usize) -> (Vec<u8>, usize) {
    let mut rest = value.as_bytes();
    let mut head = Vec::new();
    let mut len = 0;
    while let [first, after @ ..] = rest {
        let (byte, after) = match rest {
            [b'\\', b'\\', after @ ..] => (b'\\', after),
            [
                b'\\',
                a @ b'0'..=b'3',
                b @ b'0'..=b'7',
                c @ b'0'..=b'7',
                after @ ..,
            ] => ((a - b'0') << 6 | (b - b'0') << 3 | (c - b'0'), after),
            _ => (*first, after),
        };
        if len < cap {
            head.push(byte);
        }
        len += 1;
        rest = after;
    }

    (head, len)
}

fn db_error(error: &Error, sql: &str) -> DbError {
    let Some(server) = error.as_db_error() else {
        let source = std::error::Error::source(error);
        if source.is_some_and(|source| source.to_string() == "password missing") {
            return DbError {
                code: Some("28P01".to_string()),
                ..DbError::lost("password needed")
            };
        }

        let message = match source {
            Some(source) => format!("{error}: {source}"),
            None => error.to_string(),
        };
        return DbError::lost(message);
    };

    DbError {
        message: server.message().to_string(),
        code: Some(server.code().code().to_string()),
        detail: server.detail().map(str::to_string),
        hint: server.hint().map(str::to_string),
        position: match server.position() {
            Some(ErrorPosition::Original(position)) => sql
                .char_indices()
                .nth((*position as usize).saturating_sub(1))
                .map(|(offset, _)| offset),
            _ => None,
        },
        connection_lost: matches!(
            server.parsed_severity(),
            Some(Severity::Fatal | Severity::Panic)
        ),
        ..DbError::default()
    }
}
