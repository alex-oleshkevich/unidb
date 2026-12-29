use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use unidb::app::{Opened, run};

/// Desktop client for PostgreSQL, MySQL and SQLite
#[derive(Parser)]
struct Args {
    /// Project folder
    #[arg(conflicts_with = "db")]
    project: Option<PathBuf>,
    /// Open one database: an address or an SQLite file
    #[arg(long, value_name = "ADDRESS")]
    db: Option<String>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let opened = match (args.db, args.project) {
        (Some(address), _) => Opened::quick(&address)?,
        (None, Some(folder)) => Opened::project(folder.canonicalize()?)?,
        (None, None) => Opened::last()?,
    };

    run(opened)
}
