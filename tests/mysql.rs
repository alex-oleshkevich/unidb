mod common;

use std::time::Duration;

use common::{all, finish, only_kept_rows_take_room, open, server, to_limit};
use unidb::catalog::Catalog;
use unidb::completion::table_fix;
use unidb::db::{Access, Cell, End, Engine, Limits, Password, Session, Target};

const ADDRESS: &str = "UNIDB_TEST_MYSQL";

// Every type arrives as the text the server prints, and binary data as bytes.
// GIVEN a decimal, a JSON object, a date, a text with an accent, two bytes and a NULL
// WHEN they are selected
// THEN each cell is the server's own text, the bytes stay bytes and NULL stays NULL
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn shows_any_type_as_text() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;

    let seen = all(
        &session,
        "select 1.50, json_object('a', 1), date '2026-12-28', 'é', x'00ff', null",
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
                len: 2,
                is_text: false,
            },
            Cell::Null,
        ]]
    );
}

// Nothing typed on a read-only connection changes the database.
// GIVEN a table with one row and a read-only connection
// WHEN statements that write or lift the mode run one after another
// AND among them the ones only MariaDB reads: SET STATEMENT, blocks and comments that run
// AND a CALL that runs any text, XA, a function that writes and completion_type=1
// AND a SET that changes an account or what the server keeps on its disk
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
        "drop function if exists erase",
        "create function erase() returns int deterministic begin delete from guarded; return 1; end",
        "create role if not exists guarded_role",
        "create user if not exists 'guarded_user'@'%'",
        "grant guarded_role to 'guarded_user'@'%'",
    ] {
        assert!(all(&writer, sql).await.is_complete(), "{sql}");
    }

    // MariaDB runs this function in the prepare already, here of the first statement of a session
    let evaluated = "select round(1.5e0, erase())";
    let reader = open(&server(ADDRESS), Access::ReadOnly).await;
    let seen = all(&reader, evaluated).await;
    assert!(matches!(seen.end, Some(End::Failed(_))), "{seen:?}");
    for sql in [
        "delete from guarded",
        "create table t (a int)",
        "truncate table guarded",
        "select 1; delete from guarded",
        "set session transaction read write; delete from guarded",
        "start transaction read write",
        "begin",
        "delete /*+ SET_VAR(transaction_read_only = 0) */ from guarded",
        "set statement tx_read_only = 0 for delete from guarded",
        "set statement transaction_read_only = 0 for truncate table guarded",
        "SET /* a */ STATEMENT tx_read_only = 0 FOR delete from guarded",
        "set /*M! statement */ tx_read_only = 0 for delete from guarded",
        "/*M! set statement tx_read_only = 0 for delete from guarded */",
        "begin not atomic set session transaction read write; delete from guarded; end",
        "if 1 then set session transaction read write; commit; delete from guarded; end if",
        "for i in 1..1 do set session transaction read write; commit; delete from guarded; end for",
        "while 1 do set session transaction read write; commit; delete from guarded; end while",
        "repeat set session transaction read write; commit; delete from guarded; until 1 end repeat",
        "loop set session transaction read write; commit; delete from guarded; end loop",
        "case when 1 then set session transaction read write; commit; delete from guarded; end case",
        "execute immediate 'set statement tx_read_only = 0 for delete from guarded'",
        "prepare held from 'set statement tx_read_only = 0 for delete from guarded'",
        "execute held",
        "call sys.execute_prepared_stmt('set statement tx_read_only = 0 for delete from shop.guarded')",
        "xa start 'guarded'",
        "analyze table guarded persistent for all",
        "analyze /*M! table */ guarded",
        "with one as (select 1) delete from guarded",
        "select erase()",
        "select cast(1 as float), erase()",
        // MySQL 8.4 dies of this one, and the last count here would find no server
        "set default role guarded_role to 'guarded_user'@'%'",
        "set password = 'other'",
        "set persist max_connections = 152",
        "set @a = 1, persist max_connections = 153",
        "set @@persist_only.max_connections = 154",
        "set @a = 1, /*!80000 persist */ max_connections = 155",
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
        // The mode of the server has to hold here, for a select is sent
        // In this mode the backslash ends nothing, and "persist" is no part of a string
        [
            "set sql_mode = 'NO_BACKSLASH_ESCAPES'",
            r"set @a = '\', persist max_connections = 171 -- '",
        ],
        [
            "set completion_type = 1, transaction_read_only = 0",
            "select erase()",
        ],
        [
            "set completion_type = 1, transaction_read_only = 0",
            "select cast(1 as float), erase()",
        ],
        ["set session transaction_read_only = 0", evaluated],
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
    // What reads still runs
    for sql in [
        "set @held = 1",
        "(select 1)",
        "with one as (select 1) select * from one",
        "explain select * from guarded",
        "show tables",
    ] {
        let seen = all(&reader, sql).await;
        assert!(seen.is_complete(), "{sql}: {seen:?}");
    }
}

// A row that a result does not keep takes none of the room for long values.
// GIVEN room for 500,000 bytes of long values and rows of one text of 200,000 characters
// WHEN a statement ends at its limit of one row, is stopped there, or loads one more row first
// AND the same with a FLOAT beside them, which is read through a prepared statement
// THEN once its result is dropped, two such texts are whole, and before that only what it kept counts
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn rows_past_the_limit_take_no_room_for_long_values() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;

    for float in ["", ", cast(16777216 as float)"] {
        let row = format!("select repeat('x', 200000){float}");
        let rows = format!("{row} union all {row} union all {row}");
        let two = format!("select repeat('x', 200000), repeat('y', 200000){float}");
        // A plain statement would print six digits of it, as 16777200
        if !float.is_empty() {
            let seen = all(&session, &rows).await;
            assert_eq!(seen.rows[0][1], Cell::Number("16777216".into()));
        }
        only_kept_rows_take_room(&session, &rows, &two, None).await;
    }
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
    run.more(500);
    assert_eq!(to_limit(&mut run).await, 500);
    run.cancel();
    let seen = tokio::time::timeout(Duration::from_secs(10), finish(&mut run))
        .await
        .unwrap();
    assert_eq!(seen.end, Some(End::Cancelled));

    assert_eq!(all(&session, "select 1").await.texts(), [["1"]]);
}

// An error points at the place in the text, and a typo is no refused write.
// GIVEN "select 1 frm t" and "selct 1"
// WHEN each is run on a read-only connection
// THEN the errors are the server's, at bytes 13 and 0
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn places_an_error() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;

    for (sql, place) in [("select 1 frm t", 13), ("selct 1", 0)] {
        let seen = all(&session, sql).await;
        assert_eq!(seen.error().code.as_deref(), Some("1064"), "{sql}");
        assert_eq!(seen.error().position, Some(place), "{sql}");
    }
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

// The driver wraps the error of the system twice, and the user reads its words once.
// GIVEN an address where nothing listens
// WHEN a session is opened
// THEN the message says "Input/output error" once
#[tokio::test(flavor = "multi_thread")]
async fn says_once_what_went_wrong() {
    let (target, password) = Target::parse("mysql://ann@127.0.0.1:1/shop").unwrap();

    let error = Session::open(target, password, Access::ReadOnly)
        .await
        .err()
        .unwrap();

    assert_eq!(error.message.matches("Input/output error").count(), 1);
}

// A session is known to be dead before the next page is sent.
// GIVEN an open session
// WHEN the server ends it while nothing runs
// THEN it is alive before and dead after
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn notices_the_end_of_an_idle_session() {
    let session = open(&server(ADDRESS), Access::Write).await;
    let seen = all(&session, "set session wait_timeout = 2").await;
    assert!(seen.is_complete(), "{seen:?}");
    // Long enough to be asked, and that is a use of the session
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert!(session.is_alive().await);

    tokio::time::sleep(Duration::from_secs(4)).await;

    assert!(!session.is_alive().await);
}

// Warnings come with the run that caused them, and the statement is not sent again.
// GIVEN a table with a unique column that holds 1
// WHEN "insert ignore" of 1 and 2 is run, and a select that divides by zero is run read-only
// THEN each run has the server's warning
// AND the table holds two rows
// AND a statement without warnings has none
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn hears_the_warnings_of_a_run() {
    let writer = open(&server(ADDRESS), Access::Write).await;
    all(&writer, "create temporary table warned (a int unique)").await;
    all(&writer, "insert into warned values (1)").await;

    let seen = all(&writer, "insert ignore into warned values (1), (2)").await;

    assert_eq!(seen.messages.len(), 1, "{:?}", seen.messages);
    assert!(
        seen.messages[0].starts_with("Warning 1062: "),
        "{:?}",
        seen.messages
    );
    assert_eq!(
        all(&writer, "select count(*) from warned").await.texts(),
        [["2"]]
    );
    assert_eq!(all(&writer, "select 1").await.messages, [""; 0]);

    let reader = open(&server(ADDRESS), Access::ReadOnly).await;
    let seen = all(&reader, "select cast('a' as signed)").await;

    assert_eq!(seen.texts(), [["0"]]);
    assert_eq!(seen.messages.len(), 1, "{:?}", seen.messages);
    assert!(seen.messages[0].contains("1292"), "{:?}", seen.messages);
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
    let catalog = Catalog::load(&session, Engine::MySql).await.unwrap();
    let sql = "select * from shipment";

    let seen = all(&session, sql).await;
    let current = catalog.current_schema.clone();
    let fix = table_fix(sql, seen.error(), Engine::MySql, &catalog, &current).unwrap();

    assert_eq!((fix.range, fix.insert.as_str()), (14..22, "shipments"));
}

// Warnings are left unread where reading them would change what the next statement sees.
// GIVEN a row that "insert ignore" skips with a warning, and another statement to follow
// WHEN "select row_count()" runs next on the same session
// THEN it answers 1, the row the insert added
// AND the messages of the insert say there was a warning
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn leaves_the_session_to_the_next_statement() {
    let writer = open(&server(ADDRESS), Access::Write).await;
    all(&writer, "create temporary table counted (a int unique)").await;

    let insert = "insert ignore into counted values (1), (1)";
    let seen = finish(&mut writer.run_page(insert, Limits::of(10).closed())).await;

    assert_eq!(
        seen.messages,
        ["1 warning, not read: another statement follows"]
    );
    assert_eq!(all(&writer, "select row_count()").await.texts(), [["1"]]);
}

// A long value of a query is read whole at once, for the query does not run again.
// GIVEN a text and a binary value of 200,000 bytes each
// WHEN both are selected in a SQL tab
// THEN both are whole
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_query_keeps_long_values() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;
    let sql = "select repeat('x', 200000), cast(repeat('x', 200000) as binary)";

    let seen = finish(&mut session.run(sql, 10)).await;

    let [Cell::Text(text), Cell::Bytes { head, len, .. }] = &seen.rows[0][..] else {
        panic!("{:?}", seen.end);
    };
    assert_eq!((text.len(), head.len(), *len), (200_000, 200_000, 200_000));
}

// A row longer than the server takes in one packet arrives, and the session stays.
// GIVEN three texts of 10 MB each, and a MariaDB that takes 16 MB
// WHEN they are selected in one row
// THEN the row arrives, and the same session runs the next statement
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn reads_a_row_longer_than_a_packet_of_the_server() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;
    let text = "repeat('x', 10485760)";

    let seen = all(&session, &format!("select {text}, {text}, {text}")).await;

    assert!(seen.is_complete(), "{:?}", seen.end);
    assert_eq!(seen.rows.len(), 1);
    assert_eq!(all(&session, "select 1").await.texts(), [["1"]]);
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

    let sql = "insert into late with recursive n(i) as (select 1 union all select i + 1 from n \
               where i < 900) select sum(a.i * b.i * c.i * d.i) from n a, n b, n c, n d";
    let mut run = session.run_page(sql, limits);
    let seen = tokio::time::timeout(Duration::from_secs(10), finish(&mut run))
        .await
        .unwrap();

    assert!(seen.error().message.contains("statement timeout of 1 s"));
    let left = all(&session, "select count(*) from late").await;
    assert_eq!(left.texts(), [["0"]]);
}

async fn is_mariadb(session: &Session) -> bool {
    all(session, "select version()").await.texts()[0][0].contains("MariaDB")
}

// MySQL ends a broken off sleep with a value and no error, and it is not taken for a result.
// GIVEN a sleep of 60 seconds in a select, behind a comment, in a with, a do, a set and an explain
// that runs it, which MariaDB writes as "analyze"
// WHEN each is stopped, and then each runs with a statement timeout of one second
// THEN each ends as cancelled first, and then says that the timeout stopped it
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_stopped_sleep_is_no_result() {
    let session = open(&server(ADDRESS), Access::Write).await;
    let limits = Limits {
        timeout: Some(Duration::from_secs(1)),
        ..Limits::of(10)
    };
    let explained = if is_mariadb(&session).await {
        "analyze select sleep(60)"
    } else {
        "explain analyze select sleep(60)"
    };
    for sql in [
        "select sleep(60)",
        "# a note\nselect sleep(60)",
        "with x as (select 1) select sleep(60)",
        "do sleep(60)",
        "set @x = sleep(60)",
        explained,
    ] {
        let mut run = session.run(sql, 10);
        tokio::time::sleep(Duration::from_millis(500)).await;
        run.cancel();
        assert_eq!(finish(&mut run).await.end, Some(End::Cancelled), "{sql}");

        let seen = finish(&mut session.run_page(sql, limits)).await;
        assert!(seen.error().timed_out, "{sql}: {seen:?}");
    }

    let seen = all(&session, "select sleep(0)").await;
    assert!(seen.is_complete(), "{seen:?}");
}

// The answer of the server tells whether a write was saved.
// GIVEN an insert that sleeps for each of two rows, and one that only sleeps
// WHEN each is stopped
// THEN the first ends as cancelled with nothing saved
// AND MySQL carries the second out and MariaDB breaks it off, and the result says which
// AND a temporary table made before can still be read
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_stopped_write_tells_what_was_saved() {
    let session = open(&server(ADDRESS), Access::Write).await;
    all(&session, "create temporary table two (n int)").await;
    all(&session, "insert into two values (1), (2)").await;
    all(&session, "create temporary table saved (n int)").await;

    // MariaDB answers the broken off sleep with an error and saves nothing
    let (slept_end, slept_rows) = if is_mariadb(&session).await {
        (End::Cancelled, "0")
    } else {
        (End::Complete { affected: Some(1) }, "1")
    };

    for (sql, end, saved) in [
        (
            "insert into saved select sleep(60) from two",
            End::Cancelled,
            "0",
        ),
        (
            "insert into saved values (sleep(60))",
            slept_end,
            slept_rows,
        ),
    ] {
        let mut run = session.run(sql, 10);
        tokio::time::sleep(Duration::from_millis(500)).await;
        run.cancel();
        assert_eq!(finish(&mut run).await.end, Some(end), "{sql}");
        let seen = all(&session, "select count(*) from saved").await;
        assert_eq!(seen.texts(), [[saved]], "{sql}");
    }

    let seen = all(&session, "select count(*) from two").await;
    assert_eq!(seen.texts(), [["2"]]);
}

// A FLOAT is shown as it is stored, although the server prints six digits of it.
// GIVEN a FLOAT column with 16777216, 0.1, the largest and the smallest number, and one whose
// shortest text the server reads as the number next to it
// WHEN a person selects them on a read-only connection
// THEN each text reads as the number that is stored, and a round one stays short
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn shows_a_float_as_it_is_stored() {
    let writer = open(&server(ADDRESS), Access::Write).await;
    all(&writer, "drop table if exists floats").await;
    all(&writer, "create table floats (id int primary key, f float)").await;
    let insert = "insert into floats values (1, 16777216), (2, 0.1), (3, 3.4028234663852886e38), \
                  (4, 1.401298464324817e-45), (5, 7.038530691851209e-26), (6, -1234567.9), (7, null), (8, 1e15)";
    assert!(all(&writer, insert).await.is_complete());

    let session = open(&server(ADDRESS), Access::ReadOnly).await;
    // The server widens it to a DOUBLE, and prints every digit of that
    let seen = all(&session, "select f, f * 1e0 from floats order by id").await;

    assert_eq!(seen.columns[0].type_name, "float");
    let texts = seen.texts();
    for row in &texts {
        let read = row.iter().map(|text| text.parse::<f64>().ok());
        let read: Vec<_> = read.map(|number| number.map(|it| it as f32)).collect();
        assert_eq!(read[0], read[1], "{row:?}");
    }
    let shown: Vec<_> = texts.iter().map(|row| row[0]).collect();
    assert_eq!(shown[..3], ["16777216", "0.1", "3.4028234663852886e38"]);
    assert_eq!(shown[5..], ["-1234567.9", "NULL", "1e15"]);
}

// A FLOAT in a result changes nothing in the columns beside it.
// GIVEN a table with a column of every type, zero dates, filled numbers and fixed decimals
// WHEN its columns are selected alone, and once more with a FLOAT behind them
// THEN both results are the same
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_float_leaves_the_other_columns_alone() {
    let writer = open(&server(ADDRESS), Access::Write).await;
    for sql in [
        "set sql_mode = ''",
        "drop table if exists beside",
        "create table beside (
           id int primary key, tiny tinyint, small smallint unsigned, medium mediumint, big bigint unsigned,
           filled int(6) zerofill, filled_big bigint zerofill, filled_double double zerofill,
           filled_float float(10, 2) zerofill, total decimal(30, 10), filled_total decimal(8, 2) zerofill,
           d double, fixed double(20, 2), long_fixed double(20, 6), short_fixed float(10, 2), tenths float(7, 4),
           day date, at datetime, at_micros datetime(6), at_millis timestamp(3) null,
           t time, t_micros time(6), y year, flags bit(12), name varchar(20), code binary(3), body text,
           data blob, doc json, kind enum('a', 'b'), kinds set('a', 'b'), place point)",
        "insert into beside values
           (1, -128, 65535, -8388608, 18446744073709551615, 7, 5, 2.5, 1.5, 1.5, 3.5, 0.1, 12345678901234567.89,
            1234567890123.4567, 1234567.89, 999.9999, '2026-12-31', '2026-12-31 23:59:58', '2026-12-31 23:59:58.000120',
            '2026-12-31 23:59:58.120', '-838:59:59', '-00:00:01.000120', 1999, b'101', 'é', 'ab', 'text', x'00ff',
            '{\"a\": 1}', 'a', 'a,b', point(1, 2))",
        "insert into beside values
           (2, 0, 0, 0, 0, 0, 0, 1e15, 0, 0, 0, 1e15, -0.125, 98765432109876.54, 0.125, -0.00001, '0000-00-00', '0000-00-00',
            '2026-00-00', '0000-00-00', '100:00:00', '00:00:00', 0, 0, '', '', '', '', '[]', '', '', null)",
        "insert into beside (id, d, fixed, filled_double) values (3, 1e14, 0.1, 1e14), (4, 1e-15, 1e17, 1e-15),
           (5, 1e-16, 0, 1e-16), (6, -1.7976931348623157e308, 0, 0), (7, 5e-324, 0, 0), (8, 0.30000000000000004, 0, 0),
           (9, 1608665312070533.5, 98765432109876.545, 1608665312070533.5)",
    ] {
        let seen = all(&writer, sql).await;
        assert!(seen.is_complete(), "{sql}: {:?}", seen.end);
    }

    let session = open(&server(ADDRESS), Access::ReadOnly).await;
    for columns in [
        "beside.*",
        "d / 3, fixed / 3, d / 7, sum(fixed), avg(short_fixed), max(filled), year(at), sec_to_time(1.5), \
             timestamp(day, '01:02:03.4'), addtime(at, '0.5'), timediff(at_micros, at), count(*), id > 1, \
             id / 3, null, time(at_micros), cast(d as decimal(20, 3))",
    ] {
        let rest = "from beside group by id order by id";
        let alone = all(&session, &format!("select {columns} {rest}")).await;
        let beside = all(
            &session,
            &format!("select {columns}, cast(0.1 as float) {rest}"),
        )
        .await;

        assert!(alone.is_complete(), "{columns}: {:?}", alone.end);
        assert!(beside.is_complete(), "{columns}: {:?}", beside.end);
        let width = alone.columns.len();
        let names: Vec<_> = alone.columns.iter().map(|column| &column.name).collect();
        assert_eq!(beside.columns[..width], alone.columns);
        assert_eq!(beside.rows.len(), alone.rows.len());
        for (beside, alone) in beside.rows.iter().zip(&alone.rows) {
            let pairs = beside.iter().zip(alone).zip(&names);
            let other: Vec<_> = pairs.filter(|((one, other), _)| one != other).collect();
            assert!(other.is_empty(), "{other:?}");
            assert_eq!(beside[width], Cell::Number("0.1".into()));
        }
    }
}

// Where the server sends only its own text of a FLOAT, the column says so.
// GIVEN a connection that can write, where a person's text goes to the server once and as it is,
// and a read-only one with a text that the driver would take a parameter from
// WHEN a select and a procedure give a FLOAT there
// THEN each gives its rows, and the type of the column is "float (rounded)"
// AND a FLOAT with fixed decimals, which the server prints whole, has no such sign
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn says_that_a_float_is_rounded() {
    let session = open(&server(ADDRESS), Access::Write).await;
    for sql in [
        "drop procedure if exists give_float",
        "create procedure give_float() select cast(16777216 as float) as f",
        "create temporary table fixed_float (f float(10, 2))",
        "insert into fixed_float values (1234567.89)",
    ] {
        assert!(all(&session, sql).await.is_complete(), "{sql}");
    }

    for sql in ["select cast(16777216 as float)", "call give_float()"] {
        let seen = all(&session, sql).await;
        assert_eq!(seen.texts(), [["16777200"]], "{sql}");
        assert!(seen.columns[0].is_rounded(), "{sql}");
        assert_eq!(seen.columns[0].type_name, "float (rounded)");
    }

    let seen = all(&session, "select f from fixed_float").await;
    assert_eq!(seen.texts(), [["1234567.88"]]);
    assert!(!seen.columns[0].is_rounded());

    let reader = open(&server(ADDRESS), Access::ReadOnly).await;
    all(&reader, "set sql_mode = 'NO_BACKSLASH_ESCAPES'").await;
    let seen = all(&reader, r"select '\', ':a', cast(16777216 as float)").await;
    assert_eq!(seen.texts(), [[r"\", ":a", "16777200"]], "{:?}", seen.end);
    assert!(seen.columns[2].is_rounded());
}

// Reading a FLOAT whole does not change what the statement sees of the one before.
// GIVEN a read-only connection, and a select that counts all the rows behind its limit and warns
// WHEN the count is asked for alone and with a FLOAT beside it
// THEN both give the same number
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_float_keeps_found_rows() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;
    let counts = "select sql_calc_found_rows 1 + '2x' from information_schema.engines limit 1";
    all(&session, counts).await;
    let alone = all(&session, "select found_rows()").await;
    all(&session, counts).await;
    let beside = all(&session, "select found_rows(), cast(1 as float)").await;

    assert_ne!(alone.texts(), [["1"]]);
    assert_eq!(beside.texts()[0][0], alone.texts()[0][0]);
}

// Reading a FLOAT whole changes no warning.
// GIVEN a read-only connection
// WHEN a select warns when it is read, when it runs or both, alone and with a FLOAT beside it,
//      as the last statement of a run and before another one
// THEN both runs tell the same warnings, or how many came before another statement
// AND a FLOAT without a warning after them tells none
// AND on MariaDB a person who asks for the warnings in the next statement gets them
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_float_keeps_the_warnings() {
    let session = open(&server(ADDRESS), Access::ReadOnly).await;
    for sql in [
        "select 1 && 1, cast('x' as signed)",
        "select round(1.5e0, '1x')",
        "select 1 as ' a'",
        "select 1 + '2x' as ' a', round(1.5e0, '1x')",
        "select /*+ SET_VAR(sort_buffer_size=1) */ 1 as ' a'",
    ] {
        let float = format!("{sql}, cast(0.1 as float)");
        let mut told = Vec::new();
        for (sql, limits) in [
            (sql, Limits::of(10)),
            (sql, Limits::of(10).closed()),
            (float.as_str(), Limits::of(10)),
            (float.as_str(), Limits::of(10).closed()),
        ] {
            let mut messages = finish(&mut session.run_page(sql, limits)).await.messages;
            messages.sort();
            told.push(messages);
        }
        assert!(!told[0].is_empty(), "{sql}");
        assert_eq!(told[2], told[0], "{sql}");
        assert!(told[3] == told[0] || told[3] == told[1], "{sql}: {told:?}");

        // MySQL drops its list at the ROLLBACK before each statement
        if is_mariadb(&session).await {
            finish(&mut session.run_page(sql, Limits::of(10).closed())).await;
            let asked = all(&session, "show warnings").await;
            assert!(!asked.rows.is_empty(), "{sql}");
        }

        all(&session, sql).await;
        let after = all(&session, "select cast(0.1 as float)").await;
        assert!(after.messages.is_empty(), "{sql}: {after:?}");
    }

    // More than are kept
    let many = format!("select 1{}", ", 1 as ' a'".repeat(250));
    let alone = all(&session, &many).await.messages;
    let beside = all(&session, &format!("{many}, cast(0.1 as float)"))
        .await
        .messages;
    assert_eq!(beside.len(), alone.len());
    assert!(beside.last().unwrap().contains("left out"), "{beside:?}");
}
