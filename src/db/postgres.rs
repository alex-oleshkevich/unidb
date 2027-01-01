use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};

use futures_util::{StreamExt as _, stream};
use secrecy::ExposeSecret as _;
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpStream, UnixStream, lookup_host};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::timeout;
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
    Access, CANCEL_TIMEOUT, Cancel, DbError, KEEPALIVE_AFTER, KEEPALIVE_AGAIN, KEEPALIVE_TIMES,
    Password, Server, Tls, only_reads, tls,
};

trait Wire: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Wire for T {}

// The way to the server, whatever it is made of
struct Line {
    wire: Box<dyn Wire>,
    // The server closes the line of a cancel once the statement has the signal. That is its only
    // answer, so such a line is shut down when the other end has closed
    is_for_cancel: bool,
}

impl Line {
    fn new(wire: impl Wire + 'static) -> Self {
        Self {
            wire: Box::new(wire),
            is_for_cancel: false,
        }
    }
}

// Where the session is, for its cancels: a name can have the addresses of several servers
#[derive(Clone)]
enum Place {
    Address(SocketAddr),
    Socket(PathBuf),
}

impl Place {
    async fn all_of(server: &Server, tunnel: Option<&Path>) -> io::Result<Vec<Self>> {
        if let Some(socket) = tunnel {
            return Ok(vec![Self::Socket(socket.to_path_buf())]);
        }
        if server.host.starts_with('/') {
            let socket = format!(".s.PGSQL.{}", server.port);
            return Ok(vec![Self::Socket(Path::new(&server.host).join(socket))]);
        }

        let addresses = lookup_host((server.host.as_str(), server.port)).await?;
        Ok(addresses.map(Self::Address).collect())
    }

    async fn connect(&self) -> io::Result<Line> {
        let address = match self {
            Self::Address(address) => address,
            Self::Socket(path) => return Ok(Line::new(UnixStream::connect(path).await?)),
        };

        let stream = TcpStream::connect(address).await?;
        stream.set_nodelay(true)?;
        let socket = SockRef::from(&stream);
        socket.set_tcp_keepalive(
            &TcpKeepalive::new()
                .with_time(KEEPALIVE_AFTER)
                .with_interval(KEEPALIVE_AGAIN)
                .with_retries(KEEPALIVE_TIMES),
        )?;
        // What was sent and never confirmed gets the same time; only Linux has it
        #[cfg(target_os = "linux")]
        socket.set_tcp_user_timeout(Some(KEEPALIVE_AFTER + KEEPALIVE_AGAIN * KEEPALIVE_TIMES))?;

        Ok(Line::new(stream))
    }
}

impl AsyncRead for Line {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.wire).poll_read(cx, bytes)
    }
}

impl AsyncWrite for Line {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.wire).poll_write(cx, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.wire).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.is_for_cancel {
            return Pin::new(&mut self.wire).poll_shutdown(cx);
        }

        ready!(Pin::new(&mut self.wire).poll_flush(cx))?;
        loop {
            let mut bytes = [0; 64];
            let mut read = ReadBuf::new(&mut bytes);
            let result = ready!(Pin::new(&mut self.wire).poll_read(cx, &mut read));
            if result.is_err() || read.filled().is_empty() {
                return Poll::Ready(Ok(()));
            }
        }
    }
}

type RustlsConnect = <MakeRustlsConnect as MakeTlsConnect<Line>>::TlsConnect;

// The TLS of a cancel. The request goes out as soon as this is through
struct ThenSent {
    tls: RustlsConnect,
    is_sent: Arc<AtomicBool>,
}

impl TlsConnect<Line> for ThenSent {
    type Stream = <RustlsConnect as TlsConnect<Line>>::Stream;
    type Error = <RustlsConnect as TlsConnect<Line>>::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Stream, Self::Error>> + Send>>;

    fn connect(self, line: Line) -> Self::Future {
        Box::pin(async move {
            let stream = self.tls.connect(line).await?;
            self.is_sent.store(true, Ordering::Relaxed);
            Ok(stream)
        })
    }
}

pub struct Postgres {
    client: Client,
    connection: AbortHandle,
    tls: MakeRustlsConnect,
    // The certificate is of the server, whatever the way to it is
    tls_name: String,
    is_encrypted: bool,
    place: Place,
    access: Access,
    notices: Arc<Mutex<Messages>>,
}

pub struct Canceller {
    token: CancelToken,
    tls: MakeRustlsConnect,
    tls_name: String,
    is_encrypted: bool,
    place: Place,
}

impl Canceller {
    pub async fn cancel(&self, over: &mut watch::Receiver<bool>) -> Cancel {
        let Ok(tls) = tls_to(&self.tls, &self.tls_name) else {
            return Cancel::NotSent;
        };
        let is_sent = Arc::new(AtomicBool::new(false));
        let tls = ThenSent {
            tls,
            is_sent: is_sent.clone(),
        };
        let mut request = pin!(async {
            let mut line = self.place.connect().await.ok()?;
            line.is_for_cancel = true;
            if !self.is_encrypted {
                is_sent.store(true, Ordering::Relaxed);
            }
            self.token.cancel_query_raw(line, tls).await.ok()
        });

        let answer = tokio::select! {
            biased;
            _ = over.wait_for(|is_over| *is_over) => None,
            answer = timeout(CANCEL_TIMEOUT, &mut request) => answer.ok(),
        };
        let answer = match answer {
            Some(answer) => answer,
            None if !is_sent.load(Ordering::Relaxed) => None,
            // What is sent can not be taken back, and has its own time to be answered
            None => match timeout(CANCEL_TIMEOUT, request).await {
                Ok(answer) => answer,
                Err(_) => return Cancel::Unanswered,
            },
        };

        match answer {
            Some(()) => Cancel::Landed,
            None => Cancel::NotSent,
        }
    }
}

fn tls_to(tls: &MakeRustlsConnect, name: &str) -> Result<RustlsConnect, DbError> {
    MakeTlsConnect::<Line>::make_tls_connect(&mut tls.clone(), name)
        .map_err(|error| DbError::new(format!("TLS: {error}")))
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
            .user(&server.user)
            .application_name("unidb")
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
        // A folder with a socket has no name to check
        let tls_name = if server.host.starts_with('/') {
            "localhost".to_string()
        } else {
            server.host.clone()
        };
        let unreachable =
            |error: io::Error| DbError::lost(format!("error connecting to server: {error}"));
        let notices = Arc::new(Mutex::new(Messages::default()));
        let mut refused = DbError::lost("error connecting to server: its name has no address");
        for place in Place::all_of(server, socket).await.map_err(unreachable)? {
            let line = match place.connect().await {
                Ok(line) => line,
                Err(error) => {
                    refused = unreachable(error);
                    continue;
                }
            };
            let (client, connection) =
                match config.connect_raw(line, tls_to(&tls, &tls_name)?).await {
                    Ok(opened) => opened,
                    Err(error) => {
                        refused = db_error(&error, "");
                        continue;
                    }
                };

            return Ok(Self {
                client,
                connection: listen(connection, notices.clone()),
                tls,
                tls_name,
                is_encrypted: !matches!(server.tls, Tls::Off),
                place,
                access,
                notices,
            });
        }

        Err(refused)
    }

    pub fn canceller(&self) -> Canceller {
        Canceller {
            token: self.client.cancel_token(),
            tls: self.tls.clone(),
            tls_name: self.tls_name.clone(),
            is_encrypted: self.is_encrypted,
            place: self.place.clone(),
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
            is_cut: false,
        };
        if may_have_written {
            return self.statement(sql, sink).await.map(answer);
        }

        // The leading ROLLBACK is for a closing one that somebody else has cancelled.
        // SELECT 1 fixes the mode: SET TRANSACTION READ WRITE is refused after it
        let opened = self
            .client
            .batch_execute("ROLLBACK; BEGIN READ ONLY; SELECT 1")
            .await;
        let result = match opened {
            Ok(()) => self.statement(sql, sink).await,
            Err(error) => Err(db_error(&error, "")),
        };
        if sink.settle().await {
            let _ = self.client.batch_execute("ROLLBACK").await;
        }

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
                    let wanted = sink.row(cells).await;
                    if sink.is_left() {
                        // The server has the cancel by now, so a write is rolled back
                        self.hang_up();
                        return Err(DbError::lost("the connection is closed"));
                    }
                    if !wanted && droppable {
                        sink.drop_rest();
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
