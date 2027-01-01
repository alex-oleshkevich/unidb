mod common;

use std::time::{Duration, Instant};

use common::slow::{Loses, SlowWay};
use common::{all, finish, open, server};
use futures_util::future::join_all;
use unidb::db::{Access, End, Limits};

const POSTGRES: &str = "UNIDB_TEST_POSTGRES";
const MYSQL: &str = "UNIDB_TEST_MYSQL";
const DELAY: Duration = Duration::from_millis(300);
const TRIES: u32 = 20;
const PATIENCE: Duration = Duration::from_secs(40);

// A statement, and how the program comes to cancel it
#[derive(Clone, Copy, Debug)]
enum Ends {
    // By the user: the first try after this time, each later one 100 ms after the one before
    Stop(Duration),
    Timeout,
    RowLimit,
}

// Each try has a session of its own, so they run together
async fn next_runs_whole(
    address: &str,
    sql: &str,
    ends: Ends,
    watched: &'static [&'static str],
    next: (&str, &[&str]),
) {
    let tries = (0..TRIES).map(|number| async move {
        let way = SlowWay::to(address, DELAY, watched).await;
        let access = match number % 2 {
            0 => Access::ReadOnly,
            _ => Access::Write,
        };
        let session = open(&way.address, access).await;
        let limits = match ends {
            Ends::Stop(_) => Limits::of(10),
            Ends::Timeout => Limits {
                timeout: Some(Duration::from_millis(1_000 + 50 * u64::from(number))),
                ..Limits::of(10)
            },
            Ends::RowLimit => Limits::of(10).closed(),
        };

        let mut run = session.run_page(sql, limits);
        if let Ends::Stop(first) = ends {
            tokio::time::sleep(first + Duration::from_millis(100) * number).await;
            run.cancel();
        }
        let both = async { (finish(&mut run).await, all(&session, next.0).await) };
        let Ok((seen, next_seen)) = tokio::time::timeout(PATIENCE, both).await else {
            return (vec![format!("{number} {access:?}: no end")], way.cancels());
        };

        let what = format!("{number} {access:?} {ends:?} {sql}: {:?}", seen.end);
        let ended_well = match (ends, &seen.end) {
            // A statement can also end before the cancel comes
            (Ends::Stop(_), Some(End::Cancelled | End::Complete { .. })) => true,
            (Ends::Timeout, Some(End::Failed(error))) => error.timed_out,
            (Ends::RowLimit, Some(End::Stopped)) => true,
            _ => false,
        };
        let mut wrong = Vec::new();
        if !ended_well {
            wrong.push(format!("{what}: a wrong end"));
        }
        if next_seen.texts() != [next.1] || !next_seen.is_complete() {
            wrong.push(format!("{what}: the next one gave {next_seen:?}"));
        }
        if seen
            .messages
            .iter()
            .any(|line| line.contains("could not be read"))
        {
            wrong.push(format!("{what}: {:?}", seen.messages));
        }
        wrong.extend(way.overlaps().iter().map(|it| format!("{what}: {it}")));

        (wrong, way.cancels())
    });
    let tries = join_all(tries).await;

    let cancels: usize = tries.iter().map(|(_, cancels)| cancels).sum();
    let wrong: Vec<_> = tries.into_iter().flat_map(|(wrong, _)| wrong).collect();
    println!("{ends:?} {sql}: {TRIES} tries, {cancels} cancels seen");
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

// A cancel stops only the statement it was sent for, over a slow way to PostgreSQL.
// GIVEN a server 300 ms away, with and without TLS
// WHEN 20 sessions each stop a statement at another moment, by hand, by the timeout and at the
//      row limit, and send the next one at once
// THEN every next statement runs to its end
// AND no next statement and no closing ROLLBACK is sent while a cancel has no answer
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_late_cancel_spares_the_next_statement_of_postgres() {
    let address = server(POSTGRES);
    let sleeps = "select pg_sleep(60)";
    let rows = "select i from generate_series(1, 3000000) i";
    for (address, sql, ends) in [
        (
            format!("{address}?sslmode=require"),
            sleeps,
            Ends::Stop(Duration::ZERO),
        ),
        (address.clone(), sleeps, Ends::Stop(Duration::ZERO)),
        (address.clone(), sleeps, Ends::Timeout),
        (address.clone(), rows, Ends::RowLimit),
    ] {
        next_runs_whole(
            &address,
            sql,
            ends,
            &["ROLLBACK\0", "'next'"],
            ("select 'next' from pg_sleep(0.5)", &["next"]),
        )
        .await;
    }
}

// A cancel stops only the statement it was sent for, over a slow way to MySQL.
// GIVEN a server 300 ms away, with and without TLS
// WHEN 20 sessions each stop a statement at another moment, by hand, by the timeout and at the
//      row limit, and send the next one at once
// AND 20 more stop a statement with a warning when it is about to end
// THEN every next statement runs to its end, and the warnings are read
// AND neither of them is sent while a cancel has no answer
// AND no text carries two commands, for a cancel between them leaves the session waiting
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_late_cancel_spares_the_next_statement_of_mysql() {
    let address = server(MYSQL);
    let sleeps = "select sleep(60) from information_schema.tables";
    let rows = "select repeat('x', 1000) from information_schema.collations a, \
                information_schema.collations b, information_schema.collations c";
    for (address, sql, ends) in [
        (
            format!("{address}?ssl-mode=REQUIRED"),
            sleeps,
            Ends::Stop(Duration::ZERO),
        ),
        (address.clone(), sleeps, Ends::Stop(Duration::ZERO)),
        (address.clone(), sleeps, Ends::Timeout),
        (address.clone(), rows, Ends::RowLimit),
        (
            address.clone(),
            "select sleep(2), cast('x' as signed)",
            Ends::Stop(Duration::ZERO),
        ),
        // Read by another protocol of the server
        (
            address.clone(),
            "select cast(1 as float), sleep(2), cast('x' as signed)",
            // Six round trips come before it on a read-only connection
            Ends::Stop(Duration::from_millis(4_200)),
        ),
        (
            address.clone(),
            "select cast(1 as float), repeat('x', 1000) from information_schema.collations a, \
             information_schema.collations b, information_schema.collations c",
            Ends::RowLimit,
        ),
    ] {
        // With a FLOAT the warnings of the prepare are read too, as a part of the statement
        let watched: &'static [&'static str] = if sql.contains("float") {
            &["'next'"]
        } else {
            &["SHOW WARNINGS", "'next'"]
        };
        next_runs_whole(
            &address,
            sql,
            ends,
            watched,
            ("select 'next', sleep(0.5)", &["next", "0"]),
        )
        .await;
    }
}

// Knowing that a cancel has come costs nothing on a near server.
// GIVEN a local server
// WHEN a statement is stopped and the next one is sent at once
// THEN the next one has ended before a cancel would be repeated, 50 ms after Stop
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn one_cancel_adds_no_pause() {
    for (variable, sleeps) in [
        (POSTGRES, "select pg_sleep(60)"),
        (MYSQL, "select sleep(60) from information_schema.tables"),
    ] {
        let session = open(&server(variable), Access::Write).await;
        let mut took = Vec::new();
        for _ in 0..10 {
            let mut run = session.run(sleeps, 10);
            tokio::time::sleep(Duration::from_millis(200)).await;
            let stopped = Instant::now();
            run.cancel();
            assert_eq!(finish(&mut run).await.end, Some(End::Cancelled));
            assert_eq!(all(&session, "select 1").await.texts(), [["1"]]);
            took.push(stopped.elapsed());
        }

        println!("{variable}: {took:?}");
        // A busy computer can hold some of them up
        assert!(
            took.iter().min().unwrap() < &Duration::from_millis(50),
            "{took:?}"
        );
    }
}

// A cancel that may still come ends the session, for nothing else keeps it from the next statement.
// GIVEN a way to the server that loses every cancel, and a temporary table
// WHEN an insert of two seconds is stopped
// THEN it ends with the answer of the server, and the session is closed
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_cancel_without_an_answer_ends_the_session() {
    let tries = [
        (POSTGRES, "insert into saved select 1 from pg_sleep(2)"),
        (MYSQL, "insert into saved values (sleep(2))"),
    ];
    join_all(tries.map(|(variable, sql)| async move {
        let way = SlowWay::that(&server(variable), Loses::Cancels).await;
        let session = open(&way.address, Access::Write).await;
        all(&session, "create temporary table saved (n int)").await;
        let mut run = session.run(sql, 10);
        tokio::time::sleep(Duration::from_millis(500)).await;
        run.cancel();
        let seen = finish(&mut run).await;

        assert_eq!(seen.end, Some(End::Complete { affected: Some(1) }));
        assert!(session.is_closed());
        assert_eq!(way.cancels(), 1);
    }))
    .await;
}

// A cancel that did not get as far as the server is given up with the statement.
// GIVEN a way to the server, with and without TLS, where only the first connection is heard
// WHEN a statement of two seconds is stopped
// THEN it ends with the answer of the server as soon as that comes, and the session goes on
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_cancel_that_was_not_sent_is_given_up() {
    let (postgres, mysql) = (server(POSTGRES), server(MYSQL));
    let tries = [
        (format!("{postgres}?sslmode=require"), "select pg_sleep(2)"),
        (mysql.clone(), "do sleep(2)"),
        (format!("{mysql}?ssl-mode=REQUIRED"), "do sleep(2)"),
    ];
    join_all(tries.map(|(address, sql)| async move {
        let way = SlowWay::that(&address, Loses::LaterConnections).await;
        let session = open(&way.address, Access::Write).await;
        let started = Instant::now();
        let mut run = session.run(sql, 10);
        tokio::time::sleep(Duration::from_millis(500)).await;
        run.cancel();
        let seen = finish(&mut run).await;

        assert!(started.elapsed() < Duration::from_secs(6), "{address}");
        assert!(seen.messages.is_empty(), "{seen:?}");
        assert_eq!(all(&session, "select 1").await.texts(), [["1"]]);
    }))
    .await;
}

// A session that is gone stops asking its server for good.
// GIVEN a way to the server that loses every cancel, and a statement of a minute on it
// WHEN the session is closed and has given the statement its time
// THEN no cancel is sent any more
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_closed_session_stops_sending_cancels() {
    let tries = [(POSTGRES, "select pg_sleep(60)"), (MYSQL, "do sleep(60)")];
    join_all(tries.map(|(variable, sql)| async move {
        let way = SlowWay::that(&server(variable), Loses::Cancels).await;
        let session = open(&way.address, Access::Write).await;
        let run = session.run(sql, 10);
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop((session, run));
        // The session gives the statement ten seconds, and a cancel on its way as long again
        tokio::time::sleep(Duration::from_secs(25)).await;
        let sent = way.cancels();
        tokio::time::sleep(Duration::from_secs(15)).await;

        assert!(sent > 0, "{variable}");
        assert_eq!(way.cancels(), sent, "{variable}");
    }))
    .await;
}
