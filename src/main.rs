use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;
use unidb::app::{Opened, run};
use unidb::ssh;

/// Desktop client for PostgreSQL, MySQL and SQLite
#[derive(Parser)]
struct Args {
    /// Project folder
    #[arg(conflicts_with = "db")]
    project: Option<PathBuf>,
    /// Open one database: an address or an SQLite file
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
        (Some(address), _) => Opened::quick(&address, args.ssh.as_deref())?,
        (None, Some(folder)) => Opened::project(folder.canonicalize()?)?,
        (None, None) => Opened::last()?,
    };

    run(opened)?;

    Ok(ExitCode::SUCCESS)
}
