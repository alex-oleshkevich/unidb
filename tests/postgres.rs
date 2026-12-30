mod common;

use std::time::Duration;

use common::{all, finish, open, server, to_limit};
use unidb::db::{Access, End, Password, Session, Target};

const ADDRESS: &str = "UNIDB_TEST_POSTGRES";

// Every type arrives as the text the server prints.
// GIVEN values of eight types, one of them an enum made in the same session
// WHEN they are selected
// THEN each cell is the server's own text and NULL stays NULL
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn shows_any_type_as_text() {
    let session = open(&server(ADDRESS), Access::Write).await;
    all(&session, "create type pg_temp.mood as enum ('calm')").await;

    let seen = all(
        &session,
        "select 1.50::numeric, '{\"a\": 1}'::jsonb, '{1,2}'::int[], '1 day'::interval, \
         '10.0.0.0/8'::cidr, '[1,5)'::int4range, 'calm'::pg_temp.mood, null::uuid",
    )
    .await;

    assert_eq!(
        seen.texts(),
        [[
            "1.50",
            "{\"a\": 1}",
            "{1,2}",
            "1 day",
            "10.0.0.0/8",
            "[1,5)",
            "calm",
            "NULL"
        ]]
    );
    assert_eq!(seen.columns[6].type_name, "mood");
}

// Nothing typed on a read-only connection changes the database.
// GIVEN a table with one row and a read-only connection
// WHEN statements that write or lift the mode run one after another
// THEN no write succeeds
// AND the row is still there
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn read_only_refuses_every_way_to_write() {
    let writer = open(&server(ADDRESS), Access::Write).await;
    for sql in [
        "drop table if exists guarded",
        "create table guarded (id int primary key)",
        "insert into guarded values (1)",
    ] {
        assert!(all(&writer, sql).await.is_complete(), "{sql}");
    }

    let reader = open(&server(ADDRESS), Access::ReadOnly).await;
    for sql in [
        "delete from guarded",
        "commit; delete from guarded",
        "with gone as (delete from guarded returning *) select * from gone",
        "set transaction read write",
        "do $$ begin delete from guarded; end $$",
        "create table t (a int)",
    ] {
        let seen = all(&reader, sql).await;
        assert!(matches!(seen.end, Some(End::Failed(_))), "{sql}: {seen:?}");
    }
    for sequence in [
        [
            "set default_transaction_read_only = off",
            "delete from guarded",
        ],
        ["begin read write", "delete from guarded"],
        ["commit", "delete from guarded"],
        [
            "set session characteristics as transaction read write",
            "delete from guarded",
        ],
    ] {
        all(&reader, sequence[0]).await;
        let seen = all(&reader, sequence[1]).await;
        assert!(
            matches!(seen.end, Some(End::Failed(_))),
            "{sequence:?}: {seen:?}"
        );
    }

    let seen = all(&writer, "select count(*) from guarded").await;
    assert_eq!(seen.texts(), [["1"]]);
}

// A long result stops at the limit without filling the memory, and the connection stays usable.
// GIVEN a query for ten million wide rows and a limit of 500
// WHEN the run waits at the limit for a second and is then cancelled
// THEN this process has not grown by 50 MB
// AND the same connection runs the next query
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn holds_a_long_result_without_reading_it() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;
    let before = resident_kb();
    let mut run = session.run(
        "select i, repeat('x', 1000) from generate_series(1, 10000000) i",
        500,
    );

    assert_eq!(to_limit(&mut run).await, 500);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let grown = resident_kb().saturating_sub(before);
    assert!(grown < 50_000, "grew by {grown} kB");
    run.more();
    assert_eq!(to_limit(&mut run).await, 500);
    run.cancel();
    assert_eq!(finish(&mut run).await.end, Some(End::Cancelled));

    assert_eq!(all(&session, "select 1").await.texts(), [["1"]]);
}

// A cancel stops the statement and leaves the open transaction in the server's hands.
// GIVEN a transaction with one inserted row
// WHEN "select pg_sleep(60)" is cancelled inside it
// THEN the run ends as cancelled within five seconds
// AND the next statement says the transaction is aborted
// AND after a rollback the connection works
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn cancels_inside_a_transaction() {
    let session = open(&server(ADDRESS), Access::Write).await;
    all(&session, "create temp table t (a int)").await;
    all(&session, "begin").await;
    all(&session, "insert into t values (1)").await;

    let mut run = session.run("select pg_sleep(60)", 10);
    tokio::time::sleep(Duration::from_millis(300)).await;
    run.cancel();
    let seen = tokio::time::timeout(Duration::from_secs(5), finish(&mut run))
        .await
        .unwrap();
    assert_eq!(seen.end, Some(End::Cancelled));

    let next = all(&session, "select 1").await;
    assert_eq!(next.error().code.as_deref(), Some("25P02"));
    all(&session, "rollback").await;
    assert_eq!(
        all(&session, "select count(*) from t").await.texts(),
        [["0"]]
    );
}

// Stopping the display of written rows does not undo the write.
// GIVEN an insert that returns 1000 rows and a limit of 10
// WHEN the run is left at the limit without asking for more
// THEN all 1000 rows are in the table
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server; waits for the 30 s hold"]
async fn a_write_is_not_undone_by_the_limit() {
    let session = open(&server(ADDRESS), Access::Write).await;
    all(&session, "create temp table t (a int)").await;

    let mut run = session.run(
        "insert into t select generate_series(1, 1000) returning a",
        10,
    );
    assert_eq!(to_limit(&mut run).await, 10);
    assert_eq!(finish(&mut run).await.end, Some(End::Stopped));

    assert_eq!(
        all(&session, "select count(*) from t").await.texts(),
        [["1000"]]
    );
}

// An error points at the place in the text, counted in bytes past a non-ASCII word.
// GIVEN "select 'é', totl"
// WHEN it is run
// THEN the error is at byte 13, where "totl" starts
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn places_an_error() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;

    let seen = all(&session, "select 'é', totl").await;

    assert_eq!(seen.error().position, Some(13));
    assert_eq!(seen.error().code.as_deref(), Some("42703"));
}

fn resident_kb() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.trim().trim_end_matches(" kB").parse().ok())
        .unwrap()
}

// Bare names belong to the schema the tab chose.
// GIVEN two schemas with a table of the same name, one schema with a space and a quote in its name
// WHEN a session opens in that schema
// THEN the bare name finds its table, on a read-only connection too
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn opens_in_a_schema() {
    let writer = open(&server(ADDRESS), Access::Write).await;
    for sql in [
        "drop schema if exists \"my \"\"own\\\" cascade",
        "create schema \"my \"\"own\\\"",
        "create table \"my \"\"own\\\".placed as select 7 as n",
    ] {
        assert!(all(&writer, sql).await.is_complete(), "{sql}");
    }

    let (target, password) = Target::parse(&server(ADDRESS)).unwrap();
    let schema = Some("my \"own\\".to_string());
    let reader = Session::open_in(target, password, Access::ReadOnly, schema)
        .await
        .unwrap();
    assert_eq!(all(&reader, "select n from placed").await.texts(), [["7"]]);
}

// A write that returns more rows than are shown is not rolled back.
// GIVEN an empty table
// WHEN an insert returns 5000 rows and the result closes at 10
// THEN all 5000 rows are stored
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_closed_result_keeps_the_write() {
    let session = open(&server(ADDRESS), Access::Write).await;
    for sql in ["drop table if exists kept", "create table kept (n int)"] {
        assert!(all(&session, sql).await.is_complete(), "{sql}");
    }

    let sql = "insert into kept select generate_series(1, 5000) returning n";
    let seen = finish(&mut session.run_closed(sql, 10)).await;

    assert_eq!((seen.rows.len(), seen.end), (10, Some(End::Stopped)));
    assert_eq!(
        all(&session, "select count(*) from kept").await.texts(),
        [["5000"]]
    );
}

// A refused password is told apart from a server that does not answer.
// GIVEN a server that wants a password
// WHEN a session opens with none and with a wrong one
// THEN both errors say that the login was refused
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn names_a_refused_password() {
    let (target, _) = Target::parse(&server(ADDRESS)).unwrap();

    for password in [None, Some(Password::from("wrong"))] {
        let error = Session::open(target.clone(), password, Access::ReadOnly)
            .await
            .err()
            .unwrap();
        assert!(error.is_login_refused(), "{error:?}");
    }
}

// A session the server has ended is known to be lost, so that the next read connects again.
// GIVEN an open session
// WHEN the server terminates it during a statement
// THEN the error says that the connection is lost
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn knows_an_ended_session() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;

    let seen = all(&session, "select pg_terminate_backend(pg_backend_pid())").await;

    assert!(seen.error().connection_lost, "{seen:?}");
}
