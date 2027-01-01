use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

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

use super::run::{Answer, Cell, Column, Row, Sink};
use super::sqlite::authorize;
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
// Far more than SQLite makes of an expression without a name
const MAX_NAME_CHARS: usize = 1_000;
const MAX_TABLES: usize = 100;
const MAX_TABLE_COLUMNS: usize = 10_000;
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
        tables: Vec<Table>,
    },
    End {
        affected: Option<u64>,
    },
    Failed {
        message: String,
        code: Option<String>,
        #[serde(default)]
        tables: Vec<Table>,
    },
    Size(u64),
    Files {
        dir: String,
        // Whether it is a file, and its name: folders come first
        found: Vec<(bool, String)>,
        is_cut: bool,
    },
}

// Whether it is a temporary one, its name, and its columns with their declared types
#[derive(Deserialize)]
struct Table(bool, String, Vec<(String, String)>);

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
            return copy_only(NO_PYTHON, format!("No python3 on {}", self.host));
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
        let message = plain(&message);
        match code.as_deref() {
            Some(NO_PYTHON) => copy_only(NO_PYTHON, format!("{}: {message}", self.host)),
            Some(OTHER_OWNER) => copy_only(OTHER_OWNER, message),
            _ => DbError {
                // As for a local file: this one is no database
                connection_lost: code.as_deref() == Some("26"),
                message,
                code: code.as_deref().and_then(sqlite_code),
                ..DbError::default()
            },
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
                tag @ (b't' | b'x' | b'b') => {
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
                    match tag {
                        b't' => text_cell(head, len),
                        // The server saw that the part it left out is what is not UTF-8
                        _ => Cell::Bytes {
                            head,
                            len,
                            is_text: tag == b'x',
                        },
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

// Codes of their own, so that such a server is not taken for one that is offline
const NO_PYTHON: &str = "python3";
const OTHER_OWNER: &str = "owner";

fn copy_only(code: &str, message: String) -> DbError {
    DbError {
        code: Some(code.to_string()),
        hint: Some("Edit the connection to download a copy.".to_string()),
        ..DbError::lost(message)
    }
}

impl DbError {
    // The file can not be opened there, but a copy of it can be had
    pub fn is_copy_only(&self) -> bool {
        matches!(self.code.as_deref(), Some(NO_PYTHON | OTHER_OWNER))
    }
}

// The screens know the codes of other databases, and those are not for a server to pick
fn sqlite_code(code: &str) -> Option<String> {
    let code: u16 = code.parse().ok()?;

    ((1..=26).contains(&(code % 256)) && code != 1045).then(|| code.to_string())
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
    let broken = |head| Cell::Bytes {
        head,
        len,
        is_text: true,
    };
    match str::from_utf8(&head) {
        Ok(_) => {}
        // Cut inside a letter
        Err(error) if error.error_len().is_none() && head.len() < len => {
            head.truncate(error.valid_up_to());
        }
        Err(_) => return broken(head),
    }

    match String::from_utf8(head) {
        Ok(text) if text.len() == len => Cell::Text(text),
        Ok(head) => Cell::CutText { head, len },
        Err(error) => broken(error.into_bytes()),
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

// Empty tables with the columns of those that a statement names. The declared types and the place
// of an error come from preparing it here, for Python tells neither. Nothing here is ever run, and
// what the server names is only ever a quoted name, its types too
struct Mirror(Option<Connection>);

impl Mirror {
    fn new(tables: &[Table]) -> Self {
        Self(Self::build(tables).ok())
    }

    fn build(tables: &[Table]) -> Result<Connection, Error> {
        let mut conn = Connection::open_in_memory()?;
        let mut count = 0;
        for Table(is_temporary, name, columns) in tables.iter().take(MAX_TABLES) {
            count += columns.len();
            if count > MAX_TABLE_COLUMNS {
                break;
            }
            let columns: Vec<_> = columns
                .iter()
                .map(|(name, type_name)| format!("{} {}", quoted(name), quoted(type_name)))
                .collect();
            let temporary = if *is_temporary { "temp" } else { "" };
            let sql = format!(
                "create {temporary} table {} ({})",
                quoted(name),
                columns.join(", ")
            );
            // Without one of them the others still have their types
            let _ = conn.execute(&sql, []);
        }
        // Some settings hold for the whole program from the moment they are prepared
        conn.authorizer(Some(authorize))?;

        Ok(conn)
    }

    fn columns(&self, sql: &str, names: Vec<String>) -> Vec<Column> {
        let statement = self.0.as_ref().and_then(|conn| conn.prepare(sql).ok());
        let known = statement.as_ref().map(|statement| statement.columns());
        let known: Option<Vec<_>> = known
            .filter(|known| known.len() == names.len())
            .map(Iterator::collect);

        names
            .into_iter()
            .enumerate()
            .map(|(index, name)| {
                let known = known.as_ref().map(|known| &known[index]);
                Column {
                    name: known
                        .map(|known| known.name())
                        .filter(|known| is_cut_at_bracket(&name, known))
                        .unwrap_or(&name)
                        .chars()
                        .take(MAX_NAME_CHARS)
                        .collect(),
                    type_name: known
                        .and_then(|known| known.decl_type())
                        .unwrap_or_default()
                        .chars()
                        .take(MAX_NAME_CHARS)
                        .collect::<String>()
                        .to_lowercase(),
                }
            })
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

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

// Python before 3.7 takes a "[" for the start of a note
fn is_cut_at_bracket(cut: &str, whole: &str) -> bool {
    whole
        .strip_prefix(cut)
        .is_some_and(|rest| rest.trim_start().starts_with('['))
}

// A SQLite file on a server
pub struct Remote {
    helper: Helper,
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

    pub async fn run(&mut self, sql: &str, sink: &mut Sink) -> Result<Answer, DbError> {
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
        let answer = |affected, writes| Answer {
            affected,
            may_have_written: writes,
            is_cut: false,
        };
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
                        tables,
                    } if width.is_none() && (1..=MAX_COLUMNS).contains(&names.len()) => {
                        width = Some(names.len());
                        writes = is_write && !only_reads(sql);
                        let columns = block_in_place(|| Mirror::new(&tables).columns(sql, names));
                        sink.columns(columns).await;
                    }
                    Reply::End { affected } => return Ok(answer(affected, writes)),
                    // It was told to stop
                    Reply::Failed { .. } if !is_wanted && !writes => {
                        return Ok(answer(None, false));
                    }
                    Reply::Failed {
                        message,
                        code,
                        tables,
                    } => {
                        let position =
                            block_in_place(|| Mirror::new(&tables).position(sql, &message));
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
                if self.read > self.size {
                    return Err(self.helper.garbled());
                }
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
