use std::pin::pin;

use futures_util::StreamExt as _;
use secrecy::ExposeSecret as _;
use tokio::time::timeout;
use tokio_postgres::config::SslMode;
use tokio_postgres::error::{ErrorPosition, Severity};
use tokio_postgres::{CancelToken, Client, Config, Error, SimpleQueryMessage};
use tokio_postgres_rustls::MakeRustlsConnect;

use super::run::{Cell, Column, Sink};
use super::{Access, CANCEL_TIMEOUT, DbError, Password, Server, Tls, only_reads, tls};

pub struct Postgres {
    client: Client,
    tls: MakeRustlsConnect,
    access: Access,
}

pub struct Canceller {
    token: CancelToken,
    tls: MakeRustlsConnect,
}

impl Canceller {
    pub async fn cancel(self) {
        let _ = timeout(CANCEL_TIMEOUT, self.token.cancel_query(self.tls)).await;
    }
}

impl Postgres {
    pub async fn open(
        server: &Server,
        password: Option<&Password>,
        access: Access,
        schema: Option<&str>,
    ) -> Result<Self, DbError> {
        let mut config = Config::new();
        config
            .host(&server.host)
            .port(server.port)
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

        let tls = MakeRustlsConnect::new(tls::client_config(&server.tls)?);
        let (client, connection) = config
            .connect(tls.clone())
            .await
            .map_err(|error| db_error(&error, ""))?;
        tokio::spawn(connection);

        Ok(Self {
            client,
            tls,
            access,
        })
    }

    pub fn canceller(&self) -> Canceller {
        Canceller {
            token: self.client.cancel_token(),
            tls: self.tls.clone(),
        }
    }

    pub async fn run(&mut self, sql: &str, sink: &mut Sink) -> Result<Option<u64>, DbError> {
        if self.access == Access::Write {
            return self.statement(sql, sink).await;
        }

        // The leading ROLLBACK covers a late cancel that hit the closing one.
        // SELECT 1 fixes the mode: SET TRANSACTION READ WRITE is refused after it
        self.client
            .batch_execute("ROLLBACK; BEGIN READ ONLY; SELECT 1")
            .await
            .map_err(|error| db_error(&error, ""))?;
        let result = self.statement(sql, sink).await;
        let _ = self.client.batch_execute("ROLLBACK").await;

        result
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
        if width > 0 {
            sink.columns(columns).await;
        }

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
                            Ok(Some(value)) => Cell::text(value),
                            Ok(None) => Cell::Null,
                            Err(error) => Cell::text(&error.to_string()),
                        })
                        .collect();
                    let was_stopped = sink.stopped();
                    let wanted = sink.row(cells).await;

                    let droppable = self.access == Access::ReadOnly || only_reads(sql);
                    if !wanted && !was_stopped && droppable {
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
                    if sink.stopped() && !error.is_closed() {
                        return Ok(None);
                    }
                    return Err(db_error(&error, sql));
                }
            }
        }

        Ok(affected)
    }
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
    }
}
