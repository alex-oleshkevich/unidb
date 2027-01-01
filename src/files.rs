use std::fs::{self, File, OpenOptions};
use std::io::{Error, ErrorKind, Read as _, Result};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use nix::libc::O_NONBLOCK;

const MEGABYTE: u64 = 1024 * 1024;

// A file named or sent by someone else: a pipe would hang the reader, a device would never end
pub fn open(path: &Path) -> Result<File> {
    let not_a_file = || Error::other("it is not a file");
    // Asked before too: opening a device can already change something
    if !fs::metadata(path)?.is_file() {
        return Err(not_a_file());
    }

    // A pipe can take the place of the file right here, and opening one waits for a writer
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(not_a_file());
    }

    Ok(file)
}

// By what was read: the size a file tells can be wrong, and it can grow
pub fn read(path: &Path, max_megabytes: u64) -> Result<Vec<u8>> {
    let max_bytes = max_megabytes * MEGABYTE;
    let mut bytes = Vec::new();
    open(path)?.take(max_bytes + 1).read_to_end(&mut bytes)?;
    check_size(bytes.len(), max_megabytes)?;

    Ok(bytes)
}

// Tells two texts nobody can read apart. No program can set the change time back
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    inode: u64,
    changed: (i64, i64),
}

// What stands at a path now: a save must not replace what the user has not seen
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OnDisk {
    Gone,
    Text(String),
    Unreadable { error: String, stamp: Option<Stamp> },
}

impl OnDisk {
    pub fn read(path: &Path, max_megabytes: u64) -> Self {
        let stamp = fs::metadata(path)
            .map(|found| Stamp {
                inode: found.ino(),
                changed: (found.ctime(), found.ctime_nsec()),
            })
            .ok();
        match read_text(path, max_megabytes) {
            Ok(text) => Self::Text(text),
            Err(error) if error.kind() == ErrorKind::NotFound => Self::Gone,
            Err(error) => Self::Unreadable {
                error: error.to_string(),
                stamp,
            },
        }
    }
}

pub fn check_size(bytes: usize, max_megabytes: u64) -> Result<()> {
    if bytes as u64 > max_megabytes * MEGABYTE {
        return Err(Error::other(format!(
            "it is larger than {max_megabytes} MB"
        )));
    }

    Ok(())
}

pub fn read_text(path: &Path, max_megabytes: u64) -> Result<String> {
    String::from_utf8(read(path, max_megabytes)?)
        .map_err(|_| Error::new(ErrorKind::InvalidData, "it is not UTF-8 text"))
}
