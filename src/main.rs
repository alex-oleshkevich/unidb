use std::convert::Infallible;
use std::io::{BufRead as _, Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, ensure};
use clap::Parser;
use unidb::app::{Opened, run};
use unidb::ssh;

const FROM_STDIN: &str = "-";
// The smallest pipe of Linux and macOS holds it, so writing never waits for a reader
const MAX_ADDRESS_BYTES: usize = 4096;

/// Desktop client for PostgreSQL, MySQL and SQLite
#[derive(Parser)]
struct Args {
    /// Project folder
    #[arg(conflicts_with = "db")]
    project: Option<PathBuf>,
    /// Open one database: an address, an SQLite file, or - to read it from stdin
    #[arg(long, value_name = "ADDRESS")]
    db: Option<String>,
    /// SSH host to reach the database through
    #[arg(long, value_name = "HOST", requires = "db")]
    ssh: Option<String>,
}

fn main() -> Result<ExitCode> {
    if let Some(socket) = std::env::var_os(ssh::SOCKET) {
        return Ok(ssh::ask_program(Path::new(&socket)));
    }

    let args = Args::parse();
    let opened = match (args.db, args.project) {
        (Some(address), _) if address != FROM_STDIN => {
            match restart_without(&address, args.ssh.as_deref())? {}
        }
        (Some(_), _) => Opened::quick(&address_from_stdin()?, args.ssh.as_deref())?,
        (None, Some(folder)) => Opened::project(folder.canonicalize()?)?,
        (None, None) => Opened::last()?,
    };

    run(opened)?;

    Ok(ExitCode::SUCCESS)
}

// dbus-daemon, crash reports and `ps` read the arguments of a running program, and an address can
// hold a password: the program starts again in its own place and reads the address from a pipe
fn restart_without(address: &str, ssh: Option<&str>) -> Result<Infallible> {
    ensure!(
        address.len() <= MAX_ADDRESS_BYTES && !address.contains('\n'),
        "the address is too long or has a line break"
    );

    let (read, mut write) = std::io::pipe()?;
    write.write_all(address.as_bytes())?;
    drop(write);

    let mut program = Command::new(std::env::current_exe()?);
    program.args(["--db", FROM_STDIN]).stdin(read);
    if let Some(host) = ssh {
        program.arg(format!("--ssh={host}"));
    }

    Err(program.exec()).context("cannot start again without the address")
}

fn address_from_stdin() -> Result<String> {
    let mut address = String::new();
    std::io::stdin()
        .lock()
        .take(MAX_ADDRESS_BYTES as u64 + 1)
        .read_line(&mut address)
        .context("cannot read the address")?;
    let address = address.trim_end_matches(['\r', '\n']);
    ensure!(
        address.len() <= MAX_ADDRESS_BYTES,
        "the address is too long"
    );

    Ok(address.to_string())
}
