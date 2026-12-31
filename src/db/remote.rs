use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, Error};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{
    AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader, copy, sink as nowhere,
};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::mpsc;
use tokio::task::block_in_place;
use tokio::time::timeout;

use super::run::{Cell, Column, Row, Sink};
use super::{Access, DbError, MAX_RESULT_LONG_BYTES, MAX_VALUE_BYTES, only_reads};
use crate::ssh::{Tunnel, plain};

const PROGRAM: &str = include_str!("remote.py");
// Nothing of the user is in it: `ssh` hands it to a shell there, which can be any
static COMMAND: LazyLock<String> = LazyLock::new(|| {
    format!(
        r#"exec /bin/sh -c 'exec python3 -I -B -c "import sys;exec(sys.stdin.buffer.read({}))"'"#,
        PROGRAM.len()
    )
});

const READY: &[u8] = b"unidb-ready\n";
// What a shell can say before the program starts
const MAX_GREETING: usize = 256 * 1024;
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 1024 * 1024;
const MAX_SAID_BYTES: usize = 8 * 1024;
const MAX_COLUMNS: usize = 32_767;
const MAX_FILES: usize = 1_000;
const MAX_FOLDER_BYTES: usize = 4_096;
const MAX_FILE_NAME_CHARS: usize = 255;
// An honest schema needs far fewer steps to be read
const MAX_SCHEMA_STEPS: i32 = 100_000;
// The program there ends after two minutes without a word, and with it every lock on the file
const BEAT: Duration = Duration::from_secs(30);
const END_WAIT: Duration = Duration::from_secs(2);
const PING_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Opened,
    Pong,
    Columns {
        names: Vec<String>,
        writes: bool,
        schema: Option<Vec<String>>,
    },
    End {
        affected: Option<u64>,
    },
    Failed {
        message: String,
        code: Option<String>,
        #[serde(default)]
        schema: Option<Vec<String>>,
    },
    Size(u64),
    Files {
        dir: String,
        // Whether it is a file, and its name: folders come first
        found: Vec<(bool, String)>,
        is_cut: bool,
    },
}

pub struct RemoteFile {
    pub name: String,
    pub is_folder: bool,
}

pub struct RemoteFolder {
    pub path: String,
    pub files: Vec<RemoteFile>,
    // There are more than are shown
    pub is_cut: bool,
}

// The program on the server, which ends when its input does
struct Helper {
    child: Child,
    requests: mpsc::UnboundedSender<Value>,
    output: BufReader<ChildStdout>,
    said: Arc<Mutex<Vec<u8>>>,
    host: String,
}

impl Helper {
    async fn start(tunnel: &Tunnel, request: Value) -> Result<Self, DbError> {
        let mut child = tunnel
            .run(&COMMAND)
            .map_err(|error| DbError::lost(error.text))?;
        let lost = || DbError::lost("cannot start ssh");
        let input = child.stdin.take().ok_or_else(lost)?;
        let output = child.stdout.take().ok_or_else(lost)?;
        let stderr = child.stderr.take().ok_or_else(lost)?;
        let said = Arc::default();
        tokio::spawn(listen(stderr, Arc::clone(&said)));
        let (requests, queue) = mpsc::unbounded_channel();
        let _ = requests.send(request);
        tokio::spawn(write(input, queue));

        let mut helper = Self {
            child,
            requests,
            output: BufReader::new(output),
            said,
            host: tunnel.host().to_string(),
        };
        if !find_ready(&mut helper.output).await {
            return Err(helper.ended().await);
        }

        Ok(helper)
    }

    fn send(&self, request: Value) {
        let _ = self.requests.send(request);
    }

    async fn ended(&mut self) -> DbError {
        let status = timeout(END_WAIT, self.child.wait()).await;
        let _ = self.child.start_kill();
        if let Ok(Ok(status)) = status
            && status.code() == Some(127)
        {
            return lacks_python(format!("No python3 on {}", self.host));
        }

        ended_with(&said_text(&self.said), &self.host)
    }

    // Nothing after it can be trusted
    fn garbled(&mut self) -> DbError {
        let _ = self.child.start_kill();
        DbError::lost(format!(
            "{} sent something that is not an answer",
            self.host
        ))
    }

    async fn tag(&mut self) -> Result<u8, DbError> {
        match self.output.read_u8().await {
            Ok(tag) => Ok(tag),
            Err(_) => Err(self.ended().await),
        }
    }

    async fn block(&mut self, max: usize) -> Result<Vec<u8>, DbError> {
        let len = self
            .output
            .read_u32()
            .await
            .map_or(usize::MAX, |len| len as usize);
        if len > max {
            return Err(self.garbled());
        }
        match read_exactly(&mut self.output, len).await {
            Some(bytes) => Ok(bytes),
            None => Err(self.ended().await),
        }
    }

    async fn reply(&mut self) -> Result<Reply, DbError> {
        let body = self.block(MAX_MESSAGE_BYTES).await?;

        serde_json::from_slice(&body).map_err(|_| self.garbled())
    }

    // For an answer that comes alone
    async fn only_reply(&mut self) -> Result<Reply, DbError> {
        if self.tag().await? != b'J' {
            return Err(self.garbled());
        }

        match self.reply().await? {
            Reply::Failed { message, code, .. } => Err(self.failed(message, code)),
            reply => Ok(reply),
        }
    }

    fn failed(&self, message: String, code: Option<String>) -> DbError {
        if code.as_deref() == Some(NO_PYTHON) {
            return lacks_python(format!("{}: {}", self.host, plain(&message)));
        }

        DbError {
            // As for a local file: this one is no database
            connection_lost: code.as_deref() == Some("26"),
            message: plain(&message),
            code,
            ..DbError::default()
        }
    }

    // None when it is garbled or has ended
    async fn row(&mut self, width: usize, mut sink: Option<&mut Sink>) -> Option<Row> {
        let mut row = Vec::new();
        let mut kept = 0;
        for _ in 0..width {
            let cell = match self.output.read_u8().await.ok()? {
                b'n' => Cell::Null,
                b'i' => Cell::Number(self.output.read_i64().await.ok()?.to_string()),
                b'f' => Cell::Number(format!("{:?}", self.output.read_f64().await.ok()?)),
                tag @ (b't' | b'b') => {
                    let len = usize::try_from(self.output.read_u64().await.ok()?).ok()?;
                    let sent = self.output.read_u32().await.ok()? as usize;
                    if sent > MAX_VALUE_BYTES || sent > len {
                        return None;
                    }
                    let keep = sink.as_mut().map_or(0, |sink| sink.cap(len)).min(sent);
                    kept += keep;
                    if kept > MAX_RESULT_LONG_BYTES {
                        return None;
                    }
                    let head = read_exactly(&mut self.output, keep).await?;
                    let mut rest = (&mut self.output).take((sent - keep) as u64);
                    copy(&mut rest, &mut nowhere()).await.ok()?;
                    if tag == b't' {
                        text_cell(head, len)
                    } else {
                        Cell::Bytes { head, len }
                    }
                }
                _ => return None,
            };
            if sink.is_some() {
                row.push(cell);
            }
        }

        Some(row)
    }
}

// A code of its own, so that a server without it is not taken for one that is offline
const NO_PYTHON: &str = "python3";

fn lacks_python(message: String) -> DbError {
    DbError {
        code: Some(NO_PYTHON.to_string()),
        hint: Some("Edit the connection to download a copy.".to_string()),
        ..DbError::lost(message)
    }
}

impl DbError {
    // Only a copy of the file can be had from there
    pub fn is_without_python(&self) -> bool {
        self.code.as_deref() == Some(NO_PYTHON)
    }
}

fn ended_with(said: &str, host: &str) -> DbError {
    if said.contains("Session open refused by peer") {
        return DbError {
            code: Some("ssh".to_string()),
            hint: Some("Close a tab, or raise MaxSessions in its sshd_config.".to_string()),
            ..DbError::lost(format!("{host} allows no more SSH sessions"))
        };
    }
    if said.is_empty() {
        return DbError::lost(format!("the connection to {host} has ended"));
    }

    DbError::lost(said)
}

fn text_cell(mut head: Vec<u8>, len: usize) -> Cell {
    match str::from_utf8(&head) {
        Ok(_) => {}
        // Cut inside a letter
        Err(error) if error.error_len().is_none() && head.len() < len => {
            head.truncate(error.valid_up_to());
        }
        Err(_) => return Cell::Bytes { head, len },
    }

    match String::from_utf8(head) {
        Ok(text) if text.len() == len => Cell::Text(text),
        Ok(head) => Cell::CutText { head, len },
        Err(error) => Cell::Bytes {
            head: error.into_bytes(),
            len,
        },
    }
}

// Not as much as is announced, but as much as comes
async fn read_exactly(output: &mut (impl AsyncRead + Unpin), len: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    output.take(len as u64).read_to_end(&mut bytes).await.ok()?;

    (bytes.len() == len).then_some(bytes)
}

// A shell can greet before it runs anything
async fn find_ready(output: &mut BufReader<ChildStdout>) -> bool {
    let mut last = Vec::with_capacity(READY.len());
    for _ in 0..MAX_GREETING {
        let Ok(byte) = output.read_u8().await else {
            return false;
        };
        if last.len() == READY.len() {
            last.remove(0);
        }
        last.push(byte);
        if last == READY {
            return true;
        }
    }

    false
}

async fn write(mut input: ChildStdin, mut queue: mpsc::UnboundedReceiver<Value>) {
    if input.write_all(PROGRAM.as_bytes()).await.is_err() {
        return;
    }
    loop {
        let mut line = match timeout(BEAT, queue.recv()).await {
            Ok(Some(request)) => request.to_string(),
            Ok(None) => return,
            Err(_) => String::new(),
        };
        line.push('\n');
        let written = async {
            input.write_all(line.as_bytes()).await?;
            input.flush().await
        };
        if written.await.is_err() {
            return;
        }
    }
}

async fn listen(mut stderr: ChildStderr, said: Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0; 1024];
    while let Ok(count @ 1..) = stderr.read(&mut chunk).await {
        let mut said = said.lock().unwrap_or_else(PoisonError::into_inner);
        let left = MAX_SAID_BYTES.saturating_sub(said.len());
        said.extend_from_slice(&chunk[..count.min(left)]);
    }
}

fn said_text(said: &Mutex<Vec<u8>>) -> String {
    let said = said.lock().unwrap_or_else(PoisonError::into_inner);

    plain(String::from_utf8_lossy(&said).trim())
}

// The tables of the file without their rows. The declared types and the place of an error come
// from it, for Python tells neither. The text is of the server: it can only make tables and views
struct Mirror(Option<Connection>);

impl Mirror {
    fn new(schema: &[String]) -> Self {
        Self(Self::build(schema).ok())
    }

    fn build(schema: &[String]) -> Result<Connection, Error> {
        let mut conn = Connection::open_in_memory()?;
        conn.progress_handler(MAX_SCHEMA_STEPS, Some(|| true))?;
        conn.authorizer(Some(|context: AuthContext<'_>| match context.action {
            // A stored table never comes from a query
            AuthAction::Select
            | AuthAction::Attach { .. }
            | AuthAction::CreateVtable { .. }
            | AuthAction::Function { .. }
            | AuthAction::Unknown { .. } => Authorization::Deny,
            _ => Authorization::Allow,
        }))?;
        for sql in schema {
            let start = sql.get(..13).unwrap_or_default().to_ascii_lowercase();
            if start == "create table " || start.starts_with("create view ") {
                // A table of a module that is not here has no types
                let _ = conn.execute(sql, []);
            }
        }
        conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;

        Ok(conn)
    }

    fn types(&self, sql: &str) -> Vec<String> {
        let Some(statement) = self.0.as_ref().and_then(|conn| conn.prepare(sql).ok()) else {
            return Vec::new();
        };

        statement
            .columns()
            .map(|column| column.decl_type().unwrap_or_default().to_lowercase())
            .collect()
    }

    fn position(&self, sql: &str, message: &str) -> Option<usize> {
        match self.0.as_ref()?.prepare(sql) {
            Err(Error::SqlInputError { msg, offset, .. }) if msg == message => {
                usize::try_from(offset).ok()
            }
            _ => None,
        }
    }
}

// A SQLite file on a server
pub struct Remote {
    helper: Helper,
    mirror: Mirror,
    next_run: u64,
}

pub struct Canceller {
    requests: mpsc::UnboundedSender<Value>,
    run_id: u64,
}

impl Canceller {
    pub fn cancel(&self) {
        let _ = self.requests.send(json!({"cancel": self.run_id}));
    }
}

impl Remote {
    pub async fn open(tunnel: &Tunnel, path: &Path, access: Access) -> Result<Self, DbError> {
        let request = json!({"open": path, "may_write": access == Access::Write});
        let mut helper = Helper::start(tunnel, request).await?;
        match helper.only_reply().await? {
            Reply::Opened => Ok(Self {
                helper,
                mirror: Mirror(None),
                next_run: 0,
            }),
            _ => Err(helper.garbled()),
        }
    }

    pub fn canceller(&self) -> Canceller {
        Canceller {
            requests: self.helper.requests.clone(),
            run_id: self.next_run,
        }
    }

    pub async fn answers(&mut self) -> bool {
        self.helper.send(json!({"ping": true}));
        let answer = timeout(PING_TIMEOUT, self.helper.only_reply()).await;

        matches!(answer, Ok(Ok(Reply::Pong)))
    }

    pub async fn run(&mut self, sql: &str, sink: &mut Sink) -> Result<Option<u64>, DbError> {
        let canceller = self.canceller();
        self.next_run += 1;
        let (cell, room) = sink.room();
        self.helper.send(json!({
            "run": canceller.run_id,
            "sql": sql,
            "cell": cell,
            "room": room,
        }));

        let mut width = None;
        let mut writes = false;
        let mut is_wanted = true;
        loop {
            match self.helper.tag().await? {
                b'R' => {
                    let Some(width) = width else {
                        return Err(self.helper.garbled());
                    };
                    let sink_or_none = is_wanted.then_some(&mut *sink);
                    let Some(row) = self.helper.row(width, sink_or_none).await else {
                        // The end of the stream reads like a row that is cut
                        let is_over = self.helper.tag().await;
                        return Err(is_over.err().unwrap_or_else(|| self.helper.garbled()));
                    };
                    if is_wanted && !sink.row(row).await {
                        is_wanted = false;
                        // A stopped write goes on to its end, or it would be rolled back
                        if !writes {
                            canceller.cancel();
                        }
                    }
                }
                b'J' => match self.helper.reply().await? {
                    Reply::Columns {
                        names,
                        writes: is_write,
                        schema,
                    } if width.is_none() && (1..=MAX_COLUMNS).contains(&names.len()) => {
                        width = Some(names.len());
                        writes = is_write && !only_reads(sql);
                        self.renew_mirror(schema);
                        let types = block_in_place(|| self.mirror.types(sql));
                        let mut types = Some(types)
                            .filter(|types| types.len() == names.len())
                            .unwrap_or_default()
                            .into_iter();
                        let columns = names.into_iter().map(|name| Column {
                            name,
                            type_name: types.next().unwrap_or_default(),
                        });
                        sink.columns(columns.collect()).await;
                    }
                    Reply::End { affected } => return Ok(affected),
                    // It was told to stop
                    Reply::Failed { .. } if !is_wanted && !writes => return Ok(None),
                    Reply::Failed {
                        message,
                        code,
                        schema,
                    } => {
                        self.renew_mirror(schema);
                        let position = block_in_place(|| self.mirror.position(sql, &message));
                        return Err(DbError {
                            position,
                            ..self.helper.failed(message, code)
                        });
                    }
                    _ => return Err(self.helper.garbled()),
                },
                _ => return Err(self.helper.garbled()),
            }
        }
    }

    fn renew_mirror(&mut self, schema: Option<Vec<String>>) {
        if let Some(schema) = schema {
            self.mirror = block_in_place(|| Mirror::new(&schema));
        }
    }
}

// What is in a folder of the server; without a path in the home folder
pub async fn remote_folder(tunnel: &Tunnel, path: &str) -> Result<RemoteFolder, DbError> {
    let path = if path.is_empty() { "~/" } else { path };
    let mut helper = Helper::start(tunnel, json!({"list": path})).await?;
    let Reply::Files { dir, found, is_cut } = helper.only_reply().await? else {
        return Err(helper.garbled());
    };
    if dir.len() > MAX_FOLDER_BYTES || dir.contains(char::is_control) {
        return Err(helper.garbled());
    }

    let is_name = |name: &str| {
        name.chars().count() <= MAX_FILE_NAME_CHARS
            && !matches!(name, "" | "." | "..")
            && !name.contains(|next: char| next == '/' || next.is_control())
    };
    let is_cut = is_cut || found.len() > MAX_FILES;
    let files = found
        .into_iter()
        .take(MAX_FILES)
        .filter(|(_, name)| is_name(name))
        .map(|(is_file, name)| RemoteFile {
            name,
            is_folder: !is_file,
        })
        .collect();

    Ok(RemoteFolder {
        path: dir,
        files,
        is_cut,
    })
}

// The chunks of a copy that SQLite has made there, one after another
pub(super) struct Backup {
    helper: Helper,
    pub size: u64,
    read: u64,
}

impl Backup {
    pub async fn start(tunnel: &Tunnel, path: &Path) -> Result<Self, DbError> {
        let mut helper = Helper::start(tunnel, json!({"copy": path})).await?;
        match helper.only_reply().await? {
            Reply::Size(size) => Ok(Self {
                helper,
                size,
                read: 0,
            }),
            _ => Err(helper.garbled()),
        }
    }

    // None when all of it is here
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, DbError> {
        match self.helper.tag().await? {
            b'C' => {
                let chunk = self.helper.block(MAX_CHUNK_BYTES).await?;
                self.read += chunk.len() as u64;
                Ok(Some(chunk))
            }
            b'J' => match self.helper.reply().await? {
                Reply::End { .. } if self.read == self.size => Ok(None),
                _ => Err(self.helper.garbled()),
            },
            _ => Err(self.helper.garbled()),
        }
    }
}
