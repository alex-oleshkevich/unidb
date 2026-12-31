mod common;

use std::fs;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use common::to_limit;
use tokio::runtime::{Builder, Runtime};
use unidb::db::{Access, Column, End, Engine, Event, Run, Session, Target, shut_down};
use unidb::export::{Export, Format, Options, Progress, Source};

fn runtime() -> Runtime {
    Builder::new_multi_thread().enable_all().build().unwrap()
}

async fn end(run: &mut Run) -> End {
    let finished = async {
        loop {
            if let Some(Event::Finished(end)) = run.next().await {
                return end;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), finished)
        .await
        .unwrap()
}

// Alone in its file: shutting down stops the queries of the whole process for good.
// The program ends while SQLite is busy, even when nothing drops the queries.
// GIVEN a query that sent a row and searches for a second one without end
// AND one that waits at its row limit, and one whose rows nobody reads
// AND a write of 11 rows that returns them and waits at a limit of 10
// AND the same write to another file, in a tab that was closed just before
// AND an export of an endless table that has written its first rows
// WHEN the program shuts down
// THEN it is done before the two seconds it gives to a stuck query
// AND the first two ended as cancelled, and nothing was written
// AND the export failed and left no file
#[test]
fn quitting_does_not_wait_for_a_query() {
    let dir = tempfile::tempdir().unwrap();
    let [path, closed_path] = ["shop.db", "closed.db"].map(|name| dir.path().join(name));
    let files = [&path, &closed_path].map(|path| rusqlite::Connection::open(path).unwrap());
    for file in &files {
        file.execute_batch("create table orders (id integer)")
            .unwrap();
    }
    let endless = "with recursive n(i) as (select 1 union all select i + 1 from n) select i from n";
    let app = runtime();
    let (mut busy, mut held, _unread, _write, _sessions, closed) = app.block_on(async {
        let open = |access| Session::open(Target::Sqlite(path.clone()), None, access);
        let sessions = [
            open(Access::ReadOnly).await.unwrap(),
            open(Access::ReadOnly).await.unwrap(),
            open(Access::ReadOnly).await.unwrap(),
            open(Access::Write).await.unwrap(),
        ];
        let mut busy = sessions[0].run(format!("{endless} where i = 1"), 10);
        assert!(matches!(busy.next().await, Some(Event::Columns(_))));
        let mut held = sessions[1].run(endless, 10);
        to_limit(&mut held).await;
        let mut unread = sessions[2].run(endless, usize::MAX);
        assert!(matches!(unread.next().await, Some(Event::Columns(_))));
        let sql = format!("insert into orders {endless} limit 11 returning id");
        let mut write = sessions[3].run(&sql, 10);
        to_limit(&mut write).await;
        let target = Target::Sqlite(closed_path.clone());
        let session = Session::open(target, None, Access::Write).await.unwrap();
        let mut closed = session.run(&sql, 10);
        to_limit(&mut closed).await;
        // Time for the rows that nobody reads to fill their queue
        tokio::time::sleep(Duration::from_millis(200)).await;

        (busy, held, unread, write, sessions, (closed, session))
    });

    let out = dir.path().join("out");
    fs::create_dir(&out).unwrap();
    let progress = Arc::new(Progress::default());
    let (exported, wait_exported) = mpsc::channel();
    thread::spawn({
        let session = app
            .block_on(Session::open(
                Target::Sqlite(path.clone()),
                None,
                Access::ReadOnly,
            ))
            .unwrap();
        let export = Export {
            options: Options::new(Format::Csv),
            engine: Engine::Sqlite,
            table: "orders".to_string(),
            columns: vec![Column {
                name: "i".to_string(),
                type_name: String::new(),
            }],
            order: vec![0],
            source: Source::Table {
                session,
                sql: endless.to_string(),
            },
        };
        let (file, progress, runtime) =
            (out.join("rows.csv"), progress.clone(), app.handle().clone());
        move || {
            let result = export.to_file(&file, &progress, &runtime);
            exported.send(result.is_err()).unwrap();
        }
    });
    let started = Instant::now();
    while progress.rows() == 0 {
        assert!(started.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(5));
    }

    drop(closed);
    let (done, wait_done) = mpsc::channel();
    thread::spawn(move || {
        shut_down(app);
        done.send(()).unwrap();
    });

    assert!(wait_done.recv_timeout(Duration::from_millis(1_500)).is_ok());
    let ends = runtime().block_on(async { [end(&mut busy).await, end(&mut held).await] });
    assert_eq!(ends, [End::Cancelled, End::Cancelled]);
    assert!(wait_exported.recv_timeout(Duration::from_secs(5)).unwrap());
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
    for file in &files {
        let count: i64 = file
            .query_row("select count(*) from orders", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}
