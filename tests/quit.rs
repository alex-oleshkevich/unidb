mod common;

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use common::to_limit;
use tokio::runtime::{Builder, Runtime};
use unidb::db::{Access, End, Event, Session, Target, shut_down};

fn runtime() -> Runtime {
    Builder::new_multi_thread().enable_all().build().unwrap()
}

// Alone in its file: shutting down stops the queries of the whole process for good.
// The program ends while a heavy SQLite query runs, even when nothing drops the query.
// GIVEN one query that sent a row and searches for a second one without end
// AND one that waits at its row limit
// WHEN the program shuts down
// THEN it is done within ten seconds, and the busy query ended as cancelled
#[test]
fn quitting_does_not_wait_for_a_query() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("create table orders (id integer)")
        .unwrap();
    let endless = "with recursive n(i) as (select 1 union all select i + 1 from n) select i from n";
    let app = runtime();
    let (mut busy, _held, _sessions) = app.block_on(async {
        let open = || Session::open(Target::Sqlite(path.clone()), None, Access::ReadOnly);
        let sessions = (open().await.unwrap(), open().await.unwrap());
        let mut busy = sessions.0.run(format!("{endless} where i = 1"), 10);
        assert!(matches!(busy.next().await, Some(Event::Columns(_))));
        let mut held = sessions.1.run(endless, 10);
        to_limit(&mut held).await;

        (busy, held, sessions)
    });

    let (done, wait_done) = mpsc::channel();
    thread::spawn(move || {
        shut_down(app);
        done.send(()).unwrap();
    });

    assert!(wait_done.recv_timeout(Duration::from_secs(10)).is_ok());
    let end = runtime().block_on(async {
        loop {
            if let Some(Event::Finished(end)) = busy.next().await {
                return end;
            }
        }
    });
    assert_eq!(end, End::Cancelled);
}
