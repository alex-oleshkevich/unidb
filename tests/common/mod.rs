#![allow(dead_code)]

pub mod slow;
pub mod ssh;

use unidb::db::{Access, Cell, Column, DbError, End, Event, Row, Run, Session, Target};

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

pub async fn open(address: &str, access: Access) -> Session {
    let (mut target, password) = Target::parse(address).unwrap();
    target.hash_certificates();

    Session::open(target, password, access).await.unwrap()
}

pub fn server(variable: &str) -> String {
    std::env::var(variable).unwrap_or_else(|_| panic!("set {variable} to a throwaway server"))
}
