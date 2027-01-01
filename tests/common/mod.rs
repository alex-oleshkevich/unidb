#![allow(dead_code)]

pub mod slow;
pub mod ssh;

use unidb::db::{
    Access, Cell, Column, DbError, End, Event, Limits, LongValues, Row, Run, Session, Target,
};

#[derive(Debug, Default)]
pub struct Seen {
    pub columns: Vec<Column>,
    pub rows: Vec<Row>,
    pub limits: usize,
    pub messages: Vec<String>,
    pub end: Option<End>,
}

impl Seen {
    pub fn texts(&self) -> Vec<Vec<&str>> {
        self.rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|cell| match cell {
                        Cell::Number(text) | Cell::Text(text) => text.as_str(),
                        Cell::Null => "NULL",
                        Cell::CutText { .. } => "CUT",
                        Cell::Bytes { .. } => "BYTES",
                    })
                    .collect()
            })
            .collect()
    }

    pub fn error(&self) -> &DbError {
        match &self.end {
            Some(End::Failed(error)) => error,
            end => panic!("expected an error, got {end:?}"),
        }
    }

    pub fn is_complete(&self) -> bool {
        matches!(self.end, Some(End::Complete { .. }))
    }
}

pub async fn finish(run: &mut Run) -> Seen {
    let mut seen = Seen::default();
    while let Some(event) = run.next().await {
        match event {
            Event::Columns(columns) => seen.columns = columns,
            Event::Rows(rows) => seen.rows.extend(rows),
            Event::LimitReached => seen.limits += 1,
            Event::Messages(messages) => seen.messages.extend(messages),
            Event::Finished(end) => seen.end = Some(end),
        }
    }

    seen
}

pub async fn all(session: &Session, sql: &str) -> Seen {
    finish(&mut session.run(sql, 1_000_000)).await
}

pub async fn to_limit(run: &mut Run) -> usize {
    let mut rows = 0;
    loop {
        match run.next().await {
            Some(Event::Rows(batch)) => rows += batch.len(),
            Some(Event::LimitReached) => return rows,
            Some(Event::Columns(_)) => {}
            event => panic!("expected the limit, got {event:?}"),
        }
    }
}

// `rows` gives three rows with a text of 200,000 characters, `two` one row with two such texts
pub async fn only_kept_rows_take_room(
    session: &Session,
    rows: &str,
    two: &str,
    write: Option<&str>,
) {
    let long = LongValues::new(500_000);
    let whole = |seen: &Seen| {
        let cells = seen.rows[0].iter();
        cells.filter(|cell| matches!(cell, Cell::Text(_))).count()
    };
    // None ends at a limit of one row; a number waits there, loads as often and then stops
    let mut cases = vec![(rows, None), (rows, Some(0)), (rows, Some(1))];
    cases.extend(write.map(|sql| (sql, None)));

    for (sql, loads) in cases {
        let part = long.part();
        let limits = Limits::of(1);
        let limits = if loads.is_some() {
            limits
        } else {
            limits.closed()
        };
        let mut run = session.run_within(sql, limits, &part);
        if let Some(loads) = loads {
            assert_eq!(to_limit(&mut run).await, 1, "{sql}");
            for _ in 0..loads {
                run.more(1);
                assert_eq!(to_limit(&mut run).await, 1, "{sql}");
            }
            run.cancel();
        }
        finish(&mut run).await;

        // The rows it keeps still count
        let beside = finish(&mut session.run_within(two, limits.closed(), &long.part())).await;
        assert_eq!(whole(&beside), 1 - loads.unwrap_or(0), "{sql} {loads:?}");
        drop((run, part));
        let after = finish(&mut session.run_within(two, limits.closed(), &long.part())).await;
        assert_eq!(whole(&after), 2, "{sql} {loads:?}");
    }
}

pub async fn open(address: &str, access: Access) -> Session {
    let (mut target, password) = Target::parse(address).unwrap();
    target.hash_certificates();

    Session::open(target, password, access).await.unwrap()
}

pub fn server(variable: &str) -> String {
    std::env::var(variable).unwrap_or_else(|_| panic!("set {variable} to a throwaway server"))
}
