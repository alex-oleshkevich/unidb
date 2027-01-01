mod common;

use std::time::Duration;

use common::{all, finish, only_kept_rows_take_room, open, server, to_limit};
use unidb::catalog::Catalog;
use unidb::completion::table_fix;
use unidb::db::{Access, Cell, End, Engine, Limits, Password, Session, Target};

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
    run.more(500);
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

// Closing the tab of a write that the server has not finished undoes the write.
// GIVEN an insert that returns 40 MB of rows and waits at a limit of 10
// WHEN its run and its session are dropped
// THEN the server ends that session, and the table is empty
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn closing_undoes_an_unfinished_write() {
    let watching = open(&server(ADDRESS), Access::Write).await;
    all(&watching, "drop table if exists closed_write").await;
    all(&watching, "create table closed_write (a int)").await;
    let session = open(&server(ADDRESS), Access::Write).await;
    let mut run = session.run(
        "insert into closed_write select generate_series(1, 200000) returning repeat('x', 200)",
        10,
    );
    assert_eq!(to_limit(&mut run).await, 10);

    drop(run);
    drop(session);

    let writers = "select count(*) from pg_stat_activity
        where query like 'insert into closed_write%' and pid <> pg_backend_pid()";
    let gone = async {
        while all(&watching, writers).await.texts() != [["0"]] {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), gone)
        .await
        .unwrap();
    assert_eq!(
        all(&watching, "select count(*) from closed_write")
            .await
            .texts(),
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
    let reader = Session::open_in(target, password, Access::ReadOnly, schema, None)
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
    let seen = finish(&mut session.run_page(sql, Limits::of(10).closed())).await;

    assert_eq!((seen.rows.len(), seen.end), (10, Some(End::Stopped)));
    assert_eq!(
        all(&session, "select count(*) from kept").await.texts(),
        [["5000"]]
    );
}

// A write that fails after its result was closed is told, so that nothing runs after it.
// GIVEN a unique constraint that is checked at the end of the statement's transaction
// WHEN an insert breaks it, returns 5000 rows and the result closes at 10
// THEN the run ends with the server's error and the table stays empty
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_closed_result_tells_of_a_failed_write() {
    let session = open(&server(ADDRESS), Access::Write).await;
    let table = "create table once (n int unique deferrable initially deferred)";
    for sql in ["drop table if exists once", table] {
        assert!(all(&session, sql).await.is_complete(), "{sql}");
    }

    let sql = "insert into once select n / 2 from generate_series(1, 5000) n returning n";
    let seen = finish(&mut session.run_page(sql, Limits::of(10).closed())).await;

    assert!(matches!(seen.end, Some(End::Failed(_))), "{:?}", seen.end);
    assert_eq!(
        all(&session, "select count(*) from once").await.texts(),
        [["0"]]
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

// A session is known to be dead before the next page is sent.
// GIVEN an open session
// WHEN the server ends it while nothing runs
// THEN it is alive before and dead after
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn notices_the_end_of_an_idle_session() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;
    let seen = all(&session, "select pg_backend_pid()").await;
    let pid = seen.texts()[0][0].to_string();
    assert!(session.is_alive().await);

    let other = open(&server(ADDRESS), Access::Write).await;
    let seen = all(&other, &format!("select pg_terminate_backend({pid})")).await;
    assert!(seen.is_complete(), "{seen:?}");
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(!session.is_alive().await);
}

// What the server says besides the rows reaches the run, and nothing that unidb itself caused.
// GIVEN a statement that raises a notice and a warning, on a connection of either kind
// WHEN it is run, and then "select 1"
// THEN the run has both lines with their detail
// AND "select 1" has none
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn hears_the_notices_of_a_run() {
    for access in [Access::Write, Access::ReadOnly] {
        let session = open(&server(ADDRESS), access).await;

        let seen = all(
            &session,
            "do $$ begin raise notice 'first'; \
             raise warning 'second' using detail = 'more'; end $$",
        )
        .await;

        assert_eq!(
            seen.messages,
            ["NOTICE: first", "WARNING: second\nDETAIL: more"]
        );
        assert_eq!(all(&session, "select 1").await.messages, [""; 0]);
    }
}

// A server cannot fill the memory with messages.
// GIVEN a statement that raises 500 notices of 10,000 characters
// WHEN it is run
// THEN 200 lines of 2,000 characters are kept
// AND the last line says that 300 more are left out
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn caps_the_messages() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;

    let seen = all(
        &session,
        "do $$ begin for i in 1..500 loop raise notice '%', repeat('x', 10000); end loop; end $$",
    )
    .await;

    assert_eq!(seen.messages.len(), 201);
    assert_eq!(seen.messages[0].chars().count(), 2_000);
    assert_eq!(seen.messages[200], "300 more messages left out");
}

// The server's own error for an unknown table leads to the closest name.
// GIVEN a table shipments
// WHEN "select * from shipment" fails
// THEN the fix puts "shipments" where "shipment" stands
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn names_the_closest_table() {
    let session = open(&server(ADDRESS), Access::Write).await;
    all(&session, "create table if not exists shipments (id int)").await;
    let catalog = Catalog::load(&session, Engine::Postgres).await.unwrap();
    let sql = "select * from shipment";

    let seen = all(&session, sql).await;
    let fix = table_fix(sql, seen.error(), Engine::Postgres, &catalog, "public").unwrap();

    assert_eq!((fix.range, fix.insert.as_str()), (14..22, "shipments"));
}

// A long value of a query is read whole at once, for the query does not run again.
// GIVEN a text and a binary value of 200,000 bytes each
// WHEN both are selected in a SQL tab
// THEN both are whole
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_query_keeps_long_values() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;
    let sql = "select repeat('x', 200000), decode(repeat('ff', 200000), 'hex')";

    let seen = finish(&mut session.run(sql, 10)).await;

    let [Cell::Text(text), Cell::Bytes { head, len, .. }] = &seen.rows[0][..] else {
        panic!("{:?}", seen.end);
    };
    assert_eq!((text.len(), head.len(), *len), (200_000, 200_000, 200_000));
}

// A row that a result does not keep takes none of the room for long values.
// GIVEN room for 500,000 bytes of long values and rows of one text of 200,000 characters
// WHEN a statement ends at its limit of one row, is stopped there, or loads one more row first
// AND a write returns such rows past its limit
// THEN once its result is dropped, two such texts are whole, and before that only what it kept counts
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn rows_past_the_limit_take_no_room_for_long_values() {
    let session = open(&server(ADDRESS), Access::Write).await;
    all(&session, "create temporary table kept_room (note text)").await;
    let rows = "select repeat('x', 200000) from generate_series(1, 3)";
    let two = "select repeat('x', 200000), repeat('y', 200000)";
    let write = format!("insert into kept_room {rows} returning note");

    only_kept_rows_take_room(&session, rows, two, Some(&write)).await;
}

// The statement timeout stops the server's work, and what was written is gone.
// GIVEN a timeout of one second
// WHEN an insert would run for a minute
// THEN the run ends with the reason within ten seconds
// AND the table is empty, and the same connection runs the next statement
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_timeout_stops_the_statement() {
    let session = open(&server(ADDRESS), Access::Write).await;
    all(&session, "create temporary table late (n bigint)").await;
    let limits = Limits {
        timeout: Some(Duration::from_secs(1)),
        ..Limits::of(10)
    };

    let sql = "insert into late select 1 from pg_sleep(60)";
    let mut run = session.run_page(sql, limits);
    let seen = tokio::time::timeout(Duration::from_secs(10), finish(&mut run))
        .await
        .unwrap();

    assert!(seen.error().message.contains("statement timeout of 1 s"));
    let left = all(&session, "select count(*) from late").await;
    assert_eq!(left.texts(), [["0"]]);
}

// Stop at the row limit does not hide that the server has saved a write.
// GIVEN a tab with a temporary table, and an insert of 60,000 rows that waits at the limit of 500
// WHEN it is stopped
// THEN it ends as carried out, and the 60,000 rows are there
// AND the temporary table can still be read
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_saved_write_is_not_called_stopped() {
    let session = open(&server(ADDRESS), Access::Write).await;
    all(&session, "create temp table mine as select 7 as n").await;
    all(&session, "create temp table saved (n int)").await;
    let mut run = session.run(
        "insert into saved select i from generate_series(1, 60000) i returning n",
        500,
    );
    assert_eq!(to_limit(&mut run).await, 500);

    run.cancel();

    assert_eq!(finish(&mut run).await.end, Some(End::CarriedOut));
    let seen = all(&session, "select count(*), (select n from mine) from saved").await;
    assert_eq!(seen.texts(), [["60000", "7"]]);
}

// A write that the server broke off is stopped, and one that failed by itself says why.
// GIVEN an insert that sleeps after each row, and one that divides by zero once Stop is pressed
// WHEN each is stopped
// THEN the first ends as cancelled and the second with the error of the server
// AND the table is empty
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn tells_a_stopped_write_from_a_failed_one() {
    let session = open(&server(ADDRESS), Access::Write).await;
    all(&session, "create temp table saved (n int)").await;
    all(
        &session,
        "create function pg_temp.fails() returns int language plpgsql as $$ begin \
         perform pg_sleep(60); return 1; exception when query_canceled then return 1 / 0; end $$",
    )
    .await;

    let sleeps = "insert into saved select i from generate_series(1, 9) i, pg_sleep(60)";
    for (sql, code) in [
        (sleeps, None),
        ("insert into saved select pg_temp.fails()", Some("22012")),
    ] {
        let mut run = session.run(sql, 10);
        tokio::time::sleep(Duration::from_millis(500)).await;
        run.cancel();
        let seen = finish(&mut run).await;
        match code {
            None => assert_eq!(seen.end, Some(End::Cancelled)),
            Some(_) => assert_eq!(seen.error().code.as_deref(), code),
        }
    }

    let seen = all(&session, "select count(*) from saved").await;
    assert_eq!(seen.texts(), [["0"]]);
}
