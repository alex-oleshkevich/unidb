mod common;

use std::time::Duration;

use common::{all, finish, open, server, to_limit};
use unidb::db::{Access, Cell, End, Password, Session, Target};

const ADDRESS: &str = "UNIDB_TEST_MYSQL";

// Every type arrives as the text the server prints, and binary data as bytes.
// GIVEN a decimal, a JSON document, a date, a text with an accent, two bytes and a NULL
// WHEN they are selected
// THEN each cell is the server's own text, the bytes stay bytes and NULL stays NULL
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn shows_any_type_as_text() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;

    let seen = all(
        &session,
        "select 1.50, cast('{\"a\": 1}' as json), date '2026-12-28', 'é', x'00ff', null",
    )
    .await;

    assert_eq!(
        seen.rows,
        [vec![
            Cell::Number("1.50".into()),
            Cell::Text("{\"a\": 1}".into()),
            Cell::Text("2026-12-28".into()),
            Cell::Text("é".into()),
            Cell::Bytes {
                head: vec![0, 255],
                len: 2
            },
            Cell::Null,
        ]]
    );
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
        "create table t (a int)",
        "truncate table guarded",
        "select 1; delete from guarded",
        "set session transaction read write; delete from guarded",
        "start transaction read write",
        "begin",
    ] {
        let seen = all(&reader, sql).await;
        assert!(matches!(seen.end, Some(End::Failed(_))), "{sql}: {seen:?}");
    }
    for sequence in [
        ["set session transaction read write", "delete from guarded"],
        ["set transaction read write", "delete from guarded"],
        [
            "set @@session.transaction_read_only = 0",
            "delete from guarded",
        ],
        ["set autocommit = 0", "delete from guarded"],
        ["set transaction read write", "create table t (a int)"],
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

const LONG: &str = "with recursive n(i) as (select 1 union all select i + 1 from n where i < 900) \
                    select a.i, repeat('x', 1000) from n a, n b, n c";

// A long result stops at the limit, goes on when asked and can be left.
// GIVEN a query for 729 million rows and a limit of 500
// WHEN the second page is in and the run is cancelled
// THEN the same connection runs the next query
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn pages_through_a_result_and_stops() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;
    let mut run = session.run(LONG, 500);

    assert_eq!(to_limit(&mut run).await, 500);
    run.more();
    assert_eq!(to_limit(&mut run).await, 500);
    run.cancel();
    let seen = tokio::time::timeout(Duration::from_secs(10), finish(&mut run))
        .await
        .unwrap();
    assert_eq!(seen.end, Some(End::Cancelled));

    assert_eq!(all(&session, "select 1").await.texts(), [["1"]]);
}

// An error points at the place in the text.
// GIVEN "select 1 frm t"
// WHEN it is run
// THEN the error is at byte 13, where the server stopped reading
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn places_an_error() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;

    assert_eq!(
        all(&session, "select 1 frm t").await.error().position,
        Some(13)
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
// GIVEN a session that the server ends after one idle second
// WHEN a statement runs three seconds later
// THEN the error says that the connection is lost
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn knows_an_ended_session() {
    let session = open(&server(ADDRESS), Access::Write).await;
    let seen = all(&session, "set session wait_timeout = 1").await;
    assert!(seen.is_complete(), "{seen:?}");
    tokio::time::sleep(Duration::from_secs(3)).await;

    let seen = all(&session, "select 1").await;

    assert!(seen.error().connection_lost, "{seen:?}");
}
