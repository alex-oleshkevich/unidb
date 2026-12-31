use std::fs::{self, File};
use std::io::{Error, ErrorKind, Read as _, Result};
use std::path::Path;

const MEGABYTE: u64 = 1024 * 1024;

// A file named or sent by someone else: a pipe would hang the reader, a device would never end
pub fn read(path: &Path, max_megabytes: u64) -> Result<Vec<u8>> {
    if !fs::metadata(path)?.is_file() {
        return Err(Error::other("it is not a file"));
    }

    let max_bytes = max_megabytes * MEGABYTE;
    let mut bytes = Vec::new();
    File::open(path)?
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)?;
    check_size(bytes.len(), max_megabytes)?;

    Ok(bytes)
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
