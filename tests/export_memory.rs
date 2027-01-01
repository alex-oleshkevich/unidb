// The peak of the memory is read from /proc

use std::fs::{self, File};
use std::io::{BufRead as _, BufReader};

use tokio::runtime::Handle;
use unidb::db::{Access, Column, Engine, Session, Target};
use unidb::export::{Export, Format, Options, Progress, Source};

const ROWS: usize = 1_000_000;
const MAX_MEGABYTES: usize = 300;

// A big table does not have to fit into memory.
// GIVEN 1,000,000 rows of a number and two texts
// WHEN they are exported to CSV and to XLSX at the same time
// THEN the CSV holds every row
// AND the program never took 300 MB
#[tokio::test(flavor = "multi_thread")]
async fn a_million_rows_stay_out_of_memory() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("shop.db");
    fs::write(&database, "").unwrap();
    let save = async |format: Format| {
        let session = Session::open(Target::Sqlite(database.clone()), None, Access::ReadOnly)
            .await
            .unwrap();
        let export = Export {
            options: Options::new(format),
            engine: Engine::Sqlite,
            table: "orders".to_string(),
            columns: ["id", "note", "city"]
                .map(|name| Column {
                    name: name.to_string(),
                    type_name: String::new(),
                })
                .to_vec(),
            order: vec![0, 1, 2],
            source: Source::Table {
                session,
                sql: format!(
                    "with recursive n(id) as (select 1 union all select id + 1 from n where id < {ROWS})
                     select id, printf('a note of some length, number %d', id) as note, 'Minsk' as city from n"
                ),
            },
        };
        let path = dir.path().join(format.extension());
        let runtime = Handle::current();
        tokio::task::spawn_blocking(move || export.to_file(&path, &Progress::default(), &runtime))
            .await
            .unwrap()
            .unwrap();
    };

    tokio::join!(save(Format::Csv), save(Format::Xlsx));

    let file = BufReader::new(File::open(dir.path().join("csv")).unwrap());
    assert_eq!(file.lines().count(), ROWS + 1);
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let peak = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|peak| peak.trim().strip_suffix(" kB"))
        .and_then(|peak| peak.parse::<usize>().ok())
        .unwrap()
        / 1024;
    println!("{peak} MB");
    assert!(peak < MAX_MEGABYTES, "{peak} MB");
}
