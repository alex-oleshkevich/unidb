mod common;

use common::{all, finish, only_kept_rows_take_room, to_limit};
use tempfile::TempDir;
use unidb::catalog::Catalog;
use unidb::completion::table_fix;
use unidb::db::{Access, Cell, End, Engine, Limits, LongValues, MAX_VALUE_BYTES, Session, Target};

async fn shop(access: Access) -> (TempDir, Session) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "create table orders (id integer primary key, total numeric, note text, scan blob);
         insert into orders values (1, 9.5, null, x'00ff'), (2, 20, '', null);",
    )
    .unwrap();
    drop(conn);

    let session = Session::open(Target::Sqlite(path), None, access)
        .await
        .unwrap();

    (dir, session)
}

// NULL, an empty string and bytes stay different from each other.
// GIVEN two orders, one with a NULL note and a scan, one with an empty note
// WHEN all columns are selected
// THEN the first note is NULL and the second is an empty text
// AND the scan is two bytes
#[tokio::test(flavor = "multi_thread")]
async fn tells_null_empty_and_bytes_apart() {
    let (_dir, session) = shop(Access::ReadOnly).await;

    let seen = all(&session, "select note, scan from orders order by id").await;

    assert_eq!(
        seen.rows,
        [
            vec![
                Cell::Null,
                Cell::Bytes {
                    head: vec![0, 255],
                    len: 2,
                    is_text: false,
                }
            ],
            vec![Cell::Text(String::new()), Cell::Null],
        ]
    );
    assert_eq!(seen.columns[0].type_name, "text");
}

// Nothing typed on a read-only connection changes a file.
// GIVEN a read-only connection to shop.db
// WHEN each statement that writes, attaches a file or lifts the mode is run
// THEN every one is refused
// AND no new file appears next to shop.db
// AND the orders are still there
#[tokio::test(flavor = "multi_thread")]
async fn read_only_refuses_every_way_to_write() {
    let (dir, session) = shop(Access::ReadOnly).await;
    let other = dir.path().join("other.db");
    let other = other.display();

    for sql in [
        "delete from orders".to_string(),
        "drop table orders".to_string(),
        "create table t (a)".to_string(),
        format!("attach '{other}' as other"),
        format!("attach '{other}' || '' as other"),
        format!("vacuum into '{other}'"),
        "pragma query_only = off".to_string(),
        "pragma journal_mode = wal".to_string(),
        "pragma user_version = 7".to_string(),
        "select 1; delete from orders".to_string(),
    ] {
        let seen = all(&session, &sql).await;
        assert!(matches!(seen.end, Some(End::Failed(_))), "{sql}: {seen:?}");
    }

    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    let seen = all(&session, "select count(*) from orders").await;
    assert_eq!(seen.texts(), [["2"]]);
}

// Reading the structure still works on a read-only connection.
// GIVEN a read-only connection
// WHEN "pragma table_info(orders)" is run
// THEN it lists the four columns
#[tokio::test(flavor = "multi_thread")]
async fn read_only_allows_reading_pragmas() {
    let (_dir, session) = shop(Access::ReadOnly).await;

    assert_eq!(
        all(&session, "pragma table_info(orders)").await.rows.len(),
        4
    );
}

// A write says how many rows it changed.
// GIVEN a connection that may write
// WHEN "update orders set note = 'x'" is run on two orders
// THEN it reports 2 rows
#[tokio::test(flavor = "multi_thread")]
async fn reports_changed_rows() {
    let (_dir, session) = shop(Access::Write).await;

    let seen = all(&session, "update orders set note = 'x'").await;

    assert_eq!(seen.end, Some(End::Complete { affected: Some(2) }));
}

const ENDLESS: &str =
    "with recursive n(i) as (select 1 union all select i + 1 from n) select i from n";

// A long result stops at the limit, goes on when asked and can be left.
// GIVEN a query without end and a limit of 500 rows
// WHEN the first page is in and more is asked for
// THEN the second page has 500 rows too
// AND after a cancel the same connection runs the next query
#[tokio::test(flavor = "multi_thread")]
async fn pages_through_a_result_and_stops() {
    let (_dir, session) = shop(Access::ReadOnly).await;
    let mut run = session.run(ENDLESS, 500);

    assert_eq!(to_limit(&mut run).await, 500);
    run.more(70);
    assert_eq!(to_limit(&mut run).await, 70);
    run.cancel();
    assert_eq!(finish(&mut run).await.end, Some(End::Cancelled));

    assert_eq!(all(&session, "select 1").await.texts(), [["1"]]);
}

// A query that returns nothing for a long time can be cancelled.
// GIVEN a count over an endless query
// WHEN it is cancelled
// THEN it ends as cancelled and the connection stays usable
#[tokio::test(flavor = "multi_thread")]
async fn cancels_a_busy_query() {
    let (_dir, session) = shop(Access::ReadOnly).await;
    let sql = ENDLESS.replace("select i from n", "select count(*) from n");
    let mut run = session.run(sql, 10);

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    run.cancel();
    assert_eq!(finish(&mut run).await.end, Some(End::Cancelled));

    assert!(all(&session, "select 1").await.is_complete());
}

// An error points at the place in the text.
// GIVEN "select totl from orders"
// WHEN it is run
// THEN the error is at byte 7
#[tokio::test(flavor = "multi_thread")]
async fn places_an_error() {
    let (_dir, session) = shop(Access::ReadOnly).await;

    assert_eq!(
        all(&session, "select totl from orders")
            .await
            .error()
            .position,
        Some(7)
    );
}

// A mistyped path is an error, not a new empty database.
// GIVEN no file at "typo.db"
// WHEN it is opened for writing
// THEN opening fails and the file still does not exist
#[tokio::test(flavor = "multi_thread")]
async fn does_not_create_a_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("typo.db");

    let opened = Session::open(Target::Sqlite(path.clone()), None, Access::Write).await;

    assert!(opened.is_err());
    assert!(!path.exists());
}

// Closing a tab stops its query, even while something still holds the stop button's handle.
// GIVEN a running count over an endless query and a control for it
// WHEN the run is dropped and the control stays
// THEN the connection runs the next query within five seconds
#[tokio::test(flavor = "multi_thread")]
async fn stops_a_query_nobody_reads() {
    let (_dir, session) = shop(Access::ReadOnly).await;
    let sql = ENDLESS.replace("select i from n", "select count(*) from n");
    let run = session.run(sql, 10);
    let control = run.control();

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    drop(run);

    let next = all(&session, "select 1");
    let next = tokio::time::timeout(std::time::Duration::from_secs(5), next).await;
    assert!(next.unwrap().is_complete());
    control.cancel();
}

// The end of one query never stops the one after it.
// GIVEN a connection
// WHEN 20,000 short queries run one after another and nobody cancels any
// THEN each of them completes
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_query_leaves_the_next_one_alone() {
    let (_dir, session) = shop(Access::ReadOnly).await;

    for number in 0..20_000 {
        let seen = all(&session, "select id from orders").await;
        assert!(seen.is_complete(), "{number}: {:?}", seen.end);
    }
}

// A server decides how long its error is, not how much a screen lays out.
// GIVEN a statement whose error repeats a name of 5,000 characters
// WHEN it fails
// THEN the message is cut
#[tokio::test(flavor = "multi_thread")]
async fn cuts_a_long_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("create table first (id integer)")
        .unwrap();
    let session = Session::open(Target::Sqlite(path), None, Access::ReadOnly)
        .await
        .unwrap();

    let seen = all(&session, &format!("select * from {}", "x".repeat(5_000))).await;

    assert_eq!(seen.error().message.chars().count(), 2_000);
}

// The server's own error for an unknown table leads to the closest name.
// GIVEN a table orders
// WHEN "select * from ordres" fails
// THEN the fix puts "orders" where "ordres" stands
#[tokio::test(flavor = "multi_thread")]
async fn names_the_closest_table() {
    let (_dir, session) = shop(Access::ReadOnly).await;
    let catalog = Catalog::load(&session, Engine::Sqlite).await.unwrap();
    let sql = "select * from ordres";

    let seen = all(&session, sql).await;
    let current = catalog.current_schema.clone();
    let fix = table_fix(sql, seen.error(), Engine::Sqlite, &catalog, &current).unwrap();

    assert_eq!((fix.range, fix.insert.as_str()), (14..20, "orders"));
}

// SQLite names the schema of the table it cannot find, and only that one changes.
// GIVEN a table orders and a temporary table ordres
// WHEN "select * from ordres a join main.ordres b" fails
// THEN the fix puts "orders" behind "main."
#[tokio::test(flavor = "multi_thread")]
async fn names_the_table_of_the_schema_it_missed() {
    let (_dir, session) = shop(Access::Write).await;
    all(&session, "create temporary table ordres (id integer)").await;
    let catalog = Catalog::load(&session, Engine::Sqlite).await.unwrap();
    let sql = "select * from ordres a join main.ordres b";

    let seen = all(&session, sql).await;
    let current = catalog.current_schema.clone();
    let fix = table_fix(sql, seen.error(), Engine::Sqlite, &catalog, &current).unwrap();

    assert_eq!((fix.range, fix.insert.as_str()), (33..39, "orders"));
}

// A long value of a query is read whole at once, for the query does not run again.
// GIVEN a text of 200,000 characters and one of 9 MB
// WHEN both are selected in a SQL tab
// THEN the first is whole
// AND of the second the first 8 MB are kept with its full length
#[tokio::test(flavor = "multi_thread")]
async fn a_query_keeps_long_values() {
    let (_dir, session) = shop(Access::ReadOnly).await;
    let sql = "select printf('%.200000c', 'x'), printf('%.9437184c', 'y')";

    let seen = finish(&mut session.run(sql, 10)).await;

    let [Cell::Text(whole), Cell::CutText { head, len }] = &seen.rows[0][..] else {
        panic!("a whole value and a cut one");
    };
    assert_eq!(whole.len(), 200_000);
    assert_eq!((head.len(), *len), (MAX_VALUE_BYTES, 9_437_184));
}

// The results of several statements stay in memory together, so they share what long values take.
// GIVEN room for 300,000 bytes of long values
// WHEN two statements of one run select a text of 200,000 characters each
// THEN the first is whole and the second is cut
// AND a third is whole again after the first has been dropped
#[tokio::test(flavor = "multi_thread")]
async fn statements_share_the_room_for_long_values() {
    let (_dir, session) = shop(Access::ReadOnly).await;
    let sql = "select printf('%.200000c', 'x')";
    let long = LongValues::new(300_000);
    let limits = Limits::of(10);

    let part = long.part();
    let first = finish(&mut session.run_within(sql, limits.closed(), &part)).await;
    let second = finish(&mut session.run_within(sql, limits.closed(), &long.part())).await;
    drop(part);
    let third = finish(&mut session.run_within(sql, limits, &long.part())).await;

    for seen in [&first, &third] {
        assert!(matches!(&seen.rows[0][0], Cell::Text(text) if text.len() == 200_000));
    }
    assert!(matches!(
        &second.rows[0][0],
        Cell::CutText { len: 200_000, .. }
    ));
}

// A row that a result does not keep takes none of the room for long values.
// GIVEN room for 500,000 bytes of long values and rows of one text of 200,000 characters
// WHEN a statement ends at its limit of one row, is stopped there, or loads one more row first
// AND a write returns such rows past its limit
// THEN once its result is dropped, two such texts are whole, and before that only what it kept counts
#[tokio::test(flavor = "multi_thread")]
async fn rows_past_the_limit_take_no_room_for_long_values() {
    let (_dir, session) = shop(Access::Write).await;
    let rows = "with recursive n(i) as (select 1 union all select i + 1 from n where i < 3)
                select printf('%.200000c', 'x') from n";
    let two = "select printf('%.200000c', 'x'), printf('%.200000c', 'y')";
    let write = format!("insert into orders (note) {rows} returning note");

    only_kept_rows_take_room(&session, rows, two, Some(&write)).await;
}

// Long values of one result can not take all the memory.
// GIVEN 60 texts of 6 MB each
// WHEN they are selected in a SQL tab
// THEN the first are whole, the last are cut, and together they take at most 300 MB
#[tokio::test(flavor = "multi_thread")]
async fn long_values_have_a_limit() {
    let (_dir, session) = shop(Access::ReadOnly).await;
    let sql = "with recursive n(i) as (select 1 union all select i + 1 from n where i < 60)
               select printf('%.6291456c', 'x') from n";

    let seen = finish(&mut session.run(sql, 100)).await;

    let kept: usize = seen
        .rows
        .iter()
        .map(|row| match &row[0] {
            Cell::Text(text) | Cell::CutText { head: text, .. } => text.len(),
            other => panic!("{other:?}"),
        })
        .sum();
    assert!(matches!(seen.rows[0][0], Cell::Text(_)));
    assert!(matches!(seen.rows[59][0], Cell::CutText { .. }));
    assert!(kept < 300 * 1024 * 1024, "{kept}");
}

// A text that is not UTF-8 is not taken for another one.
// GIVEN the Latin-1 bytes of "café" stored as a text
// WHEN they are selected
// THEN the cell has the four bytes
#[tokio::test(flavor = "multi_thread")]
async fn keeps_the_bytes_of_a_broken_text() {
    let (_dir, session) = shop(Access::ReadOnly).await;

    let seen = all(&session, "select cast(x'636166e9' as text)").await;

    let bytes = Cell::Bytes {
        head: b"caf\xe9".to_vec(),
        len: 4,
        is_text: true,
    };
    assert_eq!(seen.rows, [vec![bytes]]);
}

// A write stopped at the row limit is rolled back and says so.
// GIVEN a tab with a temporary table, and an insert of 60,000 rows that waits at the limit of 500
// WHEN it is stopped
// THEN it ends as cancelled, and no new row is there
// AND the temporary table can still be read
#[tokio::test(flavor = "multi_thread")]
async fn a_write_stopped_at_the_limit_is_rolled_back() {
    let (_dir, session) = shop(Access::Write).await;
    all(&session, "create temp table mine as select 7 as n").await;
    let insert = format!("insert into orders (total) {ENDLESS} limit 60000 returning id");
    let mut run = session.run(insert, 500);
    assert_eq!(to_limit(&mut run).await, 500);

    run.cancel();

    assert_eq!(finish(&mut run).await.end, Some(End::Cancelled));
    let seen = all(
        &session,
        "select count(*), (select n from mine) from orders",
    )
    .await;
    assert_eq!(seen.texts(), [["2", "7"]]);
}

// A project from someone else can name a pipe for its database.
// GIVEN a pipe nobody writes to in the place of shop.db
// WHEN a connection opens it
// THEN it is refused as no file
#[tokio::test(flavor = "multi_thread")]
async fn a_pipe_is_no_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.db");
    let made = std::process::Command::new("mkfifo").arg(&path).status();
    assert!(made.unwrap().success());

    let opened = Session::open(Target::Sqlite(path), None, Access::ReadOnly).await;

    let error = opened.err().unwrap();
    assert!(error.message.contains("is not a file"), "{}", error.message);
}

// A runtime that closes does not wait for a query it took the watcher of.
// GIVEN a query without end, of rows that nobody reads or of one count
// WHEN its runtime closes while it runs
// THEN the runtime is closed within twenty seconds
#[test]
fn a_closed_runtime_ends_the_query_it_runs() {
    for sql in [
        ENDLESS,
        &ENDLESS.replace("select i from n", "select count(*) from n"),
    ] {
        let (closed, wait_closed) = std::sync::mpsc::channel();
        let sql = sql.to_string();
        // On its own thread: a runtime that hangs must fail this test, not stop the run
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let (dir, session) = shop(Access::ReadOnly).await;
                let run = session.run(sql, usize::MAX);
                // Held by a task, as a stopped export holds what it still waits for
                tokio::spawn(async move {
                    let _held = (dir, session, run);
                    std::future::pending::<()>().await;
                });
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            });
            drop(runtime);
            closed.send(()).unwrap();
        });

        let waited = wait_closed.recv_timeout(std::time::Duration::from_secs(20));
        assert!(waited.is_ok(), "the runtime did not close");
    }
}
