mod common;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use calamine::{Data, Reader as _, Xlsx, open_workbook};
use common::{all, open, server};
use tokio::runtime::Handle;
use unidb::browse::{Page, PageSql};
use unidb::catalog::{Catalog, Fill};
use unidb::db::{Access, Cell, Column, Engine, Row, Session, Target};
use unidb::export::{Export, Format, Options, Progress, Source};
use unidb::split::statements;

const ENDLESS: &str = "with recursive n(id) as (select 1 union all select id + 1 from n) \
                       select id from n";

fn text(text: &str) -> Cell {
    Cell::Text(text.to_string())
}

fn number(text: &str) -> Cell {
    Cell::Number(text.to_string())
}

fn columns(names: &[&str]) -> Vec<Column> {
    names
        .iter()
        .map(|name| Column {
            name: name.to_string(),
            type_name: if *name == "id" { "int" } else { "text" }.to_string(),
        })
        .collect()
}

fn export(options: Options, names: &[&str], rows: Vec<Row>) -> Export {
    Export {
        options,
        engine: Engine::Sqlite,
        table: "notes".to_string(),
        columns: columns(names),
        order: (0..names.len()).collect(),
        source: Source::Rows(rows.into_iter().map(Arc::new).collect()),
    }
}

// What the hard values of a table look like
fn notes() -> Vec<Row> {
    vec![
        vec![number("1"), text("a, \"b\"\nc|d*e"), Cell::Null],
        vec![number("2"), text("=1+1"), text("")],
        vec![number("12345678901234567890"), text("007"), text("жёлтый")],
    ]
}

async fn written(export: Export) -> String {
    let runtime = Handle::current();
    tokio::task::spawn_blocking(move || export.to_text(&Progress::default(), &runtime))
        .await
        .unwrap()
        .unwrap()
}

async fn saved(export: Export, path: &Path) -> anyhow::Result<()> {
    let runtime = Handle::current();
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || export.to_file(&path, &Progress::default(), &runtime))
        .await
        .unwrap()
}

// A CSV reader gets the same rows, and a NULL differs from an empty text.
// GIVEN notes with a comma, quotes, a line break, a NULL and an empty text
// WHEN they are exported to CSV with NULL as "NULL", and with nothing for a NULL and no header
// THEN a reader finds the names and every value in the first
// AND the second has no names, and writes the empty text in quotes and the NULL without
#[tokio::test(flavor = "multi_thread")]
async fn csv_reads_back() {
    let options = Options {
        null_text: "NULL".to_string(),
        ..Options::new(Format::Csv)
    };
    let csv = written(export(options, &["id", "note", "more"], notes())).await;

    let mut reader = csv::Reader::from_reader(csv.as_bytes());
    assert_eq!(reader.headers().unwrap(), vec!["id", "note", "more"]);
    let rows: Vec<_> = reader.records().map(Result::unwrap).collect();
    assert_eq!(rows[0], vec!["1", "a, \"b\"\nc|d*e", "NULL"]);
    assert_eq!(rows[1], vec!["2", "=1+1", ""]);
    assert_eq!(rows[2], vec!["12345678901234567890", "007", "жёлтый"]);

    let options = Options {
        has_header: false,
        ..Options::new(Format::Csv)
    };
    let bare = written(export(options, &["id", "note", "more"], notes())).await;
    assert!(
        bare.starts_with("1,\"a, \"\"b\"\"\nc|d*e\",\n2,=1+1,\"\"\n"),
        "{bare}"
    );
}

// The values that say the least are still rows, in every format.
// GIVEN a row of an ordinary text, and under it a NULL, a text without letters or an empty value
// WHEN the two are exported to each format
// THEN a reader of that format finds two rows
#[tokio::test(flavor = "multi_thread")]
async fn no_format_loses_a_row() {
    let empty = Cell::Bytes {
        head: Vec::new(),
        len: 0,
        is_text: false,
    };
    let quiet = [
        Cell::Null,
        text(""),
        text(" "),
        text("\n"),
        number("0"),
        empty,
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("quiet.xlsx");

    for cell in quiet {
        let of = |format| {
            let rows = vec![vec![text("x")], vec![cell.clone()]];
            export(Options::new(format), &["note"], rows)
        };

        let csv = written(of(Format::Csv)).await;
        let reader = csv::Reader::from_reader(csv.as_bytes());
        assert_eq!(reader.into_records().count(), 2, "CSV {cell:?}");
        let json = written(of(Format::Json)).await;
        let objects: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(objects.len(), 2, "JSON {cell:?}");
        let lines = written(of(Format::JsonLines)).await;
        assert_eq!(lines.lines().count(), 2, "JSON Lines {cell:?}");
        let sql = written(of(Format::Sql)).await;
        assert_eq!(statements(&sql, Engine::Sqlite).len(), 2, "SQL {cell:?}");
        let markdown = written(of(Format::Markdown)).await;
        assert_eq!(markdown.lines().count(), 4, "Markdown {cell:?}");
        saved(of(Format::Xlsx), &path).await.unwrap();
        let mut book: Xlsx<_> = open_workbook(&path).unwrap();
        let mut sheet = book.worksheet_cells_reader("Sheet1").unwrap();
        let mut last = None;
        while let Some(cell) = sheet.next_cell().unwrap() {
            last = Some(cell.get_position());
        }
        assert_eq!(last, Some((2, 0)), "XLSX {cell:?}");
    }
}

// A value that reads like the NULL text is told from it, and a row of one NULL is not lost.
// GIVEN one column with the text "NULL", a NULL and another text, and one with 0 and a NULL
// WHEN they are exported to CSV with NULL as "NULL" and as "0", and with nothing for a NULL
// THEN only the value that reads like a NULL is in quotes
// AND a reader finds three rows in the last
#[tokio::test(flavor = "multi_thread")]
async fn csv_keeps_a_null_apart() {
    let rows = || vec![vec![text("NULL")], vec![Cell::Null], vec![text("x")]];
    let options = Options {
        null_text: "NULL".to_string(),
        ..Options::new(Format::Csv)
    };

    let csv = written(export(options, &["note"], rows())).await;
    assert_eq!(csv, "note\n\"NULL\"\nNULL\nx\n");

    let options = Options {
        null_text: "0".to_string(),
        ..Options::new(Format::Csv)
    };
    let zeros = vec![vec![number("0")], vec![Cell::Null]];
    let csv = written(export(options, &["id"], zeros)).await;
    assert_eq!(csv, "id\n\"0\"\n0\n");

    let csv = written(export(Options::new(Format::Csv), &["note"], rows())).await;
    let reader = csv::Reader::from_reader(csv.as_bytes());
    assert_eq!(reader.into_records().count(), 3);
}

// JSON readers get every value, and a number too long for them stays exact.
// GIVEN the notes, two columns of one name, and numbers a double changes and does not
// WHEN they are exported to JSON and to JSON Lines
// THEN both hold the same objects, the second name is "note (2)"
// AND a number that would be rounded is a text
#[tokio::test(flavor = "multi_thread")]
async fn json_reads_back() {
    let mut rows = notes();
    rows.push(vec![
        number("0.12345678901234567890"),
        text("t"),
        number("9.50"),
    ]);

    let json = written(export(
        Options::new(Format::Json),
        &["id", "note", "note"],
        rows.clone(),
    ))
    .await;
    let lines = written(export(
        Options::new(Format::JsonLines),
        &["id", "note", "note"],
        rows,
    ))
    .await;

    let objects: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    let by_line: Vec<serde_json::Value> = lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(objects, by_line);
    assert_eq!(objects[0]["id"], 1);
    assert_eq!(objects[0]["note"], "a, \"b\"\nc|d*e");
    assert!(objects[0]["note (2)"].is_null());
    assert_eq!(objects[1]["note (2)"], "");
    assert_eq!(objects[2]["id"], 12_345_678_901_234_567_890_u64);
    assert_eq!(objects[3]["id"], "0.12345678901234567890");
    assert_eq!(objects[3]["note (2)"], 9.5);
}

// No rows are still a valid JSON file.
// GIVEN a table without rows
// WHEN it is exported to JSON
// THEN a reader finds an empty list
#[tokio::test(flavor = "multi_thread")]
async fn no_rows_are_an_empty_list() {
    let json = written(export(Options::new(Format::Json), &["id"], Vec::new())).await;

    assert_eq!(
        serde_json::from_str::<Vec<i32>>(&json).unwrap(),
        Vec::<i32>::new()
    );
}

// A sheet shows 15 digits, so a longer whole part would change on the screen.
// GIVEN the numbers 1000000000000001.0 and 0.3333333333333333
// WHEN they are saved as XLSX
// THEN the first is a text and the second stays a number
#[tokio::test(flavor = "multi_thread")]
async fn xlsx_keeps_every_digit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("numbers.xlsx");
    let row = vec![number("1000000000000001.0"), number("0.3333333333333333")];

    saved(
        export(Options::new(Format::Xlsx), &["a", "b"], vec![row]),
        &path,
    )
    .await
    .unwrap();

    let mut book: Xlsx<_> = open_workbook(&path).unwrap();
    let sheet = book.worksheet_range("Sheet1").unwrap();
    assert_eq!(
        sheet.get_value((1, 0)),
        Some(&Data::String("1000000000000001.0".into()))
    );
    assert_eq!(
        sheet.get_value((1, 1)),
        Some(&Data::Float(0.3333333333333333))
    );
}

// A sheet program shows the same rows, and no text becomes a formula.
// GIVEN the notes, one of them "=1+1", another "007", and a number of 20 digits
// WHEN they are exported to XLSX with a header and without
// THEN the cells are texts, but for the short numbers
// AND the sheet has no formula
// AND the names are only in the first
#[tokio::test(flavor = "multi_thread")]
async fn xlsx_reads_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.xlsx");
    let bare_path = dir.path().join("bare.xlsx");
    let bare = Options {
        has_header: false,
        ..Options::new(Format::Xlsx)
    };

    saved(
        export(Options::new(Format::Xlsx), &["id", "note", "more"], notes()),
        &path,
    )
    .await
    .unwrap();
    saved(export(bare, &["id", "note", "more"], notes()), &bare_path)
        .await
        .unwrap();

    let mut book: Xlsx<_> = open_workbook(&path).unwrap();
    let sheet = book.worksheet_range("Sheet1").unwrap();
    let cell = |row, column| sheet.get_value((row, column)).cloned().unwrap_or_default();
    let string = |text: &str| Data::String(text.to_string());
    assert_eq!(cell(0, 1), string("note"));
    assert_eq!(cell(1, 0), Data::Float(1.));
    assert_eq!(cell(1, 1), string("a, \"b\"\nc|d*e"));
    assert_eq!(cell(1, 2), Data::Empty);
    assert_eq!(cell(2, 1), string("=1+1"));
    assert_eq!(cell(3, 0), string("12345678901234567890"));
    assert_eq!(cell(3, 1), string("007"));
    assert_eq!(cell(3, 2), string("жёлтый"));
    let formulas = book.worksheet_formula("Sheet1").unwrap();
    assert!(
        formulas
            .used_cells()
            .all(|(_, _, formula)| formula.is_empty())
    );

    let mut book: Xlsx<_> = open_workbook(&bare_path).unwrap();
    let sheet = book.worksheet_range("Sheet1").unwrap();
    assert_eq!(sheet.get_value((0, 1)), Some(&string("a, \"b\"\nc|d*e")));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

// Markdown keeps a row on one line, whatever the text holds.
// GIVEN the notes
// WHEN they are exported to Markdown
// THEN a bar, a star and a line break do not end the cell, and a NULL differs from an empty text
#[tokio::test(flavor = "multi_thread")]
async fn markdown_is_a_table() {
    let markdown = written(export(
        Options::new(Format::Markdown),
        &["id", "note", "more"],
        notes(),
    ))
    .await;

    assert_eq!(
        markdown,
        "| id | note | more |\n\
         | ---: | --- | --- |\n\
         | 1 | a, \"b\"<br>c\\|d\\*e | *NULL* |\n\
         | 2 | =1+1 |  |\n\
         | 12345678901234567890 | 007 | жёлтый |\n"
    );
}

// Tabs paste into a sheet cell by cell.
// GIVEN two rows, one text with a tab in it
// WHEN they are copied without a header, the second column first
// THEN the text with the tab is in quotes
#[tokio::test(flavor = "multi_thread")]
async fn tabs_follow_the_order_of_the_screen() {
    let options = Options {
        has_header: false,
        ..Options::new(Format::Tabs)
    };
    let rows = vec![vec![number("1"), text("a\tb")], vec![Cell::Null, text("c")]];
    let mut export = export(options, &["id", "note"], rows);
    export.order = vec![1, 0];

    assert_eq!(written(export).await, "\"a\tb\"\t1\nc\t\n");
}

// Half a value never passes for the whole one.
// GIVEN a second row whose note was cut, and a file already at the chosen path
// WHEN the rows are exported to that path
// THEN the error names the row and the column
// AND the file is as it was, with nothing beside it
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_value_fails_the_export() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.csv");
    fs::write(&path, "before").unwrap();
    let cut = Cell::CutText {
        head: "x".to_string(),
        len: 9,
    };
    let rows = vec![vec![text("a")], vec![cut]];

    let error = saved(export(Options::new(Format::Csv), &["note"], rows), &path)
        .await
        .unwrap_err()
        .to_string();

    assert!(error.contains("Row 2, column note"), "{error}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "before");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

async fn sqlite(dir: &Path, script: &str) -> Session {
    let path = dir.join("shop.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(script)
        .unwrap();

    Session::open(Target::Sqlite(path), None, Access::ReadOnly)
        .await
        .unwrap()
}

fn of_table(
    format: Format,
    engine: Engine,
    columns: Vec<Column>,
    session: Session,
    sql: &str,
) -> Export {
    Export {
        options: Options::new(format),
        engine,
        table: "copy".to_string(),
        order: (0..columns.len()).collect(),
        columns,
        source: Source::Table {
            session,
            sql: sql.to_string(),
        },
    }
}

// Every row of the filter is exported, not only those of the page.
// GIVEN 1,200 orders, of which 1,100 match the filter, and a page of 500
// WHEN the filtered rows are exported by the page's filter and order
// THEN the file holds the 1,100 rows in that order
#[tokio::test(flavor = "multi_thread")]
async fn exports_every_matching_row() {
    let dir = tempfile::tempdir().unwrap();
    let script = "create table orders (id integer primary key, total int);
                  with recursive n(id) as (select 1 union all select id + 1 from n where id < 1200)
                  insert into orders select id, id * 2 from n;";
    let session = sqlite(dir.path(), script).await;
    let catalog = Catalog::load(&session, Engine::Sqlite).await.unwrap();
    let table = catalog.table(Engine::Sqlite, "main", "orders").unwrap();
    let page = Page {
        filter: "id > 100".to_string(),
        order: "total desc".to_string(),
        number: 1,
        ..Page::default()
    };
    let sql = PageSql::all(table, Engine::Sqlite, &page).unwrap().text;

    let csv = written(of_table(
        Format::Csv,
        Engine::Sqlite,
        columns(&["id", "total"]),
        session,
        &sql,
    ))
    .await;

    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines.len(), 1_101);
    assert_eq!((lines[1], lines[1_100]), ("1200,2400", "101,202"));
}

// Columns that changed under an open table do not end up under wrong names.
// GIVEN a table with the columns id and total, shown before "total" was renamed
// WHEN it is exported
// THEN the export fails and tells to reload
#[tokio::test(flavor = "multi_thread")]
async fn changed_columns_fail_the_export() {
    let dir = tempfile::tempdir().unwrap();
    let session = sqlite(
        dir.path(),
        "create table orders (id int, sum int); insert into orders values (1, 2)",
    )
    .await;
    let path = dir.path().join("orders.csv");

    let export = of_table(
        Format::Csv,
        Engine::Sqlite,
        columns(&["id", "total"]),
        session,
        "select * from orders",
    );
    let error = saved(export, &path).await.unwrap_err().to_string();

    assert!(error.contains("Reload"), "{error}");
    assert!(!path.exists());
}

// A stopped export leaves nothing behind, in every format.
// GIVEN a query that never ends, exported to a new path
// WHEN the export is stopped after its first rows
// THEN the folder was empty while it ran, so a killed program leaves nothing there
// AND the export ends soon
// AND the folder is empty
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_export_leaves_no_file() {
    for format in Format::FILES {
        let dir = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let session = sqlite(dir.path(), "create table t (a)").await;
        let export = of_table(format, Engine::Sqlite, columns(&["id"]), session, ENDLESS);
        let path = out.path().join("rows");
        let progress = Arc::new(Progress::default());
        let runtime = Handle::current();
        let work = tokio::task::spawn_blocking({
            let progress = progress.clone();
            move || export.to_file(&path, &progress, &runtime)
        });
        let started = Instant::now();
        while progress.rows() == 0 {
            assert!(started.elapsed() < Duration::from_secs(20), "{format:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let while_running = fs::read_dir(out.path()).unwrap().count();
        // Stopped before any assert: a panic would wait for the endless export
        progress.stop();
        let stopped = Instant::now();
        assert!(work.await.unwrap().is_err(), "{format:?}");

        assert!(stopped.elapsed() < Duration::from_secs(5), "{format:?}");
        // A named temporary file is macOS, and a Linux file system without anonymous ones
        if cfg!(target_os = "linux") {
            assert_eq!(while_running, 0, "{format:?}");
        }
        assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0, "{format:?}");
    }
}

// Runs the exported inserts against the same engine and compares the two tables
async fn round_trip(engine: Engine, address: &str, create: &str, insert: &str) {
    let writer = open(address, Access::Write).await;
    let of_copy = create.replace("source", "copy");
    let before = [
        "drop table if exists source",
        "drop table if exists copy",
        create,
        &of_copy,
    ];
    for sql in before.into_iter().chain(insert.split(";\n")) {
        let seen = all(&writer, sql).await;
        assert!(seen.is_complete(), "{sql}: {:?}", seen.end);
    }
    let before = all(&writer, "select * from source order by id").await;
    let mode = (engine == Engine::MySql).then_some("select @@sql_mode");
    let mode_before = match mode {
        Some(sql) => Some(all(&writer, sql).await.rows),
        None => None,
    };
    let reader = open(address, Access::ReadOnly).await;

    let export = of_table(
        Format::Sql,
        engine,
        before.columns.clone(),
        reader,
        "select * from source order by id",
    );
    let script = written(export).await;
    // The program that reads the file would drop the one and end at the other
    assert!(!script.contains(['\r', '\0']), "{script:?}");
    // As a load that stopped halfway leaves the session
    if mode.is_some() {
        let first = statements(&script, engine).into_iter().next().unwrap();
        assert!(all(&writer, &script[first]).await.is_complete());
    }
    for place in statements(&script, engine) {
        let sql = &script[place];
        let seen = all(&writer, sql).await;
        assert!(seen.is_complete(), "{sql}: {:?}", seen.end);
    }

    if let Some(sql) = mode {
        assert_eq!(Some(all(&writer, sql).await.rows), mode_before);
    }
    let after = all(&writer, "select * from copy order by id").await;
    assert!(!before.rows.is_empty());
    assert_eq!(after.rows, before.rows);
}

// The SQL of a table puts the same rows back.
// GIVEN a table of numbers, texts with quotes, backslashes and carriage returns, bytes, dates and
// NULLs, and on MySQL a counted id of 0
// WHEN it is exported as SQL and the SQL runs on an empty copy of the table
// THEN both tables hold the same rows
// AND the SQL has no character that the server's own program changes when it reads a file
#[tokio::test(flavor = "multi_thread")]
async fn sql_puts_the_rows_back_in_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.db");
    fs::write(&path, "").unwrap();

    round_trip(
        Engine::Sqlite,
        &format!("sqlite://{}", path.display()),
        "create table source (id integer, total real, note text, scan blob)",
        r#"insert into source values (1, 0.1, 'it''s a \r and a "quote"' || char(13, 10), x'00ff'), (2, null, '', null),
           (3, null, '\0''' || char(0) || '0\00' || char(13, 0) || 'r\', null)"#,
    )
    .await;
}

// As above, on a PostgreSQL server
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn sql_puts_the_rows_back_in_postgres() {
    round_trip(
        Engine::Postgres,
        &server("UNIDB_TEST_POSTGRES"),
        "create table source (id int, total numeric(9, 2), ratio float8, note text, scan bytea, \
         at timestamptz, is_paid bool, tags text[], body jsonb)",
        r#"insert into source values
           (1, 9.50, 'NaN', E'it''s a \\ and\r\na line', '\x00ff', now(), true, '{a,"b c"}', '{"a": 1}'),
           (2, null, 0.1, '', null, null, false, null, null)"#,
    )
    .await;
}

// As above, on a MySQL server.
// GIVEN also FLOAT columns with and without fixed decimals, and a DOUBLE of a hundred digits
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn sql_puts_the_rows_back_in_mysql() {
    round_trip(
        Engine::MySql,
        &server("UNIDB_TEST_MYSQL"),
        "create table source (id int auto_increment primary key, total decimal(9, 2), ratio double, note text, scan blob, \
         at datetime, body json)",
        r#"insert into source values
           (1, 9.50, 0.1, 'it''s a \\ and\r\na line', x'00ff', '2026-12-31 10:00:00', '{"a": 1}'),
           (2, null, null, '', null, null, null), (3, null, null, 'a\0b\\0', null, null, null);
update source set id = 0 where id = 2"#,
    )
    .await;

    // The server finds every FLOAT and DOUBLE of the one table in the other
    let address = server("UNIDB_TEST_MYSQL");
    let create = "create table source (id int primary key, f float, fixed float(10, 2), d double, long_d double(255, 0))";
    round_trip(
        Engine::MySql,
        &address,
        create,
        "insert into source values (1, 16777216, 1234567.89, 0, '1e100'), (2, 0.1, 0.1, 1e-16, 1),
         (3, 7.038530691851209e-26, 16777217, 1e300, -1), (4, 1.401298464324817e-45, 0, 5e-324, 0),
         (5, 3.4028234663852886e38, -0.01, 0.30000000000000004, 0), (6, null, null, null, null)",
    )
    .await;

    let session = open(&address, Access::ReadOnly).await;
    let same = "select count(*) from source s join copy c on s.id = c.id and s.f <=> c.f \
                and s.fixed <=> c.fixed and s.d <=> c.d and s.long_d <=> c.long_d";
    assert_eq!(all(&session, same).await.texts(), [["6"]]);
}

// Every format has the stored FLOAT of MySQL.
// GIVEN 16777216 in a FLOAT column, which the server prints as 16777200
// WHEN the table is exported to a text format
// THEN the text has 16777216
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn every_format_has_the_stored_float() {
    let address = server("UNIDB_TEST_MYSQL");
    let writer = open(&address, Access::Write).await;
    all(&writer, "drop table if exists whole_float").await;
    all(&writer, "create table whole_float (f float)").await;
    all(&writer, "insert into whole_float values (16777216)").await;

    for format in Format::FILES.into_iter().chain([Format::Tabs]) {
        // A sheet is packed
        if format == Format::Xlsx {
            continue;
        }
        let sql = "select * from whole_float";
        let reader = open(&address, Access::ReadOnly).await;
        let export = of_table(format, Engine::MySql, columns(&["f"]), reader, sql);
        let text = written(export).await;
        assert!(text.contains("16777216"), "{format:?}: {text}");
    }
}

// SQL that names a column the server computes is refused when it is run again.
// GIVEN a table with a plain column and one computed from it, on each server
// AND on PostgreSQL an identity column, on MySQL a counted one that anyone may fill
// WHEN the catalog is read
// THEN it tells them apart
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn knows_who_fills_a_column() {
    let addresses = [
        ("UNIDB_TEST_POSTGRES", Engine::Postgres),
        ("UNIDB_TEST_MYSQL", Engine::MySql),
    ];
    for (variable, engine) in addresses {
        let session = open(&server(variable), Access::Write).await;
        let id = match engine {
            Engine::Postgres => "id int generated always as identity",
            Engine::MySql | Engine::Sqlite => "id int auto_increment primary key",
        };
        all(&session, "drop table if exists filled").await;
        let created = all(
            &session,
            &format!(
                "create table filled ({id}, a int, b int generated always as (a * 2) stored, \
                 c timestamp default current_timestamp)"
            ),
        )
        .await;
        assert!(created.is_complete(), "{:?}", created.end);

        let catalog = Catalog::load(&session, engine).await.unwrap();
        all(&session, "drop table filled").await;

        let table = catalog.tables.iter().find(|table| table.name == "filled");
        let fills: Vec<Fill> = table.unwrap().columns.iter().map(|c| c.fill).collect();
        let first = if engine == Engine::Postgres {
            Fill::Identity
        } else {
            Fill::Anyone
        };
        assert_eq!(fills, [first, Fill::Anyone, Fill::Computed, Fill::Anyone]);
    }
}

// One long row does not multiply in memory while it is written, and a copied line has no end.
// GIVEN a row of a number and a text of control characters
// WHEN it is copied as JSON Lines, and as SQL for a table with an identity column
// THEN the JSON is one object without a line break behind it
// AND the SQL insists on the number
#[tokio::test(flavor = "multi_thread")]
async fn one_row_is_one_object() {
    let rows = vec![vec![number("1"), text("\u{1}\n")]];
    let json = written(export(
        Options::new(Format::JsonLines),
        &["id", "note"],
        rows,
    ))
    .await;
    assert_eq!(json, "{\"id\":1,\"note\":\"\\u0001\\n\"}");

    let options = Options {
        overrides_identity: true,
        ..Options::new(Format::Sql)
    };
    let sql = written(export(options, &["id"], vec![vec![number("1")]])).await;
    assert_eq!(
        sql,
        "insert into notes (id) overriding system value values (1);\n"
    );
}

// An id of 0 stays 0 in whatever MySQL table takes the SQL of a query result.
// GIVEN MySQL results, which do not say what counts their rows
// WHEN they are written as SQL
// THEN from the first row with a 0, as a number or a text, the inserts keep it, and the session
// gets its mode back behind them
// AND a result without a 0 is only its inserts
#[tokio::test(flavor = "multi_thread")]
async fn mysql_sql_of_a_result_keeps_a_zero() {
    let mysql = |rows| {
        let mut export = export(Options::new(Format::Sql), &["id"], rows);
        export.engine = Engine::MySql;
        written(export)
    };

    for zero in [number("0"), text("0")] {
        let shown = if matches!(zero, Cell::Text(_)) {
            "'0'"
        } else {
            "0"
        };
        let sql = mysql(vec![vec![number("1")], vec![zero], vec![number("2")]]).await;
        assert_eq!(
            sql,
            format!(
                "insert into notes (id) values (1);\n\
                 set @unidb_sql_mode = coalesce(@unidb_sql_mode, @@sql_mode), \
                 sql_mode = concat_ws(',', nullif(@@sql_mode, ''), 'NO_AUTO_VALUE_ON_ZERO');\n\
                 insert into notes (id) values ({shown});\n\
                 insert into notes (id) values (2);\n\
                 set sql_mode = @unidb_sql_mode, @unidb_sql_mode = null;\n"
            )
        );
    }

    let sql = mysql(vec![vec![number("10")]]).await;
    assert_eq!(sql, "insert into notes (id) values (10);\n");
}

// Spaces at the ends of a value and the kind of a line break stay in a Markdown export.
// GIVEN names and values with spaces and a tab at their ends, and with LF, CRLF and CR inside
// WHEN they are exported to Markdown
// THEN the spaces and tabs at the ends are written as character references
// AND the three line breaks are written each in its own way
#[tokio::test(flavor = "multi_thread")]
async fn markdown_keeps_edge_spaces_and_line_breaks() {
    let rows = vec![
        vec![text("  a b "), text("\ta\t")],
        vec![text("a\nb\r\nc\rd"), text("  ")],
    ];

    let markdown = written(export(
        Options::new(Format::Markdown),
        &[" one ", "two"],
        rows,
    ))
    .await;

    assert_eq!(
        markdown,
        "| &#32;one&#32; | two |\n\
         | --- | --- |\n\
         | &#32;&#32;a b&#32; | &#9;a&#9; |\n\
         | a<br>b&#13;<br>c&#13;d | &#32;&#32; |\n"
    );
}

// A NULL can never read as the value that is written the same.
// GIVEN a NULL text with a comma, a quote or a line break
// WHEN rows are exported to CSV with it
// THEN the export is refused with an error that names the NULL text
// AND the same text does no harm in a format that does not write it
#[tokio::test(flavor = "multi_thread")]
async fn csv_refuses_a_null_text_it_would_have_to_quote() {
    for null_text in ["n,a", "say \"none\"", "no\nne", "no\rne"] {
        let of = |format| {
            let options = Options {
                null_text: null_text.to_string(),
                ..Options::new(format)
            };
            export(options, &["note"], vec![vec![Cell::Null]])
        };
        let runtime = Handle::current();
        let csv = of(Format::Csv);

        let refused =
            tokio::task::spawn_blocking(move || csv.to_text(&Progress::default(), &runtime))
                .await
                .unwrap();

        let error = refused.unwrap_err().to_string();
        assert!(error.contains("NULL text"), "{null_text:?}: {error}");
        assert_eq!(written(of(Format::Json)).await, "[\n{\"note\":null}\n]\n");
    }
}

// The type and the bytes of every note, as the database keeps them
fn stored(conn: &rusqlite::Connection) -> Vec<(String, String)> {
    conn.prepare("select typeof(body), hex(cast(body as blob)) from notes order by rowid")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn encoded(encoding: &str) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "pragma encoding = '{encoding}'; create table notes (body)"
    ))
    .unwrap();

    conn
}

// A text that is not UTF-8 is still a text after an SQL export and load.
// GIVEN SQLite files in UTF-8 and in both kinds of UTF-16, each with texts that are not UTF-8
// AND one of them with a zero byte, beside a blob of the same bytes
// WHEN their rows are exported to SQL and the file is loaded into an empty database
// THEN one in the same encoding keeps every byte and every type
// AND one in UTF-8 keeps every type, and the bytes as they were read
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_text_stays_a_text_in_sql() {
    // Latin-1, a zero byte, what SQL and a program that reads a file change, half a surrogate pair
    let bytes: &[&str] = &["636166E9", "FF00FE", "27FF0D0A5C", "EDA080"];
    // Halves of a surrogate pair: alone, behind a letter and behind a zero
    let cases: [(&str, &[&str]); 3] = [
        ("UTF-8", bytes),
        ("UTF-16le", &["00D8", "610000D8", "00DC", "000000D8"]),
        ("UTF-16be", &["D800", "0061D800", "DC00", "0000D800"]),
    ];

    for (encoding, texts) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("made.db");
        let made = rusqlite::Connection::open(&path).unwrap();
        made.execute_batch(&format!(
            "pragma encoding = '{encoding}'; create table notes (body)"
        ))
        .unwrap();
        for text in texts {
            let insert = format!("insert into notes values (cast(x'{text}' as text))");
            made.execute(&insert, []).unwrap();
        }
        made.execute(&format!("insert into notes values (x'{}')", texts[0]), [])
            .unwrap();

        let session = Session::open(Target::Sqlite(path), None, Access::ReadOnly)
            .await
            .unwrap();
        let seen = all(&session, "select body from notes order by rowid").await;
        let sql = written(export(Options::new(Format::Sql), &["body"], seen.rows)).await;

        let same = encoded(encoding);
        same.execute_batch(&sql).unwrap();
        assert_eq!(stored(&same), stored(&made), "{encoding}: {sql}");

        let read: Vec<(String, String)> = made
            .prepare("select typeof(body), body from notes order by rowid")
            .unwrap()
            .query_map([], |row| {
                let value = row.get_ref(1)?.as_bytes()?;
                let hex = value.iter().map(|byte| format!("{byte:02X}")).collect();
                Ok((row.get(0)?, hex))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let utf8 = encoded("UTF-8");
        utf8.execute_batch(&sql).unwrap();
        // A blob is the bytes of the file, in whatever encoding
        let blob = read.len() - 1;
        assert_eq!(stored(&utf8)[..blob], read[..blob], "{encoding}: {sql}");
        assert_eq!(stored(&utf8)[blob].0, "blob", "{encoding}: {sql}");
    }
}
