use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crc::{CRC_32_CKSUM, Crc, Digest};
use rusqlite::OpenFlags;
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::ChildStdout;
use tokio::sync::watch;
use tokio::task::spawn_blocking;
use tokio::time::sleep;

use super::DbError;
use super::remote::Backup;
use crate::ssh::{Tunnel, plain};

// Constant, as every command for a server: the path comes through the input, and only `sh` of the
// system reads them, whatever the login shell is
const READ: &str = r#"exec /bin/sh -c 'p=$(cat; echo x); p=${p%x}; case $p in "~/"*) p=$HOME/${p#"~/"};; esac; if [ -f "$p" ]; then echo unidb-file; exec cat "$p"; fi; echo unidb-none'"#;
const SUM: &str = r#"exec /bin/sh -c 'p=$(cat; echo x); p=${p%x}; case $p in "~/"*) p=$HOME/${p#"~/"};; esac; echo unidb-file; for f in "$p" "$p-wal"; do if [ -f "$f" ]; then cksum < "$f"; else echo none; fi; done'"#;
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
const TRIES: usize = 3;
const TRY_AGAIN: Duration = Duration::from_secs(1);
// One step can take long in a file made to be slow
const STEPS: i32 = 100;
const CHUNK: usize = 64 * 1024;
const MAX_GREETING_LINES: usize = 1_000;
const MAX_LINE_BYTES: u64 = 4_096;
static CKSUM: Crc<u32> = Crc::<u32>::new(&CRC_32_CKSUM);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyProgress {
    pub done: u64,
    pub total: Option<u64>,
}

// Puts the database of the server at `to` as it was at one moment, and only when it is whole.
// Dropping the future leaves nothing
pub async fn copy_remote(
    tunnel: &Tunnel,
    path: &Path,
    to: &Path,
    progress: &watch::Sender<CopyProgress>,
) -> Result<(), DbError> {
    let folder = to
        .parent()
        .ok_or_else(|| DbError::new("the file has no folder"))?;
    // SQLite would take the pages of another database for those of this one
    for end in ["-wal", "-journal"] {
        if beside(to, end).exists() {
            let name = to.display();
            return Err(DbError::new(format!(
                "{name} is in use: {name}{end} exists"
            )));
        }
    }

    let dir = tempfile::Builder::new()
        .prefix(".unidb-copy-")
        .tempdir_in(folder)
        .map_err(not_written)?;
    let file = dir.path().join("copy");
    let is_checked = match backup(tunnel, path, &file, progress).await {
        Err(error) if error.is_copy_only() => {
            read_twice(tunnel, path, &file, progress).await?;
            false
        }
        backup => backup.map(|()| true)?,
    };

    let to = to.to_path_buf();
    let caller = Caller::default();
    let is_gone = Arc::clone(&caller.0);
    spawn_blocking(move || {
        finish(&file, is_checked, &is_gone)?;
        std::fs::File::open(&file)
            .and_then(|file| file.sync_all())
            .map_err(not_written)?;
        if !is_gone.load(Ordering::SeqCst) {
            std::fs::rename(&file, &to).map_err(not_written)?;
        }
        drop(dir);

        Ok(())
    })
    .await
    .unwrap_or_else(|_| Err(DbError::new("the copy stopped")))
}

// Work on a thread of its own goes on when its future is dropped, so it has to be told
#[derive(Default)]
struct Caller(Arc<AtomicBool>);

impl Drop for Caller {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn beside(path: &Path, end: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(end);

    name.into()
}

fn not_written(error: io::Error) -> DbError {
    DbError::new(format!("cannot write the copy: {error}"))
}

async fn create(file: &Path) -> Result<File, DbError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);

    options.open(file).map(File::from_std).map_err(not_written)
}

async fn backup(
    tunnel: &Tunnel,
    path: &Path,
    file: &Path,
    progress: &watch::Sender<CopyProgress>,
) -> Result<(), DbError> {
    let mut backup = Backup::start(tunnel, path).await?;
    let mut copy = create(file).await?;
    let mut done = 0;
    while let Some(chunk) = backup.next().await? {
        copy.write_all(&chunk).await.map_err(not_written)?;
        done += chunk.len() as u64;
        progress.send_replace(CopyProgress {
            done,
            total: Some(backup.size),
        });
    }

    copy.flush().await.map_err(not_written)
}

// Nobody there can lock the file without python3, or without locking out those who write it. But when
// a second reading finds what the first one did, both files stood still in between, and SQLite reads
// what stood still like after a crash
async fn read_twice(
    tunnel: &Tunnel,
    path: &Path,
    file: &Path,
    progress: &watch::Sender<CopyProgress>,
) -> Result<(), DbError> {
    for _ in 0..TRIES {
        let database = fetch(tunnel, path, file, progress)
            .await?
            .ok_or_else(|| DbError::new(format!("no file at {}", path.display())))?;
        let wal_file = beside(file, "-wal");
        let wal = fetch(tunnel, &beside(path, "-wal"), &wal_file, progress).await?;
        // Its journal can name any file of this computer, so it is never put beside the copy
        let is_written = has_journal(tunnel, path).await?;
        if !is_written && sums(tunnel, path).await? == [Some(database), wal] {
            return Ok(());
        }
        if wal_file.exists() {
            std::fs::remove_file(&wal_file).map_err(not_written)?;
        }
        sleep(TRY_AGAIN).await;
    }

    Err(DbError::new(format!(
        "No whole copy: something writes to the file on {} all the time, and nothing can hold it \
         still. Try again when it is quiet.",
        tunnel.host()
    )))
}

struct Output {
    child: tokio::process::Child,
    stdout: BufReader<ChildStdout>,
    // The words before what was asked for
    is_there: bool,
}

async fn start(tunnel: &Tunnel, command: &'static str, path: &Path) -> Result<Output, DbError> {
    let mut child = tunnel
        .run(command)
        .map_err(|error| DbError::lost(error.text))?;
    let ended = || DbError::lost(format!("the connection to {} has ended", tunnel.host()));
    let mut stdin = child.stdin.take().ok_or_else(ended)?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or_else(ended)?);
    let _ = stdin.write_all(path.as_os_str().as_encoded_bytes()).await;
    drop(stdin);

    for _ in 0..MAX_GREETING_LINES {
        let line = line(&mut stdout).await;
        // A greeting can end without a line break
        let is_there = line.ends_with(b"unidb-file\n");
        if is_there || line.ends_with(b"unidb-none\n") {
            return Ok(Output {
                child,
                stdout,
                is_there,
            });
        }
        if line.is_empty() {
            break;
        }
    }

    drop(stdout);
    Err(said(child).await.unwrap_or_else(ended))
}

async fn line(stdout: &mut BufReader<ChildStdout>) -> Vec<u8> {
    let mut line = Vec::new();
    let _ = stdout
        .take(MAX_LINE_BYTES)
        .read_until(b'\n', &mut line)
        .await;

    line
}

async fn said(mut child: tokio::process::Child) -> Option<DbError> {
    let mut said = Vec::new();
    let stderr = child.stderr.take()?;
    stderr
        .take(MAX_LINE_BYTES)
        .read_to_end(&mut said)
        .await
        .ok()?;
    let text = plain(String::from_utf8_lossy(&said).trim());

    (!text.is_empty()).then(|| DbError::new(text))
}

type Sum = (u32, u64);

// None when there is no such file, or it is empty
async fn fetch(
    tunnel: &Tunnel,
    path: &Path,
    file: &Path,
    progress: &watch::Sender<CopyProgress>,
) -> Result<Option<Sum>, DbError> {
    let mut output = start(tunnel, READ, path).await?;
    if !output.is_there {
        return Ok(None);
    }

    let mut copy = create(file).await?;
    let mut chunk = vec![0; CHUNK];
    let mut digest = CKSUM.digest();
    let mut len = 0;
    loop {
        let count = output.stdout.read(&mut chunk).await.unwrap_or(0);
        if count == 0 {
            break;
        }
        copy.write_all(&chunk[..count]).await.map_err(not_written)?;
        digest.update(&chunk[..count]);
        len += count as u64;
        progress.send_replace(CopyProgress {
            done: len,
            total: None,
        });
    }
    copy.flush().await.map_err(not_written)?;
    if !output
        .child
        .wait()
        .await
        .is_ok_and(|status| status.success())
    {
        let ended = || DbError::lost(format!("{} stopped sending the file", tunnel.host()));
        return Err(said(output.child).await.unwrap_or_else(ended));
    }

    Ok((len > 0).then(|| (posix_sum(digest, len), len)))
}

// `cksum` adds the length without its leading zeros, the lowest byte first
fn posix_sum(mut digest: Digest<'_, u32>, len: u64) -> u32 {
    let bytes = len.to_le_bytes();
    let used = 8 - len.leading_zeros() as usize / 8;
    digest.update(&bytes[..used]);

    digest.finalize()
}

async fn has_journal(tunnel: &Tunnel, path: &Path) -> Result<bool, DbError> {
    let mut output = start(tunnel, READ, &beside(path, "-journal")).await?;
    let mut magic = [0; 8];

    Ok(output.is_there
        && output.stdout.read_exact(&mut magic).await.is_ok()
        && magic == JOURNAL_MAGIC)
}

async fn sums(tunnel: &Tunnel, path: &Path) -> Result<[Option<Sum>; 2], DbError> {
    let mut output = start(tunnel, SUM, path).await?;
    let mut sums = [None, None];
    for sum in &mut sums {
        let line = line(&mut output.stdout).await;
        let line = String::from_utf8_lossy(&line);
        let mut parts = line.split_whitespace();
        *sum = parts
            .next()
            .and_then(|sum| sum.parse().ok())
            .zip(parts.next().and_then(|len| len.parse().ok()))
            .filter(|(_, len)| *len > 0);
    }

    Ok(sums)
}

// One file, with what was beside it, that needs no more than the right to read
fn finish(file: &Path, is_checked: bool, is_gone: &Arc<AtomicBool>) -> Result<(), DbError> {
    let failed = |error: rusqlite::Error| DbError::new(format!("the copy is not whole: {error}"));
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut conn = rusqlite::Connection::open_with_flags(file, flags).map_err(failed)?;
    let is_gone = Arc::clone(is_gone);
    conn.progress_handler(STEPS, Some(move || is_gone.load(Ordering::SeqCst)))
        .map_err(failed)?;
    // The conditions of the file are not run: it is of the server
    conn.execute_batch("pragma trusted_schema = off; pragma ignore_check_constraints = on")
        .map_err(failed)?;
    if !is_checked {
        let found: String = conn
            .query_row("pragma quick_check(1)", [], |row| row.get(0))
            .map_err(failed)?;
        if found != "ok" {
            return Err(DbError::new(format!("the copy is not whole: {found}")));
        }
    }
    conn.query_row("pragma journal_mode = delete", [], |_| Ok(()))
        .map_err(failed)?;

    conn.close().map_err(|(_, error)| failed(error))
}
