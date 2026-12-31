use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use unidb::history::{Command, History, Outcome, finish, now};
use unidb::local::Local;

// Alone in its file: finishing writes the waiting commands of every history of the process.
// Quitting does not lose the last commands while another program writes to the history.
// GIVEN a stored command, and one more in each of two projects that is not written yet
// AND another program that holds the file
// WHEN the program finishes and the other one lets go 300 ms later
// THEN every command is in the history of its project
#[test]
fn finishing_writes_the_waiting_commands() {
    let dir = tempfile::tempdir().unwrap();
    let local = Local::at(dir.path().join("unidb"));
    let command = |sql: &str| Command {
        connection_id: "till".into(),
        connection_name: "till".into(),
        is_production: false,
        at: now(),
        millis: 18,
        outcome: Outcome::Stopped,
        sql: sql.into(),
    };
    let shop = History::new(local.clone(), "shop");
    let bank = History::new(local, "bank");
    shop.push(command("select 1"));
    shop.flush().unwrap();
    shop.push(command("select 2"));
    bank.push(command("select 3"));
    let file = dir.path().join("unidb/history/history.db");
    let other = rusqlite::Connection::open(file).unwrap();
    other.execute_batch("begin immediate").unwrap();

    let (finished, wait_finished) = mpsc::channel();
    thread::spawn(move || {
        finish();
        finished.send(()).unwrap();
    });
    assert!(
        wait_finished
            .recv_timeout(Duration::from_millis(300))
            .is_err()
    );
    other.execute_batch("rollback").unwrap();
    wait_finished.recv_timeout(Duration::from_secs(10)).unwrap();

    assert_eq!(shop.list("").unwrap().len(), 2);
    assert_eq!(bank.list("").unwrap().len(), 1);
}
