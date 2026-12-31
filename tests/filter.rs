mod common;

use common::{all, open, server};
use unidb::browse::{Field, Page, PageSql};
use unidb::catalog::{Catalog, Fill, ObjectKind, Table, TableColumn};
use unidb::db::{Access, DbError, Engine, Session, Target};
use unidb::filter::{Mistake, complete_field, misread_name, mistake, pasted};

const STATUS: [&str; 3] = ["new", "paid", "it's late"];

fn orders() -> Table {
    let column = |name: &str, values: &[&str]| TableColumn {
        name: name.into(),
        type_name: "text".into(),
        nullable: true,
        key_place: None,
        is_invisible: false,
        fill: Fill::Anyone,
        has_order: true,
        values: values.iter().map(|value| value.to_string()).collect(),
    };

    Table {
        schema: "public".into(),
        name: "orders".into(),
        kind: ObjectKind::Table,
        estimated_rows: None,
        has_rowid: true,
        has_hidden_columns: false,
        columns: vec![
            column("id", &[]),
            column("status", &STATUS),
            column("total", &[]),
            column("Placed At", &[]),
        ],
    }
}

// "|" marks the caret
fn offered(field: Field, text: &str, engine: Engine, is_asked: bool) -> Vec<String> {
    let caret = text.find('|').unwrap();
    let text = text.replacen('|', "", 1);
    let catalog = Catalog::default();

    complete_field(field, &text, caret, engine, &orders(), &catalog, is_asked)
        .map(|found| found.items.into_iter().map(|item| item.insert).collect())
        .unwrap_or_default()
}

// The field offers what can stand at the caret: columns, then operators, then the values of an enum.
// GIVEN orders with the enum column status
// WHEN the caret stands at the start, after a column, after a comparison and after a value
// THEN the list starts with the columns, the operators, the enum values, and with and/or
#[test]
fn offers_what_can_follow_in_where() {
    let filter = |text| offered(Field::Filter, text, Engine::Postgres, true);

    for start in ["|", "total > 20 and |", "(|", "total > |", "not |"] {
        assert_eq!(
            filter(start)[..4],
            ["id", "status", "total", "\"Placed At\""],
            "{start}"
        );
    }
    for column in ["total |", "orders.total |", "\"Placed At\" |"] {
        assert_eq!(filter(column)[..3], ["=", "<>", ">"], "{column}");
    }
    let values = ["'new'", "'paid'", "'it''s late'"];
    for value in [
        "status = |",
        "status <> |",
        "status = '|",
        "status in (|",
        "status not in ('new', |",
        "total > 1 and orders.status = |",
    ] {
        assert_eq!(filter(value), values, "{value}");
    }
    assert_eq!(filter("status = 'pa|"), ["'paid'"]);
    for value in ["total > 20 |", "status = 'new' |", "total > id |"] {
        assert_eq!(filter(value), ["and", "or"], "{value}");
    }
    assert!(filter("total = 'sta|'").is_empty());
}

// A quote the field closed by itself is not doubled by the value put in.
// GIVEN a caret between two quotes, and inside a value that is being changed
// WHEN a value is picked
// THEN it replaces the whole string
// AND an open quote does not take the rest of the text along
#[test]
fn replaces_the_whole_value() {
    let replaced = |text: &str| {
        let caret = text.find('|').unwrap();
        let text = text.replacen('|', "", 1);
        let catalog = Catalog::default();
        let found = complete_field(
            Field::Filter,
            &text,
            caret,
            Engine::Postgres,
            &orders(),
            &catalog,
            true,
        );

        text[found.unwrap().replace].to_string()
    };

    assert_eq!(replaced("status = '|'"), "''");
    assert_eq!(replaced("status = 'p|aid' and id = 1"), "'paid'");
    assert_eq!(
        replaced("status = 'i|t''s late' and id = 1"),
        "'it''s late'"
    );
    assert_eq!(replaced("status = 'p| and id = 1"), "'p");
    assert_eq!(replaced("status = 'p| and note = 'x'"), "'p");
    assert_eq!(replaced("status = 'p| and note = ''"), "'p");
    assert_eq!(replaced("\"Pl|aced\" > 1"), "\"Placed\"");
    assert_eq!(replaced("\"Placed| At\""), "\"Placed At\"");
    assert_eq!(replaced("\"Pl| = 1 and \"id\" = 2"), "\"Pl");
}

// Text of any alphabet around the caret is no reason to crash.
// GIVEN an open MySQL comment that runs code, and a name and a string that end in é
// WHEN the list is asked for before that letter
// THEN there is an answer
#[test]
fn survives_letters_of_several_bytes() {
    for text in ["status = /*! |é", "status = '|é", "`|é", "status = '|é'"] {
        offered(Field::Filter, text, Engine::MySql, true);
    }
}

// After a column in ORDER BY come only the orders the engine knows.
// GIVEN a column in the ORDER BY field
// WHEN the caret stands behind it, and behind its direction
// THEN PostgreSQL and SQLite offer the place of NULL that they would not choose themselves
// AND MySQL offers asc and desc only
#[test]
fn offers_directions_in_order_by() {
    let order = |text, engine| offered(Field::Order, text, engine, true);

    assert_eq!(
        order("total |", Engine::Postgres),
        ["asc", "desc", "asc nulls first", "desc nulls last"]
    );
    assert_eq!(
        order("total |", Engine::Sqlite),
        ["asc", "desc", "asc nulls last", "desc nulls first"]
    );
    assert_eq!(order("total |", Engine::MySql), ["asc", "desc"]);
    assert_eq!(
        order("total desc |", Engine::Postgres),
        ["nulls first", "nulls last"]
    );
    assert!(order("total desc |", Engine::MySql).is_empty());
    assert!(order("total desc nulls |", Engine::MySql).is_empty());
    assert!(order("total desc nulls last |", Engine::Postgres).is_empty());
    assert_eq!(order("last |", Engine::Postgres)[0], "asc");
    assert_eq!(order("total desc, |", Engine::MySql)[0], "id");
}

// Enter applies a finished condition, so no list opens by itself that would take the key.
// GIVEN conditions that are complete as they stand
// WHEN their last character is typed
// THEN no list opens
// AND it opens by itself after a column, after a comparison with an enum and inside a word
#[test]
fn leaves_enter_to_a_finished_text() {
    let typed = |text| offered(Field::Filter, text, Engine::Postgres, false);

    for whole in [
        "total > 20|",
        "total > 20 |",
        "id = total|",
        "status = 'paid'|",
        "total is null|",
        "|",
    ] {
        assert!(typed(whole).is_empty(), "{whole}");
    }
    for open in ["total |", "status = |", "sta|", "total > 20 a|"] {
        assert!(!typed(open).is_empty(), "{open}");
    }
}

fn found(engine: Engine, page: &Page, error: DbError) -> Option<Mistake> {
    let table = orders();
    let sql = PageSql::new(&table, engine, page).unwrap();

    mistake(&error, &sql, page, engine, &table)
}

// MySQL names a wrong column without its place, so the place comes from the text.
// GIVEN a filter with a wrong column and a string that reads the same
// WHEN MySQL answers with the name of the column
// THEN the mistake is the column, not the string
// AND the closest column is status, and the fixed text uses it
#[test]
fn finds_the_place_mysql_does_not_give() {
    let page = Page {
        filter: "total = 'state' and orders.state = 'paid'".into(),
        ..Page::default()
    };
    let error = DbError {
        message: "Unknown column 'orders.state' in 'where clause'".into(),
        code: Some("1054".into()),
        ..DbError::default()
    };

    let mistake = found(Engine::MySql, &page, error).unwrap();

    assert_eq!(&page.filter[mistake.range.clone()], "state");
    assert_eq!(mistake.column.as_deref(), Some("status"));
    assert_eq!(
        mistake.fixed(&page, Engine::MySql).unwrap(),
        "total = 'state' and orders.status = 'paid'"
    );
}

// The same name can stand in both fields and in a subquery, and only one of them is wrong.
// GIVEN the name state in both fields
// WHEN MySQL blames the order clause, and then the where clause
// THEN the mistake is in the field that the clause names
// AND no place is guessed when a subquery could hold the right one
#[test]
fn guesses_no_place_beside_a_subquery() {
    let blamed = |filter: &str, order: &str, clause: &str| {
        let page = Page {
            filter: filter.into(),
            order: order.into(),
            ..Page::default()
        };
        let error = DbError {
            message: format!("Unknown column 'state' in '{clause}'"),
            code: Some("1054".into()),
            ..DbError::default()
        };
        found(Engine::MySql, &page, error).map(|mistake| (mistake.field, mistake.range))
    };

    let filter = "state = 1";
    assert_eq!(
        blamed(filter, "state", "order clause"),
        Some((Field::Order, 0..5))
    );
    assert_eq!(
        blamed(filter, "state", "where clause"),
        Some((Field::Filter, 0..5))
    );
    let subquery = "status in (select state from shipments)";
    assert_eq!(blamed(subquery, "state", "order clause"), None);
    assert_eq!(
        blamed(
            subquery,
            "(select 1 from t where state = 1)",
            "where clause"
        ),
        None
    );
    assert_eq!(
        blamed(subquery, "id", "where clause"),
        Some((Field::Filter, 18..23))
    );
}

// Pasted text means the same after it is put on one line.
// GIVEN conditions with line breaks, comments and a string of two lines
// WHEN they are pasted
// THEN a -- comment does not hide what follows it
// AND the string keeps its line break
#[test]
fn puts_a_condition_on_one_line() {
    let line = |text| pasted("", 0..0, text, Engine::Postgres).0;

    assert_eq!(line("id > 0\r\nand total > 1"), "id > 0  and total > 1");
    assert_eq!(
        line("id > 0 -- active only\nand total > 1 -- all"),
        "id > 0  and total > 1 -- all"
    );
    assert_eq!(line("id /* a\nb */ > 0"), "id /* a b */ > 0");
    assert_eq!(
        line("note = 'a\n-- b'\nand id > 0"),
        "note = 'a\n-- b' and id > 0"
    );
}

// The text around the caret says whether a line of the paste is a comment.
// GIVEN a caret inside a string, behind a comment, and a selected name
// WHEN several lines are pasted there
// THEN the string takes them as they are
// AND the comment does not hide them
// AND the caret stands behind the paste
#[test]
fn pastes_into_the_text_around_it() {
    let paste = |text: &str, selected, paste| pasted(text, selected, paste, Engine::Postgres);

    assert_eq!(
        paste("note = ''", 8..8, "a\n-- b\nc"),
        ("note = 'a\n-- b\nc'".to_string(), 16)
    );
    assert_eq!(
        paste("id > 0 -- all", 13..13, "\nand total > 1").0,
        "id > 0  and total > 1"
    );
    assert_eq!(
        paste("sum > 1", 0..3, "total"),
        ("total > 1".to_string(), 5)
    );
}

async fn check(session: &Session, engine: Engine) {
    let catalog = Catalog::load(session, engine).await.unwrap();
    let table = catalog
        .table(engine, &catalog.current_schema, "filter_orders")
        .unwrap();
    if engine != Engine::Sqlite {
        assert_eq!(table.columns[1].values, STATUS);
    }

    for (page, wrong, field) in [
        (
            Page {
                filter: "id > 0 and state = 'paid'".into(),
                ..Page::default()
            },
            "state",
            Field::Filter,
        ),
        (
            Page {
                filter: "id > 0".into(),
                order: "id, filter_orders.stats desc".into(),
                ..Page::default()
            },
            "stats",
            Field::Order,
        ),
    ] {
        let sql = PageSql::new(table, engine, &page).unwrap();
        let seen = all(session, &sql.text).await;
        let error = seen.error();

        let mistake = mistake(error, &sql, &page, engine, table).unwrap();

        assert_eq!(mistake.field, field);
        assert_eq!(&page.text(field)[mistake.range.clone()], wrong);
        assert_eq!(mistake.column.as_deref(), Some("status"));
    }
}

// The server's own answer to a wrong column leads to its place in the field.
// GIVEN a table with the column status on each engine
// WHEN a page asks for state in WHERE, and for stats behind the table's name in ORDER BY
// THEN the wrong word is found in the right field
// AND status is offered in its place
#[tokio::test(flavor = "multi_thread")]
async fn finds_a_wrong_column_on_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shop.db");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("create table filter_orders (id integer primary key, status text)")
        .unwrap();
    let session = Session::open(Target::Sqlite(path), None, Access::ReadOnly)
        .await
        .unwrap();

    check(&session, Engine::Sqlite).await;
}

async fn prepare(address: &str, statements: &[&str]) -> Session {
    let writer = open(&server(address), Access::Write).await;
    for sql in statements {
        let seen = all(&writer, sql).await;
        assert!(seen.is_complete(), "{sql}: {:?}", seen.end);
    }

    open(&server(address), Access::ReadOnly).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn finds_a_wrong_column_on_postgres() {
    let session = prepare(
        "UNIDB_TEST_POSTGRES",
        &[
            "drop table if exists filter_orders",
            "drop type if exists filter_status",
            "create type filter_status as enum ('new', 'paid', 'it''s late')",
            "create table filter_orders (id int primary key, status filter_status)",
        ],
    )
    .await;

    check(&session, Engine::Postgres).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a server"]
async fn finds_a_wrong_column_on_mysql() {
    let session = prepare(
        "UNIDB_TEST_MYSQL",
        &[
            "drop table if exists filter_orders",
            "create table filter_orders (id int primary key, status enum('new', 'paid', 'it''s late'))",
        ],
    )
    .await;

    check(&session, Engine::MySql).await;
}

// SQLite reads "nosuch" as a text when no column has that name, and says nothing about it.
// GIVEN orders with the columns status and "Placed At", and a column added after the tree was read
// WHEN WHERE or ORDER BY holds a name in double quotes
// THEN a name that is no column is reported at its place, with the closest column to use
// AND columns, texts, functions, collations and names of a subquery are let through
#[test]
fn reports_a_quoted_name_that_is_no_column() {
    let table = orders();
    let read = |filter: &str, order: &str| {
        let page = Page {
            filter: filter.into(),
            order: order.into(),
            ..Page::default()
        };
        let sql = PageSql::new(&table, Engine::Sqlite, &page).unwrap();
        let error = misread_name(&sql, &page, &table, &["added".to_string()])?;
        let found = mistake(&error, &sql, &page, Engine::Sqlite, &table).unwrap();
        let text = page.text(found.field)[found.range.clone()].to_string();
        Some((error.message, text, found.column))
    };

    assert_eq!(
        read("id > 0 and \"nosuch\" = 1", ""),
        Some(("no such column: nosuch".into(), "\"nosuch\"".into(), None))
    );
    assert_eq!(
        read("id > 0", "id, \"statu\" desc"),
        Some((
            "no such column: statu".into(),
            "\"statu\"".into(),
            Some("status".into())
        ))
    );
    for filter in [
        "\"STATUS\" = 'nosuch' and \"Placed At\" > 1 and \"added\" = 1 and \"rowid\" = 1",
        "\"orders\".\"status\" = 'x' and \"lower\"(status) = 'x' collate \"nocase\"",
        "id in (select \"order_id\" from lines)",
        "id in \"allowed_ids\"",
        "cast(id as unsigned \"big int\") > cast(1 as \"big\" \"int\")",
    ] {
        assert_eq!(read(filter, ""), None, "{filter}");
    }
}

// SQLite has a row id only in some tables, and a search table does not tell all its columns.
// GIVEN a table without a row id, and a search table
// WHEN their WHERE fields hold "oid" = 1 and "rank" < 0
// THEN only the first is reported
#[test]
fn knows_the_names_a_table_does_not_list() {
    let read = |table: &Table, filter: &str| {
        let page = Page {
            filter: filter.into(),
            ..Page::default()
        };
        let sql = PageSql::new(table, Engine::Sqlite, &page).unwrap();
        misread_name(&sql, &page, table, &[]).map(|error| error.message)
    };
    let keyed = Table {
        has_rowid: false,
        ..orders()
    };
    let search = Table {
        has_hidden_columns: true,
        ..orders()
    };

    assert_eq!(
        read(&keyed, "\"oid\" = 1"),
        Some("no such column: oid".into())
    );
    assert_eq!(read(&search, "\"rank\" < 0"), None);
}
