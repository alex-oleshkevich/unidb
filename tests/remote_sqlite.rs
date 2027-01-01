mod common;

use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::ssh::{self, Lab, quoted};
use common::{Seen, all, finish, only_kept_rows_take_room, to_limit};
use rusqlite::Connection;
use tempfile::TempDir;
use tokio::sync::watch;
use unidb::catalog::Catalog;
use unidb::db::{
    Access, CopyProgress, DbError, End, Engine, Session, Target, copy_remote, remote_folder,
};
use unidb::ssh::{SignIn, Tunnel};

const PATIENCE: Duration = Duration::from_secs(20);
const SHOP: &str = "
    create table orders (id integer primary key, total numeric, note text, scan blob);
    insert into orders values (1, 9.5, null, x'00ff'), (2, 9223372036854775807, 'é', null);
    create view big as select id, total from orders where total > 100;
    create table codes (code text primary key, name varchar(20)) without rowid;
    insert into codes values ('a', cast(x'636166e9' as text));";
const COUNT_FOREVER: &str =
    "with recursive n(i) as (select 1 union all select i + 1 from n) select count(*) from n";

fn made(script: &str) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("made.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch(script)
        .unwrap();

    (dir, path)
}

// A folder of its own on the server, which every user there may write
fn folder(lab: &Lab, host: &str) -> String {
    let made = lab.there(host, "d=$(mktemp -d); chmod 777 $d; echo $d", b"");

    made.trim().to_string()
}

fn put(lab: &Lab, host: &str, path: &str, bytes: &[u8]) {
    let path = quoted(path);
    lab.there(host, &format!("cat > {path}; chmod 666 {path}"), bytes);
}

fn put_shop(lab: &Lab, host: &str) -> String {
    let path = format!("{}/shop.db", folder(lab, host));
    put(lab, host, &path, &fs::read(made(SHOP).1).unwrap());

    path
}

async fn reach(lab: &Lab, host: &str) -> Tunnel {
    let link = lab.link(host, SignIn::Agent, None, None);

    lab.open(&link).await.unwrap()
}

async fn open(tunnel: &Tunnel, path: &str, access: Access) -> Result<Session, DbError> {
    let target = Target::Sqlite(path.into());

    Session::open_in(target, None, access, None, Some(tunnel.clone())).await
}

fn refused(result: Result<Session, DbError>) -> DbError {
    result.err().expect("it opened")
}

async fn copy(tunnel: &Tunnel, path: &str, to: &Path) -> Result<(), DbError> {
    let progress = watch::Sender::new(CopyProgress::default());

    copy_remote(tunnel, Path::new(path), to, &progress).await
}

fn local(path: &Path, sql: &str) -> String {
    let conn = Connection::open(path).unwrap();
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

async fn wait_until(what: &str, mut is_done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !is_done() {
        assert!(started.elapsed() < PATIENCE, "{what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// The processes there that have the file open
fn holders(lab: &Lab, host: &str, path: &str) -> usize {
    let path = quoted(path);
    let script = format!(
        "for p in /proc/[0-9]*; do ls -l $p/fd 2>/dev/null | grep -qF -- {path} && echo; done | wc -l"
    );

    lab.there(host, &script, b"").trim().parse().unwrap()
}

// A row that a result does not keep takes none of the room for long values.
// GIVEN a file on a server, and room for 500,000 bytes of long values
// WHEN a statement ends at its limit of one row, is stopped there, or loads one more row first
// AND a write returns such rows past its limit
// THEN once its result is dropped, two such texts are whole, and before that only what it kept counts
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn rows_past_the_limit_take_no_room_for_long_values() {
    let lab = Lab::new();
    let tunnel = reach(&lab, &lab.inner).await;
    let path = put_shop(&lab, &lab.inner);
    let session = open(&tunnel, &path, Access::Write).await.unwrap();
    let rows = "with recursive n(i) as (select 1 union all select i + 1 from n where i < 3)
                select printf('%.200000c', 'x') from n";
    let two = "select printf('%.200000c', 'x'), printf('%.200000c', 'y')";
    let write = format!("insert into orders (note) {rows} returning note");

    only_kept_rows_take_room(&session, rows, two, Some(&write)).await;
}

// A file opens over every way to sign in, whatever the shell of the user is and says first.
// GIVEN users with sh, fish and tcsh, where the last two greet, and a host behind a jump host
// WHEN the file is opened with a key, a passphrase and a password
// THEN its tables, columns and rows are there
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn opens_a_file_each_way() {
    let lab = Lab::new();
    let locked = SignIn::Key(lab.key("locked"));
    for host in [&lab.bastion, &lab.inner] {
        let path = put_shop(&lab, host);
        for (user, sign_in, secret) in [
            ("deploy", SignIn::Agent, None),
            ("fish", SignIn::Agent, None),
            ("tcsh", SignIn::Password, Some("test")),
            ("deploy", locked.clone(), Some("locked")),
        ] {
            let case = format!("{user}@{host} {sign_in:?}");
            let link = lab.link(&format!("{user}@{host}"), sign_in, secret, None);
            let tunnel = lab.open(&link).await.unwrap();
            let session = open(&tunnel, &path, Access::ReadOnly).await.expect(&case);

            let catalog = Catalog::load(&session, Engine::Sqlite).await.unwrap();
            let names: Vec<_> = catalog.tables.iter().map(|table| &table.name).collect();
            assert_eq!(names, ["big", "codes", "orders"], "{case}");
            let seen = all(&session, "select count(*) from orders").await;
            assert_eq!(seen.texts(), [["2"]], "{case}");
        }
    }
}

// The file looks the same from here and from there.
// GIVEN one database opened as a local file and on the server
// WHEN reads, writes and mistakes run on both
// THEN the columns, their types, the cells, the counts and the errors with their place are equal
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn answers_like_a_local_file() {
    let lab = Lab::new();
    let (_dir, here) = made(SHOP);
    let there = format!("{}/shop.db", folder(&lab, &lab.bastion));
    put(&lab, &lab.bastion, &there, &fs::read(&here).unwrap());
    let tunnel = reach(&lab, &lab.bastion).await;
    let there = open(&tunnel, &there, Access::Write).await.unwrap();
    let here = Session::open(Target::Sqlite(here), None, Access::Write)
        .await
        .unwrap();

    let mut others = Vec::new();
    for sql in [
        "select * from orders order by id",
        "select * from big",
        "select * from codes",
        "select 9223372036854775807, -9223372036854775808, 0.1, 1e16, 1e300, -0.0, 9e999, null",
        "select '', x'', cast(x'00' as text), 'a' || char(0) || 'b', '🦀'",
        "select printf('%.100000c', 'x'), zeroblob(100000), replace(hex(zeroblob(9000)), '0', 'é')",
        "select cast(zeroblob(100000) || x'ff' as text)",
        "select id from orders where 0",
        "select totl from orders",
        "select * from orders whre id = 1",
        "select * from nowhere",
        "create table more (day date, sum decimal(10, 2))",
        "insert into more values ('2026-12-31', 1.50), ('2027-01-01', 2)",
        "select * from more",
        "update more set sum = 3 where day > '2027'",
        "insert into more values ('x', 1) returning *",
        "insert into codes values ('a', 'again')",
        "delete from more",
        "pragma table_info(orders)",
        "explain query plan select * from orders",
        "alter table more add column extra text",
        "select * from more",
        "drop table more",
        "create temp table more (sum decimal(4, 1), \"price [usd]\" money, \"a \"\"b\"\"\" int)",
        "select * from more",
        "select mroe from more",
        "drop table more",
        "begin",
        "create table more (n integer)",
        "select n from more",
        "rollback",
        "create table more (n date)",
        "select n from more",
        "create view \"odd name\" as select n as m from more",
        "select m, total, orders.rowid from \"odd name\", orders",
        "drop view \"odd name\"",
        "drop table more",
        "begin",
        "delete from orders",
        "rollback",
        "select count(*) from orders",
    ] {
        let (here, there) = (all(&here, sql).await, all(&there, sql).await);
        if format!("{there:?}") != format!("{here:?}") {
            others.push((sql, there, here));
        }
    }

    assert!(others.is_empty(), "{others:#?}");
    // Each says it in the words of its library
    for session in [&here, &there] {
        assert!(
            !all(session, "select 1; select 2")
                .await
                .error()
                .connection_lost
        );
    }
    let here = Catalog::load(&here, Engine::Sqlite).await.unwrap();
    let there = Catalog::load(&there, Engine::Sqlite).await.unwrap();
    assert_eq!(format!("{there:?}"), format!("{here:?}"));
}

// Nothing typed on a read-only connection changes a file of the server.
// GIVEN a file that the user there may write, opened read-only
// WHEN each statement that writes, attaches a file or lifts the mode is run
// THEN every one is refused, the file has the same bytes and nothing new is beside it
// AND the same delete works when writing is allowed
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn read_only_refuses_every_way_to_write() {
    let lab = Lab::new();
    let host = &lab.bastion;
    let path = put_shop(&lab, host);
    let other = path.replace("shop.db", "other.db");
    let state = format!("cd {}; ls; cksum shop.db", path.replace("/shop.db", ""));
    let before = lab.there(host, &state, b"");
    let tunnel = reach(&lab, host).await;
    let session = open(&tunnel, &path, Access::ReadOnly).await.unwrap();

    for sql in [
        "delete from orders",
        "/* select */ delete from orders",
        "with gone as (select 1) delete from orders",
        "delete from orders returning id",
        "drop table orders",
        "create table t (a)",
        &format!("attach '{other}' as other"),
        &format!("attach '{other}' || '' as other"),
        &format!("attach 'file:{path}?mode=rwc' as other"),
        &format!("vacuum into '{other}'"),
        "vacuum",
        "pragma query_only = off",
        "pragma journal_mode = wal",
        "pragma user_version = 7",
        "pragma writable_schema(1)",
        "pragma hard_heap_limit = 200000",
        "select 1; delete from orders",
        &format!("select writefile('{other}', 'x')"),
        "select load_extension('/tmp/x')",
        "select fts3_tokenizer('x', x'00')",
    ] {
        // Twice, for Python keeps what it has prepared
        for _ in 0..2 {
            let seen = all(&session, sql).await;
            assert!(matches!(seen.end, Some(End::Failed(_))), "{sql}: {seen:?}");
        }
    }
    assert_eq!(lab.there(host, &state, b""), before);
    // It would hold for the whole program, and preparing it is enough
    let here = Connection::open_in_memory().unwrap();
    let limit: i64 = here
        .query_row("pragma hard_heap_limit", [], |row| row.get(0))
        .unwrap();
    assert_eq!(limit, 0);
    drop(session);

    let session = open(&tunnel, &path, Access::Write).await.unwrap();
    let seen = all(&session, "delete from orders").await;
    assert_eq!(seen.end, Some(End::Complete { affected: Some(2) }));
}

// Stop reaches a query that says nothing, and only that one.
// GIVEN a count that never ends, and a list that never ends
// WHEN each is stopped
// THEN each ends as cancelled within two seconds, and the same session runs the next query
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn stop_reaches_the_server() {
    let lab = Lab::new();
    let path = put_shop(&lab, &lab.bastion);
    let tunnel = reach(&lab, &lab.bastion).await;
    let session = open(&tunnel, &path, Access::ReadOnly).await.unwrap();

    let mut run = session.run(COUNT_FOREVER, 10);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let stopped = Instant::now();
    run.cancel();
    assert_eq!(finish(&mut run).await.end, Some(End::Cancelled));
    assert!(stopped.elapsed() < Duration::from_secs(2));

    let list = COUNT_FOREVER.replace("count(*)", "i");
    let mut run = session.run(&list, 500);
    assert_eq!(to_limit(&mut run).await, 500);
    run.more(70);
    assert_eq!(to_limit(&mut run).await, 70);
    run.cancel();
    assert_eq!(finish(&mut run).await.end, Some(End::Cancelled));

    for _ in 0..200 {
        let seen = all(&session, "select count(*) from orders").await;
        assert_eq!(seen.texts(), [["2"]]);
    }
}

// A path is a name and never a command, a pattern or an address of SQLite.
// GIVEN files whose names hold quotes, spaces, a line break and the signs of a shell
// WHEN each is opened, and copied from a host without python3, with fish as the shell too
// THEN each is the right file, and nothing in its name has run
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_path_runs_nothing() {
    let lab = Lab::new();
    let names = [
        "it's a \"shop\".db",
        "$(touch pwned) `touch pwned`.db",
        "a; touch pwned; & touch pwned | touch pwned.db",
        "-rf.db",
        "*.db",
        "two\nlines\n",
        "file?mode=rwc&vfs=x#y%41%00.db",
        "\\back\\slash\\.db",
        "~",
        "é 🦀 !!.db",
    ];
    let out = tempfile::tempdir().unwrap();
    for host in [&lab.bastion, &lab.plain] {
        let dir = folder(&lab, host);
        for (number, name) in names.iter().enumerate() {
            let script = format!("create table t (a); insert into t values ('{number}')");
            let bytes = fs::read(made(&script).1).unwrap();
            put(&lab, host, &format!("{dir}/{name}"), &bytes);
        }
        for user in ["deploy", "fish"] {
            let tunnel = reach(&lab, &format!("{user}@{host}")).await;
            for (number, name) in names.iter().enumerate() {
                let path = format!("{dir}/{name}");
                if host == &lab.bastion {
                    let session = open(&tunnel, &path, Access::ReadOnly).await.unwrap();
                    let seen = all(&session, "select a from t").await;
                    assert_eq!(seen.texts(), [[number.to_string()]], "{path:?}");
                }
                let to = out.path().join("copy.db");
                copy(&tunnel, &path, &to).await.unwrap();
                assert_eq!(local(&to, "select a from t"), number.to_string());
            }
        }
        let found = lab.there(
            host,
            "find / -name '*pwned' -type f 2>/dev/null || true",
            b"",
        );
        assert_eq!(found, "");
    }
}

// A server can answer anything.
// GIVEN a user whose python3 is a script of somebody else
// WHEN it greets without end, sends lengths, texts and names that are not true, or is silent
// THEN each is an error in time, short and without control characters
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_hostile_server_gets_an_error() {
    let lab = Lab::new();
    let host = format!("liar@{}", lab.bastion);
    let tunnel = reach(&lab, &host).await;
    let is = |script: &str| {
        let script = format!("#!/bin/sh\n{script}\n");
        let place = "cat > bin/new; chmod +x bin/new; mv bin/new bin/python3";
        lab.there(&host, place, script.as_bytes());
    };
    let message = |json: &str| {
        let len: String = (json.len() as u32)
            .to_be_bytes()
            .iter()
            .map(|byte| format!("\\{byte:03o}"))
            .collect();
        format!("printf 'J{len}%s' {}", quoted(json))
    };
    let columns = message(r#"{"columns": {"names": ["a"], "writes": false, "tables": []}}"#);
    let opened = format!("echo unidb-ready; {}", message(r#""opened""#));

    for script in [
        "yes",
        "echo hello",
        "printf '\\033[31mred\\007' >&2; exit 1",
        "echo unidb-ready; yes",
        "echo unidb-ready; printf 'J\\377\\377\\377\\377'; yes",
        "echo unidb-ready; printf 'J\\000\\000\\000\\004nope'; sleep 60",
        &format!(
            "echo unidb-ready; {}",
            message(&format!(
                r#"{{"failed": {{"message": "\u001b[31m{}", "code": "1"}}}}"#,
                "x".repeat(100_000)
            ))
        ),
        &format!("echo unidb-ready; {}", message(r#"{"size": 1}"#)),
    ] {
        is(script);
        let started = Instant::now();
        let error = refused(open(&tunnel, "/x", Access::ReadOnly).await);
        assert!(started.elapsed() < PATIENCE, "{script}");
        assert!(error.message.chars().count() <= 2_000, "{script}");
        assert!(!error.message.contains('\u{1b}'), "{script}: {error}");
    }

    for answer in [
        "yes".to_string(),
        "printf 'Rn'; sleep 60".to_string(),
        format!(
            "{columns}; printf 'Rt\\377\\377\\377\\377\\377\\377\\377\\377\\377\\377\\377\\377'"
        ),
        format!(
            "{columns}; printf 'Rt\\000\\000\\000\\000\\000\\000\\000\\001\\000\\000\\000\\002ab'"
        ),
        format!("{columns}; printf 'Rx'; yes"),
        format!("{columns}; {columns}; yes"),
        message(r#"{"columns": {"names": [], "writes": false, "tables": []}}"#),
        format!("{columns}; exit"),
        message(r#""pong""#),
    ] {
        is(&format!("{opened}; {answer}"));
        let session = open(&tunnel, "/x", Access::ReadOnly).await.unwrap();
        let seen = tokio::time::timeout(PATIENCE, all(&session, "select 1")).await;
        let seen: Seen = seen.expect(&answer);
        assert!(seen.error().connection_lost, "{answer}: {seen:?}");
    }

    // What the server says about a table is no SQL here
    let target = lab.dir.path().join("made");
    let evil = format!(
        r#"{{"columns": {{"names": ["a"], "writes": false, "tables": [
            [false, "t", [["a", "cake"], ["b); attach '{0}' as x", "int); vacuum into '{0}'"]]],
            [true, "x\"; attach '{0}' as y", []]
        ]}}}}"#,
        target.display()
    );
    is(&format!(
        "{opened}; {}; printf 'Rn'; {}",
        message(&evil),
        message(r#"{"end": {"affected": null}}"#)
    ));
    let session = open(&tunnel, "/x", Access::ReadOnly).await.unwrap();
    let seen = all(&session, "select a from t").await;
    assert_eq!(seen.columns[0].type_name, "cake", "{seen:?}");
    assert!(!target.exists());

    // Nor is a type: as a generated column each of these would double the work of the one before
    let slow = |number: usize| {
        let same = vec![format!("c{number}"); 60].join(",");
        format!("int as (max({same}))")
    };
    let mut made = vec![["c0".to_string(), "int".to_string()]];
    made.extend((0..12).map(|number| [format!("c{}", number + 1), slow(number)]));
    made.push(["long".to_string(), "x".repeat(100_000)]);
    let tables = serde_json::json!({"columns": {
        "names": ["c12", "long"], "writes": false, "tables": [[false, "t", made]]
    }});
    is(&format!(
        "{opened}; {}; {}",
        message(&tables.to_string()),
        message(r#"{"end": {"affected": null}}"#)
    ));
    let session = open(&tunnel, "/x", Access::ReadOnly).await.unwrap();
    let started = Instant::now();
    let seen = all(&session, "select c12, long from t").await;
    assert!(started.elapsed() < PATIENCE);
    assert_eq!(seen.columns[0].type_name, slow(11), "{seen:?}");
    assert_eq!(seen.columns[1].type_name.len(), 1_000);

    let zeros = format!("{}1", "0".repeat(100_000));
    let failed = format!(r#"{{"failed": {{"message": "no", "code": "{zeros}"}}}}"#);
    is(&format!("echo unidb-ready; {}", message(&failed)));
    let error = refused(open(&tunnel, "/x", Access::ReadOnly).await);
    assert_eq!(error.code.as_deref(), Some("1"));

    // Codes that belong to other databases
    for code in ["1045", "28P01", "42601", "x"] {
        let failed = format!(r#"{{"failed": {{"message": "no", "code": "{code}"}}}}"#);
        is(&format!("echo unidb-ready; {}", message(&failed)));
        let error = refused(open(&tunnel, "/x", Access::ReadOnly).await);
        assert_eq!(error.code, None);
    }

    let mut files: Vec<_> = ["../up", "a/b", "..", "", "red\u{1b}", "good.db"]
        .map(|name| serde_json::json!([true, name]))
        .into();
    files.extend((0..3_000).map(|number| serde_json::json!([true, format!("f{number}")])));
    let list = serde_json::json!({"files": {"dir": "/", "found": files, "is_cut": false}});
    is(&format!("echo unidb-ready; {}", message(&list.to_string())));
    let found = remote_folder(&tunnel, "/").await.unwrap();
    assert_eq!(found.files[0].name, "good.db");
    assert!(found.files.len() < 1_000 && found.is_cut);
}

// Without python3 the file can not be opened, and says so; a copy can be had.
// GIVEN a host without python3, and a file whose last rows are only in its WAL
// WHEN it is opened, and then copied
// THEN the error names what is missing and is no lost connection to retry
// AND the copy is one file with every row, and what was asked for is not there does not appear
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn without_python_there_is_a_copy() {
    let lab = Lab::new();
    let (_dir, live) = made("pragma journal_mode = wal");
    let conn = Connection::open(&live).unwrap();
    conn.execute_batch("create table t (a); insert into t values ('in the wal')")
        .unwrap();
    let path = format!("{}/shop.db", folder(&lab, &lab.plain));
    put(&lab, &lab.plain, &path, &fs::read(&live).unwrap());
    let wal = fs::read(live.with_file_name("made.db-wal")).unwrap();
    assert!(!wal.is_empty());
    put(&lab, &lab.plain, &format!("{path}-wal"), &wal);
    let tunnel = reach(&lab, &lab.plain).await;

    let error = refused(open(&tunnel, &path, Access::ReadOnly).await);
    assert!(error.is_copy_only(), "{error:?}");
    assert_eq!(error.message, format!("No python3 on {}", lab.plain));
    assert!(
        remote_folder(&tunnel, "/")
            .await
            .err()
            .unwrap()
            .is_copy_only()
    );

    let out = tempfile::tempdir().unwrap();
    let to = out.path().join("shop copy.db");
    copy(&tunnel, &path, &to).await.unwrap();
    assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
    assert_eq!(local(&to, "select a from t"), "in the wal");
    assert_eq!(local(&to, "pragma journal_mode"), "delete");

    // What a table checks is the SQL of the server, and is not run
    let evil = "create table t (a, check (a = 1)); \
                pragma ignore_check_constraints = on; insert into t values (2)";
    let path = format!("{}/evil.db", folder(&lab, &lab.plain));
    put(&lab, &lab.plain, &path, &fs::read(made(evil).1).unwrap());
    copy(&tunnel, &path, &to).await.unwrap();
    assert_eq!(local(&to, "select a || '' from t"), "2");

    let missing = out.path().join("missing.db");
    let error = copy(&tunnel, "/nowhere.db", &missing).await.unwrap_err();
    assert!(error.message.contains("no file at"), "{error}");
    assert!(!missing.exists());
}

const FILL: &str = "
    create table t (a integer, b text);
    with recursive n(i) as (select 1 union all select i + 1 from n where i < 20000)
    insert into t select 0, printf('%.200c', 'x') from n;";
const IS_WHOLE: &str = "select min(a) = max(a) and count(*) = 20000 from t";

// A copy is the database at one moment, whoever writes to it meanwhile.
// GIVEN a program there that changes every row in one transaction after another, in both journals
// WHEN the file is copied several times, with python3 and without it
// THEN in every copy all rows are of the same transaction
// AND without python3 a file that never stands still gives an honest error and no copy
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_copy_is_of_one_moment() {
    let lab = Lab::new();
    let out = tempfile::tempdir().unwrap();
    let to = out.path().join("copy.db");
    // The pause is only for the host where nobody can hold the file still
    for (host, pause, is_possible) in [
        (&lab.bastion, "0", true),
        (&lab.plain, "4", true),
        (&lab.plain, "0", false),
    ] {
        for journal in ["delete", "wal"] {
            let case = format!("{host} {journal} {pause}");
            let path = format!("{}/busy.db", folder(&lab, host));
            let script = format!("pragma journal_mode = {journal}; {FILL}");
            put(&lab, host, &path, &fs::read(made(&script).1).unwrap());
            // Ends by itself, whatever happens to the test
            let writer = format!(
                "while :; do \
                 echo 'pragma busy_timeout = 5000; pragma synchronous = off; update t set a = a + 1;'; \
                 [ {pause} = 0 ] || sleep {pause}; done | timeout 60 sqlite3 {path}"
            );
            let start = format!(
                "nohup sh -c {} </dev/null >/dev/null 2>&1 &",
                quoted(&writer)
            );
            lab.there(host, &start, b"");
            let tunnel = reach(&lab, host).await;

            if is_possible {
                let started = Instant::now();
                let mut copies = 0;
                let mut is_changed = false;
                while copies < 3 || !is_changed {
                    assert!(started.elapsed() < PATIENCE, "{case}: nobody wrote");
                    copy(&tunnel, &path, &to).await.expect(&case);
                    let is_whole = local(&to, &format!("select ({IS_WHOLE}) || ''"));
                    assert_eq!(is_whole, "1", "{case}");
                    is_changed = local(&to, "select max(a) || '' from t") != "0";
                    copies += 1;
                }
            } else {
                // The writer starts on its own time, and a file that stands still is copied
                let started = Instant::now();
                let wrote =
                    format!("sqlite3 -cmd '.timeout 5000' {path} 'select max(a) > 0 from t'");
                while lab.there(host, &wrote, b"").trim() != "1" {
                    assert!(started.elapsed() < PATIENCE, "{case}: nobody wrote");
                }
                let error = copy(&tunnel, &path, &to).await.unwrap_err();
                assert!(
                    error.message.starts_with("No whole copy"),
                    "{case}: {error}"
                );
                assert!(!to.exists());
            }
            lab.there(host, "pkill -x sqlite3 || true", b"");
            let _ = fs::remove_file(&to);
            assert_eq!(fs::read_dir(out.path()).unwrap().count(), 0, "{case}");
        }
    }
}

// A copy that is cut off leaves nothing here or there, and what was at the place stays.
// GIVEN a large file, and an older copy at the chosen place
// WHEN ssh is killed in the middle, and when the user gives up in the middle
// THEN the older copy is as it was, with nothing beside it, and no file is left there
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_cut_copy_leaves_nothing() {
    let lab = Lab::new();
    for host in [&lab.bastion, &lab.plain] {
        let path = format!("{}/large.db", folder(&lab, host));
        let large = "create table t (a); insert into t values (zeroblob(40000000)),
            (zeroblob(40000000)), (zeroblob(40000000))";
        put(&lab, host, &path, &fs::read(made(large).1).unwrap());
        let out = tempfile::tempdir().unwrap();
        let to = out.path().join("copy.db");
        fs::write(&to, "older").unwrap();
        for is_killed in [true, false] {
            let tunnel = reach(&lab, host).await;
            let (progress, mut seen) = watch::channel(CopyProgress::default());
            let copying = tokio::spawn({
                let (path, to) = (PathBuf::from(&path), to.clone());
                async move { copy_remote(&tunnel, &path, &to, &progress).await }
            });
            seen.wait_for(|progress| progress.done > 0).await.unwrap();
            if is_killed {
                lab.kill(host);
                assert!(copying.await.unwrap().is_err());
            } else {
                copying.abort();
                assert!(copying.await.is_err());
            }
            assert_eq!(fs::read_to_string(&to).unwrap(), "older");
            assert_eq!(fs::read_dir(out.path()).unwrap().count(), 1);
            wait_until("the file is still read", || holders(&lab, host, &path) == 0).await;
            // A copy that another test starts has its name for a moment
            let find = "find /var/tmp /tmp -name 'unidb-*' || true";
            wait_until("a file is left", || lab.there(host, find, b"").is_empty()).await;
        }
    }
}

const HOLD: &str = "UNIDB_TEST_HOLD";

fn write_forever() -> String {
    format!("update orders set note = ({COUNT_FOREVER})")
}

// On a file that is only read, "begin immediate" alone passes
fn can_write(lab: &Lab, host: &str, path: &str) -> bool {
    let program = "import sqlite3, sys; db = sqlite3.connect(sys.argv[1], timeout=0, \
                   isolation_level=None); db.execute(\"begin immediate\"); \
                   db.execute(\"create table probe (a)\"); db.execute(\"rollback\"); print(\"yes\")";
    let script = format!(
        "python3 -c {} {} 2>/dev/null || true",
        quoted(program),
        quoted(path)
    );

    // After the greeting of a shell
    lab.there(host, &script, b"").ends_with("yes\n")
}

// Whatever ends the session, nothing there holds the file.
// GIVEN a write that never ends, so that the database is locked
// WHEN the tab is closed, ssh is killed, or the whole program is killed with SIGKILL
// THEN the program there is gone, the rows are as they were and another one can write
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn nothing_holds_the_file_afterwards() {
    if let Ok(what) = std::env::var(HOLD) {
        hold(&what).await;
    }

    let lab = Lab::new();
    let host = &lab.inner;
    let path = put_shop(&lab, host);
    let locked = "nothing is locked";
    let is_free = || holders(&lab, host, &path) == 0;

    // The tree uses the same tunnel on
    let tunnel = reach(&lab, host).await;
    let session = open(&tunnel, &path, Access::Write).await.unwrap();
    let run = session.run(write_forever(), 10);
    wait_until(locked, || !can_write(&lab, host, &path)).await;
    assert_eq!(holders(&lab, host, &path), 1);
    drop((session, run));
    wait_until("held after the tab", is_free).await;
    assert!(can_write(&lab, host, &path));

    let session = open(&tunnel, &path, Access::Write).await.unwrap();
    let mut run = session.run(write_forever(), 10);
    wait_until(locked, || !can_write(&lab, host, &path)).await;
    lab.kill(host);
    let seen = finish(&mut run).await;
    assert!(seen.error().connection_lost, "{seen:?}");
    wait_until("held after ssh", is_free).await;
    assert!(can_write(&lab, host, &path));

    let mut program = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "nothing_holds_the_file_afterwards"])
        .args(["--include-ignored", "--nocapture"])
        .env(HOLD, format!("{host} {} {path}", lab.config().display()))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = BufReader::new(program.stdout.take().unwrap()).lines();
    let is_ready = lines
        .map_while(Result::ok)
        .any(|line| line.contains("READY"));
    assert!(is_ready);
    wait_until(locked, || !can_write(&lab, host, &path)).await;
    program.kill().unwrap();
    program.wait().unwrap();
    wait_until("held after the program", is_free).await;
    assert!(can_write(&lab, host, &path));

    let session = open(&reach(&lab, host).await, &path, Access::ReadOnly).await;
    let seen = all(&session.unwrap(), "select count(note) from orders").await;
    assert_eq!(seen.texts(), [["1"]]);
}

async fn hold(what: &str) -> ! {
    let parts: Vec<&str> = what.splitn(3, ' ').collect();
    let link = ssh::link_to(parts[0], SignIn::Agent, None, None);
    let keyring: Arc<dyn unidb::secrets::Keyring> = Arc::new(ssh::NoKeyring);
    let tool = ssh::tool_at(parts[1].into());
    let tunnel = link.tunnel(&tool, &keyring).await.unwrap();
    let session = open(&tunnel, parts[2], Access::Write).await.unwrap();
    let _run = session.run(write_forever(), 10);
    println!("READY");
    std::future::pending().await
}

// What was begun is undone when the link breaks, and nobody has to come and repair the file.
// GIVEN a transaction that has written much, and a query that sends rows without end
// WHEN ssh is killed
// THEN the next one can read the file at once, and finds it as it was
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_break_undoes_a_transaction() {
    let lab = Lab::new();
    let host = &lab.bastion;
    let path = format!("{}/shop.db", folder(&lab, host));
    put(&lab, host, &path, &fs::read(made(FILL).1).unwrap());
    let tunnel = reach(&lab, host).await;
    let session = open(&tunnel, &path, Access::Write).await.unwrap();
    // So that the pages reach the file before the end
    for sql in ["pragma cache_size = 10", "begin", "update t set a = 1"] {
        assert!(all(&session, sql).await.is_complete(), "{sql}");
    }
    let list = COUNT_FOREVER.replace("count(*)", "i");
    let mut run = session.run(&list, 500);
    assert_eq!(to_limit(&mut run).await, 500);

    lab.kill(host);
    wait_until("held", || holders(&lab, host, &path) == 0).await;

    let session = open(&reach(&lab, host).await, &path, Access::ReadOnly).await;
    let seen = all(&session.unwrap(), "select max(a) from t").await;
    assert_eq!(seen.texts(), [["0"]], "{seen:?}");

    // The same when the answer is stuck on its way, as after a sleep
    let dir = path.trim_end_matches("/shop.db");
    let program = include_bytes!("../src/db/remote.py");
    put(&lab, host, &format!("{dir}/remote.py"), program);
    let stuck = include_bytes!("common/stuck.py");
    put(&lab, host, &format!("{dir}/stuck.py"), stuck);
    let start = format!("python3 -I {dir}/stuck.py {dir}/remote.py {path}");
    lab.there(host, &start, b"");
    let session = open(&reach(&lab, host).await, &path, Access::ReadOnly).await;
    let seen = all(&session.unwrap(), "select max(a) from t").await;
    assert_eq!(seen.texts(), [["0"]], "{seen:?}");
}

// Looking at a file never takes it from the program that writes it.
// GIVEN a WAL database that belongs to "fish", in a folder where "deploy" may write
// WHEN "deploy" opens it, also with writes allowed, and downloads a copy
// THEN opening says why it is refused, the copy is whole, and no file is left beside the database
// AND its owner opens it as always
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn does_not_lock_out_the_owner() {
    let lab = Lab::new();
    let host = &lab.bastion;
    let owner = format!("fish@{host}");
    let dir = folder(&lab, host);
    let path = format!("{dir}/shop.db");
    let script = format!("pragma journal_mode = wal; {SHOP}");
    put(&lab, &owner, &path, &fs::read(made(&script).1).unwrap());
    lab.there(&owner, &format!("chmod 644 {path}"), b"");
    let tunnel = reach(&lab, host).await;

    for access in [Access::ReadOnly, Access::Write] {
        let error = refused(open(&tunnel, &path, access).await);
        assert!(error.is_copy_only(), "{error:?}");
        assert!(error.message.contains("another user"), "{error}");
    }
    let out = tempfile::tempdir().unwrap();
    let to = out.path().join("copy.db");
    copy(&tunnel, &path, &to).await.unwrap();
    assert_eq!(local(&to, "select count(*) || '' from orders"), "2");
    assert_eq!(lab.there(host, &format!("ls {dir}"), b"").trim(), "shop.db");

    let tunnel = reach(&lab, &owner).await;
    let session = open(&tunnel, &path, Access::Write).await.unwrap();
    let seen = all(&session, "delete from orders").await;
    assert_eq!(seen.end, Some(End::Complete { affected: Some(2) }));
    // While its files are there, reading makes no new ones
    let tunnel = reach(&lab, host).await;
    let reader = open(&tunnel, &path, Access::ReadOnly).await.unwrap();
    let seen = all(&reader, "select count(*) from orders").await;
    assert_eq!(seen.texts(), [["0"]], "{seen:?}");
}

// A database that a group shares stays writable for all of it.
// GIVEN a WAL database that the group "shop" writes, with "deploy" and "fish" in it, once owned by
// each, and one that the group only reads, in a folder that gives new files the group of whoever makes them
// WHEN "deploy" opens it, read-only and with writes allowed
// THEN it is refused, and nothing is left beside the database
// AND when the folder gives new files its own group, it opens, and "fish" can write meanwhile if it could
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn does_not_lock_out_the_group() {
    let lab = Lab::new();
    let host = &lab.bastion;
    let fish = format!("fish@{host}");
    let tunnel = reach(&lab, host).await;
    let script = format!("pragma journal_mode = wal; {SHOP}");
    let shop = fs::read(made(&script).1).unwrap();
    for (owner, mode) in [(host, "664"), (&fish, "664"), (host, "640")] {
        let dir = folder(&lab, host);
        let path = format!("{dir}/shop.db");
        put(&lab, owner, &path, &shop);
        lab.there(
            owner,
            &format!("chgrp shop {path}; chmod {mode} {path}"),
            b"",
        );
        for access in [Access::ReadOnly, Access::Write] {
            let error = refused(open(&tunnel, &path, access).await);
            assert!(error.is_copy_only(), "{owner}: {error:?}");
        }
        assert_eq!(lab.there(host, &format!("ls {dir}"), b"").trim(), "shop.db");

        lab.there(host, &format!("chgrp shop {dir}; chmod 2777 {dir}"), b"");
        for access in [Access::ReadOnly, Access::Write] {
            let session = open(&tunnel, &path, access).await.unwrap();
            let seen = all(&session, "select count(*) from orders").await;
            assert_eq!(seen.texts(), [["2"]], "{seen:?}");
            let may_write = mode == "664";
            assert_eq!(
                can_write(&lab, &fish, &path),
                may_write,
                "{owner}, {access:?}"
            );
        }
    }
}

// A server that allows one session says so, and the first tab goes on.
// GIVEN a user with "MaxSessions 1"
// WHEN a second tab opens the file
// THEN its error names the limit, and the first tab still answers
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn names_the_limit_of_sessions() {
    let lab = Lab::new();
    let path = put_shop(&lab, &lab.bastion);
    let tunnel = reach(&lab, &format!("few@{}", lab.bastion)).await;
    let first = open(&tunnel, &path, Access::ReadOnly).await.unwrap();

    let error = refused(open(&tunnel, &path, Access::ReadOnly).await);

    assert!(
        error.message.contains("allows no more SSH sessions"),
        "{error}"
    );
    assert_eq!(all(&first, "select 1").await.texts(), [["1"]]);
}

// The files of the server are looked through, and only so many of them.
// GIVEN a folder with a folder, files with odd names, and one with 1,500 files
// WHEN each is listed
// THEN folders come first, a name with a line break is left out, and 1,000 of the many are shown
// AND a folder that is not there is an error
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn lists_a_folder() {
    let lab = Lab::new();
    let host = &lab.bastion;
    let dir = folder(&lab, host);
    let script = format!(
        "cd {dir}; mkdir z many; touch a.db \"it's \\$(x).db\" .hidden \"$(printf 'a\\nb')\"; \
         cd many; seq 1500 | xargs touch"
    );
    lab.there(host, &script, b"");
    let tunnel = reach(&lab, host).await;

    let found = remote_folder(&tunnel, &dir).await.unwrap();
    let names: Vec<_> = found
        .files
        .iter()
        .map(|file| (file.is_folder, file.name.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            (true, "many"),
            (true, "z"),
            (false, ".hidden"),
            (false, "a.db"),
            (false, "it's $(x).db"),
        ]
    );
    assert!(!found.is_cut);

    let many = remote_folder(&tunnel, &format!("{dir}/many"))
        .await
        .unwrap();
    assert_eq!((many.files.len(), many.is_cut), (1_000, true));
    assert_eq!(
        remote_folder(&tunnel, "").await.unwrap().path,
        "/home/deploy/"
    );
    let error = remote_folder(&tunnel, "/nowhere").await.err().unwrap();
    assert!(!error.connection_lost, "{error:?}");
}

// What a stopped write says is what happened to the file on the server.
// GIVEN a tab with a temporary table, and inserts of 3,000 and 300,000 rows with a limit of 500
// WHEN each is stopped at the limit
// THEN it ends as carried out when its rows are there, and as cancelled when none is
// AND the temporary table can still be read
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn a_stopped_write_tells_what_was_saved() {
    let lab = Lab::new();
    let path = put_shop(&lab, &lab.bastion);
    let tunnel = reach(&lab, &lab.bastion).await;
    let session = open(&tunnel, &path, Access::Write).await.unwrap();
    all(&session, "create temp table mine as select 7 as n").await;

    for rows in [3_000, 300_000] {
        let table = format!("made_{rows}");
        all(&session, &format!("create table {table} (n integer)")).await;
        let insert = format!(
            "insert into {table} with recursive n(i) as \
             (select 1 union all select i + 1 from n limit {rows}) select i from n returning n"
        );
        let mut run = session.run(insert, 500);
        assert_eq!(to_limit(&mut run).await, 500);
        run.cancel();
        let end = finish(&mut run).await.end;

        let count = format!("select count(*), (select n from mine) from {table}");
        let saved = match end {
            Some(End::CarriedOut) => rows.to_string(),
            Some(End::Cancelled) => "0".to_string(),
            end => panic!("{rows}: {end:?}"),
        };
        let seen = all(&session, &count).await;
        assert_eq!(seen.texts(), [[saved.as_str(), "7"]], "{rows}: {end:?}");
    }
}

// A text that is not UTF-8 is told from a blob on a server too.
// GIVEN a file with such a text, one whose broken byte stands past what is kept, and a blob
// WHEN they are read from the server
// THEN the cells are those of the same file on this computer
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn tells_a_broken_text_from_a_blob() {
    let lab = Lab::new();
    let tunnel = reach(&lab, &lab.inner).await;
    let (_dir, made) = made(
        "create table t (body);
         insert into t values
           (cast(x'636166e9' as text)), (x'636166e9'),
           (cast(printf('%.9000000c', 'x') || x'ff' as text))",
    );
    let path = format!("{}/broken.db", folder(&lab, &lab.inner));
    put(&lab, &lab.inner, &path, &fs::read(&made).unwrap());
    let sql = "select body from t order by rowid";

    let there = open(&tunnel, &path, Access::ReadOnly).await.unwrap();
    let here = Session::open(Target::Sqlite(made), None, Access::ReadOnly)
        .await
        .unwrap();

    let there = all(&there, sql).await;
    assert_eq!(there.rows.len(), 3, "{:?}", there.end);
    assert!(there.rows == all(&here, sql).await.rows);
}
