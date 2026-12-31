use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::thread;

use tempfile::TempDir;
use unidb::db::Engine;
use unidb::history::{Command, History, Outcome, now, sets_password};
use unidb::local::Local;

const DAY: i64 = 24 * 60 * 60 * 1_000;

fn scratch() -> (TempDir, Local) {
    let dir = tempfile::tempdir().unwrap();
    let local = Local::at(dir.path().join("unidb"));

    (dir, local)
}

fn command(sql: &str) -> Command {
    Command {
        connection_id: "till".into(),
        connection_name: "till".into(),
        engine: Engine::Postgres,
        is_production: false,
        at: now(),
        millis: 18,
        outcome: Outcome::Done,
        sql: sql.into(),
    }
}

fn store(history: &History, command: Command) {
    history.push(command);
    history.flush().unwrap();
}

fn heads(history: &History) -> Vec<Option<String>> {
    history
        .list("")
        .unwrap()
        .into_iter()
        .map(|past| past.head)
        .collect()
}

fn is_on_disk(dir: &Path, text: &str) -> bool {
    fs::read_dir(dir).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            return is_on_disk(&path, text);
        }
        let bytes = fs::read(&path).unwrap();
        bytes
            .windows(text.len())
            .any(|part| part == text.as_bytes())
    })
}

// What ran on a production database is not written down.
// GIVEN a production connection and the settings as they come
// WHEN "delete from refunds" fails there after 18 ms
// THEN the list has the time, the duration and the result, and no text
// AND the text is in no file
// AND it can be turned on, and turning it off again changes nothing already stored
#[test]
fn production_keeps_no_text() {
    let (dir, local) = scratch();
    let history = History::new(local.clone(), "shop");
    let sent = Command {
        is_production: true,
        outcome: Outcome::Failed,
        ..command("delete from refunds")
    };

    store(&history, sent.clone());

    let past = history.list("").unwrap().remove(0);
    assert_eq!(
        (past.at, past.millis, past.outcome, past.head),
        (sent.at, 18, Outcome::Failed, None)
    );
    assert!(history.text(past.command_id).unwrap().is_none());
    assert!(!is_on_disk(dir.path(), "refunds"));

    let keep = |keeps| {
        local
            .update(|state| state.history.keeps_production_sql = keeps)
            .unwrap();
    };
    keep(true);
    store(&history, sent.clone());
    assert_eq!(heads(&history)[0].as_deref(), Some("delete from refunds"));
    keep(false);
    store(&history, sent);
    let kept = Some("delete from refunds".to_string());
    assert_eq!(heads(&history), [None, kept, None]);
}

// A password never reaches the file.
// GIVEN commands that set a password, in the forms of each engine
// WHEN they are run
// THEN none of them is in the list
#[test]
fn a_command_with_a_password_is_not_stored() {
    let (dir, local) = scratch();
    let history = History::new(local, "shop");
    let secret = [
        (Engine::Postgres, "alter role ann password 'hunter2'"),
        (
            Engine::Postgres,
            "create user ann with encrypted PASSWORD $$hunter2$$",
        ),
        (Engine::Postgres, "alter role ann password e'hunter2'"),
        (
            Engine::Postgres,
            "alter role ann /* new */ password\n'hunter2'",
        ),
        (
            Engine::Postgres,
            "-- alter role ann password 'hunter2';\nselect 1",
        ),
        (
            Engine::Postgres,
            "/* alter role ann password 'hunter2' */ select 1",
        ),
        (
            Engine::Postgres,
            "do $$ begin execute 'alter role a password ''hunter2'''; end $$",
        ),
        (
            Engine::Postgres,
            "create server s options (user 'ann', password 'hunter2')",
        ),
        (
            Engine::Postgres,
            "select dblink('host=db password=hunter2', 'select 1')",
        ),
        (
            Engine::Postgres,
            "create subscription s connection 'postgres://ann:hunter2@db/shop'",
        ),
        (
            Engine::Postgres,
            "select set_config('app.password', 'hunter2', false)",
        ),
        (
            Engine::Postgres,
            "update users set \"password\" = 'hunter2'",
        ),
        (
            Engine::Postgres,
            "update users set password = crypt('hunter2', gen_salt('bf'))",
        ),
        (Engine::Postgres, "alter role ann password \"hunter2\""),
        (Engine::Postgres, "alter role ann password hunter2"),
        (
            Engine::Postgres,
            "create temp table u as select * from (values ('ann', 'hunter2')) as v(name, password)",
        ),
        (
            Engine::MySql,
            "create temporary table u select 1 as id, 'hunter2' as password",
        ),
        (
            Engine::Sqlite,
            "create temp view v as select 'hunter2' as password",
        ),
        (
            Engine::Postgres,
            "insert into secrets (name, value) values ('smtp', 'hunter2')",
        ),
        (
            Engine::Postgres,
            "insert into password_log (note) select set_password(1, 'hunter2')",
        ),
        (
            Engine::Postgres,
            "insert into password_resets (user_id) select id from users where password = 'hunter2'",
        ),
        (
            Engine::MySql,
            "insert into log set kind = 'password', note = set_password(1, 'hunter2')",
        ),
        (
            Engine::MySql,
            "insert into log set note = password('hunter2')",
        ),
        (
            Engine::MySql,
            "insert into log set note = concat('a', password('hunter2'))",
        ),
        (
            Engine::MySql,
            "/* insert into users (name, password) values ('ann', 'x')\nalter user ann identified by 'hunter2' */ select 1",
        ),
        (
            Engine::MySql,
            "create table users (id int, password text)\nalter user ann identified by 'hunter2'",
        ),
        (
            Engine::Postgres,
            "insert into users (id, password) select id, 123456 from staging on conflict (id) do update set password = excluded.password",
        ),
        (
            Engine::Postgres,
            "insert into log (note) select auth.set_password(1, 'hunter2')",
        ),
        (
            Engine::Postgres,
            "insert into users (id, password) values (1, '') on conflict (id) do update set password = 'hunter2'",
        ),
        (
            Engine::Postgres,
            "insert into servers (address, password) values ('postgres://ann:hunter2@db/shop', '')",
        ),
        (
            Engine::Postgres,
            "create table t (id int) server s options (password 'hunter2')",
        ),
        (
            Engine::Postgres,
            "select id from users where password = crypt('hunter2', password)",
        ),
        (
            Engine::Postgres,
            "select auth.set_password(u.id, 'hunter2') from users u",
        ),
        (Engine::Postgres, "select crypt('hunter2', gen_salt('bf'))"),
        (
            Engine::Postgres,
            "/*\n-- alter role ann password 'hunter2'\n*/ select 1",
        ),
        (
            Engine::MySql,
            "update wp_users set user_pass = md5('hunter2') where id = 1",
        ),
        (Engine::MySql, "set password = hunter2"),
        (
            Engine::Postgres,
            "-- update users set password\n-- = 'hunter2';\nselect 1",
        ),
        (
            Engine::Postgres,
            "/* select 1; alter role ann password hunter2; */ select 1",
        ),
        (
            Engine::MySql,
            "/* show grants;\n create user ann identified by 'hunter2'; */ select 1",
        ),
        (Engine::Sqlite, "pragma key = hunter2"),
        (Engine::MySql, "create user ann identified by 'hunter2'"),
        (
            Engine::MySql,
            "create user ann identified with mysql_native_password by \"hunter2\"",
        ),
        (Engine::MySql, "set password for ann = 'hunter2'"),
        (Engine::MySql, "set password = password('hunter2')"),
        (
            Engine::MySql,
            "/*!50000 create user ann identified by 'hunter2' */",
        ),
        (Engine::MySql, "change master to master_password='hunter2'"),
        (
            Engine::MySql,
            "insert into users (name, password) values ('ann', 'x')\nset password = 'hunter2'",
        ),
        (
            Engine::MySql,
            "insert into users (name, password) values ('ann', 'x')\nchange master to master_password='hunter2'",
        ),
        (
            Engine::MySql,
            "insert into users set password = 'x'\nset password = 'hunter2'",
        ),
        (
            Engine::Postgres,
            "insert into users (name, password) values ('ann', 'x')\nselect set_password(1, 'hunter2')",
        ),
        (
            Engine::Postgres,
            "insert into users (password) select 'x'\nset password = 'hunter2'",
        ),
        (
            Engine::Sqlite,
            "insert into users (name, password) values ('ann', 'x')\npragma key = 'hunter2'",
        ),
        (
            Engine::Sqlite,
            "insert into users (name, password) values ('ann', 'x')\nattach 'shop.db' as shop key 'hunter2'",
        ),
        (
            Engine::Sqlite,
            "create table t (id int)\npragma key = 'hunter2'",
        ),
        (
            Engine::MySql,
            "create table users (id int, password text)\nset password = 'hunter2'",
        ),
        (Engine::Sqlite, "pragma key = 'hunter2'"),
        (Engine::Sqlite, "attach 'shop.db' as shop key 'hunter2'"),
        (Engine::Sqlite, "update users set password = \"hunter2\""),
        (Engine::Sqlite, "update users set [password] = 'hunter2'"),
    ];

    for (engine, sql) in secret {
        store(
            &history,
            Command {
                engine,
                ..command(sql)
            },
        );
        assert!(heads(&history).is_empty(), "{sql}");
    }
    assert!(!is_on_disk(dir.path(), "hunter2"));
}

// Commands that only name a password column stay in the history, and so do two kinds that may hold one.
// GIVEN reads, table definitions, and inserts into a password column
// WHEN they are checked
// THEN none is taken for a command that sets one
#[test]
fn a_password_column_alone_is_no_password() {
    for sql in [
        "select id, password from users where name = 'ann'",
        "select column_name from information_schema.columns where column_name = 'password'",
        "create table users (id int, password varchar(255) not null)",
        "alter table users drop column password",
        "with u as (select password from users where name = 'ann') select * from u",
        "explain select password from users where name = 'ann'",
        "select id from users where password <> ''",
        "select * from passengers where name = 'ann'",
        "insert into users (name, password) values ('ann', 'x1')",
        "insert into users (id, password) select id, 123456 from staging",
        "insert into users (\"password\") values (crypt('x1', gen_salt('bf')))",
        "create table users (id int, password text default 'x1')",
        "insert into users set name = 'ann', password = 'x1'",
        "insert into users (id, password) values (1, 'x1'), (2, 'x2') on conflict do nothing",
        "insert into users (password) values ('x1') returning id",
        "create table users (id int, password text not null, role text default 'user')",
        "-- who has no password yet\nselect * from users where password is null",
        "update orders set status = 'paid' where id = 7",
    ] {
        assert!(!sets_password(sql, Engine::Postgres), "{sql}");
    }
}

// Old commands go away by themselves.
// GIVEN a command of 31 days ago and one of 29 days ago
// WHEN the list is read, and read again after the user keeps only 7 days
// THEN it has the later one, and then none
#[test]
fn old_commands_disappear() {
    let (_dir, local) = scratch();
    let history = History::new(local.clone(), "shop");
    for days in [31, 29] {
        let at = now() - days * DAY;
        store(
            &history,
            Command {
                at,
                ..command(&format!("select {days}"))
            },
        );
    }

    assert_eq!(heads(&history), [Some("select 29".to_string())]);

    local.update(|state| state.history.keep_days = 7).unwrap();
    assert!(heads(&history).is_empty());
}

// Clearing takes one project's commands off the disk, and those still on their way.
// GIVEN two projects with a command each, and a second command not yet written
// WHEN the first history is cleared
// THEN it is empty and its texts are in no file
// AND the other project keeps its command
#[test]
fn clears_one_project() {
    let (dir, local) = scratch();
    let shop = History::new(local.clone(), "shop");
    let clinic = History::new(local, "clinic");
    store(&shop, command("select 'first of shop'"));
    store(&clinic, command("select 'clinic'"));
    shop.push(command("select 'second of shop'"));

    shop.clear().unwrap();

    assert!(!shop.flush().unwrap());
    assert!(heads(&shop).is_empty());
    assert!(!is_on_disk(dir.path(), "of shop"));
    assert_eq!(heads(&clinic), [Some("select 'clinic'".to_string())]);
}

// Nobody else on the computer can read the history.
// GIVEN a new history, and one whose file others may read
// WHEN a command is stored
// THEN the file is for its owner alone, and so is its folder
#[test]
fn only_the_owner_reads_the_file() {
    let (_dir, local) = scratch();
    let folder = local.dir().join("history");
    let file = folder.join("history.db");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let history = History::new(local, "shop");

    store(&history, command("select 1"));
    assert_eq!((mode(&folder), mode(&file)), (0o700, 0o600));

    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    store(&history, command("select 2"));
    assert_eq!(mode(&file), 0o600);
}

// Several windows and programs write at once and lose nothing.
// GIVEN no history file yet
// WHEN 8 writers store 20 commands each at the same time
// THEN all 160 are in the list
#[test]
fn writers_do_not_lose_commands() {
    let (_dir, local) = scratch();
    let writers: Vec<_> = (0..8)
        .map(|writer| {
            let history = History::new(local.clone(), "shop");
            thread::spawn(move || {
                for number in 0..20 {
                    store(&history, command(&format!("select {writer}, {number}")));
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }

    let history = History::new(local, "shop");
    assert_eq!(history.list("").unwrap().len(), 160);
}

// A text too long to keep does not grow the file, and the command is still listed.
// GIVEN an insert of 2 MB
// WHEN it is stored
// THEN the list has it without its text
#[test]
fn a_huge_text_is_left_out() {
    let (_dir, local) = scratch();
    let history = History::new(local, "shop");

    let text = format!(
        "insert into notes values ('{}')",
        "x".repeat(2 * 1024 * 1024)
    );
    store(&history, command(&text));

    assert_eq!(heads(&history), [None]);
}

// The search looks in the whole text, and the palette offers each text once.
// GIVEN "select 1" run twice and a long command that ends in "Late_Shipments"
// WHEN the user searches for "late_ship"
// THEN the long command is found, and opens whole
// AND the recent commands are two
#[test]
fn finds_a_command_by_any_part() {
    let (_dir, local) = scratch();
    let history = History::new(local, "shop");
    let long = format!("select {} from Late_Shipments", "id, ".repeat(200));
    for sql in ["select 1", &long, "select 1"] {
        store(&history, command(sql));
    }

    let found = history.list("late_ship").unwrap();

    assert_eq!(found.len(), 1);
    let text = history.text(found[0].command_id).unwrap().unwrap();
    assert_eq!(text.sql, long);
    assert_eq!(history.recent().unwrap().len(), 2);
}

// A row of an old list never opens another command.
// GIVEN a list with one command, read before the history was cleared
// WHEN another command is stored and the old row is opened
// THEN there is no such command
#[test]
fn an_old_row_opens_nothing_else() {
    let (_dir, local) = scratch();
    let history = History::new(local, "shop");
    store(&history, command("select 'old'"));
    let old = history.list("").unwrap().remove(0);

    history.clear().unwrap();
    store(&history, command("delete from orders"));

    assert!(history.text(old.command_id).unwrap().is_none());
}

// A command that could not be written waits for the next time.
// GIVEN settings that can not be read
// WHEN a command is written and the history cleared, and written again once the settings are back
// THEN both fail at first, and then the command is in the list
#[test]
fn a_failed_write_keeps_the_command() {
    let (_dir, local) = scratch();
    let settings = local.dir().join("local.json");
    fs::create_dir_all(local.dir()).unwrap();
    fs::write(&settings, "{ broken").unwrap();
    let history = History::new(local, "shop");
    history.push(command("select 1"));

    assert!(history.flush().is_err());
    assert!(history.clear().is_err());
    fs::remove_file(&settings).unwrap();
    history.flush().unwrap();

    assert_eq!(heads(&history), [Some("select 1".to_string())]);
}

// A command that waits for the next write does not come back after Clear.
// GIVEN a command that could not be written in one window
// WHEN another window clears the history, and the first one runs "select 2"
// THEN the list has only "select 2"
#[test]
fn a_waiting_command_does_not_outlive_clear() {
    let (_dir, local) = scratch();
    let settings = local.dir().join("local.json");
    fs::create_dir_all(local.dir()).unwrap();
    fs::write(&settings, "{ broken").unwrap();
    let first = History::new(local.clone(), "shop");
    first.push(command("select 1"));
    let came_at = now();
    assert!(first.flush().is_err());
    fs::remove_file(&settings).unwrap();
    while now() == came_at {}

    History::new(local, "shop").clear().unwrap();
    store(&first, command("select 2"));

    assert_eq!(heads(&first), [Some("select 2".to_string())]);
}

// A text that is taken away leaves nothing in the file, wherever SQLite had moved it.
// GIVEN 300 commands of mixed sizes, 200 of them in the project "till"
// WHEN the history of "till" is cleared
// THEN the other project has its 100, and the file has none of the texts of "till"
#[test]
fn removed_texts_leave_no_trace() {
    let (dir, local) = scratch();
    let till = History::new(local.clone(), "till");
    let shop = History::new(local, "shop");
    for number in 0..300 {
        let filler = "x".repeat(number * 37 % 5_000);
        if number % 3 == 0 {
            store(&shop, command(&format!("select 'plain', '{filler}'")));
        } else {
            store(&till, command(&format!("select 'trace', '{filler}'")));
        }
    }
    assert!(is_on_disk(dir.path(), "trace"));

    till.clear().unwrap();

    assert_eq!(heads(&shop).len(), 100);
    assert!(!is_on_disk(dir.path(), "trace"));
}
