use std::io::Write as _;
use std::time::Instant;
use unidb::catalog::{Catalog, Fill, ForeignKey, ObjectKind, Table, TableColumn};
use unidb::completion::{complete, quoted, table_fix};
use unidb::db::{DbError, Engine};

fn table(schema: &str, name: &str, columns: &[&str]) -> Table {
    Table {
        schema: schema.into(),
        name: name.into(),
        kind: ObjectKind::Table,
        estimated_rows: None,
        has_rowid: true,
        has_hidden_columns: false,
        columns: columns
            .iter()
            .map(|column| TableColumn {
                name: column.to_string(),
                type_name: "bigint".into(),
                nullable: false,
                key_place: (*column == "id").then_some(1),
                is_invisible: false,
                fill: Fill::Anyone,
                has_order: true,
                values: Vec::new(),
            })
            .collect(),
    }
}

fn shop() -> Catalog {
    Catalog {
        current_schema: "public".into(),
        tables: vec![
            table("audit", "entries", &["at"]),
            table("public", "customers", &["id", "name"]),
            table("public", "orders", &["id", "customer_id", "total"]),
            table("public", "stock", &["Unit"]),
        ],
        foreign_keys: vec![ForeignKey {
            constraint: "link".into(),
            schema: "public".into(),
            table: "orders".into(),
            column: "customer_id".into(),
            target_schema: "public".into(),
            target_table: "customers".into(),
            target_column: "id".into(),
            has_collation: false,
        }],
        ..Catalog::default()
    }
}

// "|" marks the caret
fn offered(text: &str) -> Vec<String> {
    let caret = text.find('|').unwrap();
    let sql = text.replacen('|', "", 1);

    complete(&sql, caret, Engine::Postgres, &shop())
        .map(|found| found.items.into_iter().map(|item| item.insert).collect())
        .unwrap_or_default()
}

// Behind an alias or a table name stand exactly its columns, however unfinished the text is.
// GIVEN the tables customers, orders and stock
// WHEN the caret stands behind a dot in queries that do not parse
// THEN the list holds the columns of the table the name refers to, and nothing else
#[test]
fn offers_columns_behind_a_name() {
    let orders = ["id", "customer_id", "total"];
    for (text, expected) in [
        ("select o.| from orders o", &orders[..]),
        ("select o.| from orders o join customers c on ", &orders),
        (
            "select o. from orders o join customers as c on c.|",
            &["id", "name"],
        ),
        ("select orders.| from public.orders", &orders),
        ("select * from orders o where o.tot|", &["total"]),
        ("update orders set total = orders.|", &orders),
        ("select 1; select o.| from orders o; select 2", &orders),
        (
            "select * from orders o where exists (select 1 from customers c where c.id = o.|",
            &orders,
        ),
        (
            "select * from orders t where id in (select t.| from customers t)",
            &["id", "name"],
        ),
        ("select public.orders.|", &orders),
        ("select s.| from stock s", &["\"Unit\""]),
    ] {
        assert_eq!(offered(text), expected, "{text}");
    }
}

// Without a dot the list starts with the columns of the tables in the query.
// GIVEN "insert into orders (" and "select | from orders"
// WHEN the caret stands where a column goes
// THEN the first three offers are the columns of orders
#[test]
fn offers_columns_of_the_tables_in_the_query() {
    for text in [
        "insert into orders (|",
        "select | from orders",
        "delete from orders where |",
    ] {
        assert_eq!(offered(text)[..3], ["id", "customer_id", "total"], "{text}");
    }
}

// Where a table goes, tables are offered, with the linked ones first.
// GIVEN orders with a foreign key to customers
// WHEN the caret stands behind "from orders o join"
// THEN customers comes first
// AND a table of another schema is written with its schema
#[test]
fn offers_tables() {
    let found = offered("select * from orders o join |");

    assert_eq!(found[0], "customers");
    assert!(found.contains(&"audit.entries".to_string()), "{found:?}");
    assert_eq!(offered("select * from orders, cu|"), ["customers"]);
    assert_eq!(offered("select * from audit.|"), ["entries"]);
    assert_eq!(
        offered("with late as (select 1) select * from la|"),
        ["late"]
    );
}

// A join is completed from the foreign key.
// GIVEN orders with a foreign key to customers
// WHEN the caret stands behind "on"
// THEN the first offer is the whole condition with both aliases
#[test]
fn offers_the_join_condition() {
    assert_eq!(
        offered("select * from orders o join customers c on |")[0],
        "o.customer_id = c.id"
    );
}

// Nothing pops up inside a string or a comment.
#[test]
fn stays_quiet_in_strings_and_comments() {
    for text in [
        "select 'fr|om' from orders",
        "select 'fr|",
        "select 1 -- fr|",
        "select 1 /* fr| */",
        "select 1 /* fr|",
    ] {
        assert!(offered(text).is_empty(), "{text}");
    }
}

// Only what is typed gets replaced.
// GIVEN "select tot| from orders"
// WHEN the list opens
// THEN accepting an offer replaces "tot"
#[test]
fn replaces_the_typed_part() {
    let found = complete("select tot from orders", 10, Engine::Postgres, &shop()).unwrap();

    assert_eq!(found.replace, 7..10);
}

// A name that would read as something else is quoted, and a quote inside it is doubled.
#[test]
fn quotes_names() {
    assert_eq!(quoted("orders", Engine::Postgres), "orders");
    assert_eq!(quoted("Orders", Engine::Postgres), "\"Orders\"");
    assert_eq!(quoted("Orders", Engine::MySql), "Orders");
    assert_eq!(quoted("order", Engine::MySql), "`order`");
    assert_eq!(quoted("user", Engine::Postgres), "\"user\"");
    assert_eq!(quoted("portion", Engine::MySql), "`portion`");
    assert_eq!(quoted("a\"b", Engine::Sqlite), "\"a\"\"b\"");
    assert_eq!(quoted("a`; drop", Engine::MySql), "`a``; drop`");
}

// No text, caret or engine makes the completion fail.
#[test]
fn survives_any_caret() {
    let sql = "with é as (select '”' , $x$ ü $x$) , select (((o.  from \"ö\". , [ü] ) join `é";
    for engine in [Engine::Postgres, Engine::MySql, Engine::Sqlite] {
        for caret in (0..=sql.len()).filter(|caret| sql.is_char_boundary(*caret)) {
            complete(sql, caret, engine, &shop());
        }
    }
}

// A name is found by its letters in order, and a name that starts with them comes first.
// GIVEN the table orders with the columns id, customer_id and total
// WHEN "cuid" and "t" are typed behind its alias
// THEN the first offers customer_id and the second offers total first
#[test]
fn finds_a_name_by_its_letters() {
    assert_eq!(offered("select o.cuid| from orders o"), ["customer_id"]);
    assert_eq!(offered("select o.t| from orders o")[0], "total");
}

// GIVEN a query that skips letters and a name with a letter of two bytes
// WHEN the matched letters are marked
// THEN every range holds one letter of the query
#[test]
fn marks_the_letters_that_matched() {
    let name = "é_order_items";
    let marks = unidb::completion::matched("oit", name);

    let letters: Vec<&str> = marks.into_iter().map(|mark| &name[mark]).collect();
    assert_eq!(letters, ["o", "i", "t"]);
}

// GIVEN keywords that hold a "p" in the middle, such as group by and update
// WHEN "p" is typed
// THEN only the keywords that start with it are offered
#[test]
fn offers_keywords_by_their_beginning() {
    let found = offered("select p|");
    assert!(found.contains(&"primary key".to_string()));
    assert!(found.iter().all(|word| word.starts_with('p')), "{found:?}");
}

// The statement as it reads once the offered name is written into it
fn fixed(engine: Engine, sql: &str, error: DbError) -> Option<String> {
    let fix = table_fix(sql, &error, engine, &shop(), "public")?;
    let mut sql = sql.to_string();
    sql.replace_range(fix.range, &fix.insert);

    Some(sql)
}

fn unknown(sql: &str, name: &str) -> DbError {
    DbError {
        code: Some("42P01".into()),
        position: sql.find(name),
        ..DbError::default()
    }
}

// An unknown table is answered with the closest name, or with nothing.
// GIVEN the tables public.customers, public.orders and audit.entries
// WHEN a statement names "ordres", "public.custmers", "entries" or "invoices"
// THEN the name becomes "orders", "public.customers" and "audit.entries"
// AND nothing is offered for "invoices", nor for an error that is not about a table
#[test]
fn offers_the_closest_table_for_an_unknown_one() {
    let fix = |sql: &str, name: &str| fixed(Engine::Postgres, sql, unknown(sql, name));

    assert_eq!(
        fix("select * from ordres o", "ordres").unwrap(),
        "select * from orders o"
    );
    assert_eq!(
        fix("select 1 from public.custmers", "public").unwrap(),
        "select 1 from public.customers"
    );
    assert_eq!(
        fix("select * from orders join entries on true", "entries").unwrap(),
        "select * from orders join audit.entries on true"
    );
    assert_eq!(fix("select * from invoices", "invoices"), None);

    let other = DbError {
        code: Some("42703".into()),
        position: Some(14),
        ..DbError::default()
    };
    assert_eq!(fixed(Engine::Postgres, "select * from ordres", other), None);
}

// The closest name is found in a very large catalog; how long it takes is printed.
// GIVEN 200,000 tables, one of them shipments
// WHEN "select * from shipment" fails
// THEN the fix puts "shipments" there
#[test]
fn finds_the_closest_among_200_000_tables() {
    let mut catalog = shop();
    catalog.tables = (0..199_999)
        .map(|number| table("public", &format!("archive_{number}"), &[]))
        .chain([table("public", "shipments", &[])])
        .collect();
    let sql = "select * from shipment";

    let started = Instant::now();
    let fix = table_fix(
        sql,
        &unknown(sql, "shipment"),
        Engine::Postgres,
        &catalog,
        "public",
    );
    // Written past the capture of the test runner, to be read in its log
    let _ = writeln!(
        std::io::stderr(),
        "table_fix over 200,000 tables took {:?}",
        started.elapsed()
    );

    assert_eq!(fix.unwrap().insert, "shipments");
}

// The name the server points at is the one that changes.
// GIVEN a table orders, and "ordres" written twice, once with its schema
// WHEN the server cannot find the one with the schema
// THEN that one becomes "orders" and the other stays
// AND with two places it could mean, nothing is offered
#[test]
fn changes_the_reference_the_error_points_at() {
    let lite = |sql: &str, message: &str| {
        let error = DbError {
            code: Some("1".into()),
            message: message.into(),
            ..DbError::default()
        };
        fixed(Engine::Sqlite, sql, error)
    };
    let my = DbError {
        code: Some("1146".into()),
        message: "Table 'audit.entriez' doesn't exist".into(),
        ..DbError::default()
    };

    assert_eq!(
        lite(
            "select * from ordres a join public.ordres b",
            "no such table: public.ordres"
        )
        .unwrap(),
        "select * from ordres a join public.orders b"
    );
    assert_eq!(
        fixed(
            Engine::MySql,
            "select * from entriez join audit.entriez",
            my
        )
        .unwrap(),
        "select * from entriez join audit.entries"
    );
    assert_eq!(
        lite(
            "select * from ordres a join ordres b",
            "no such table: ordres"
        ),
        None
    );
}

// A name the statement writes in more than one place is never replaced.
// GIVEN "ordres" as a CTE and, in brackets, as a table the list of relations does not see
// WHEN the server cannot find "ordres"
// THEN nothing is offered, in any engine
// AND the same holds for a column written behind the name
// AND the name inside a string or a comment does not count
#[test]
fn offers_nothing_for_a_name_written_twice() {
    let hidden = "select * from (with ordres as (select 1) select * from ordres) a join (ordres) b";
    let lite = |sql: &str| {
        let error = DbError {
            code: Some("1".into()),
            message: "no such table: ordres".into(),
            ..DbError::default()
        };
        fixed(Engine::Sqlite, sql, error)
    };
    let my = DbError {
        code: Some("1146".into()),
        message: "Table 'public.ordres' doesn't exist".into(),
        ..DbError::default()
    };
    let pg = DbError {
        code: Some("42P01".into()),
        position: hidden.rfind("ordres"),
        ..DbError::default()
    };

    assert_eq!(lite(hidden), None);
    assert_eq!(fixed(Engine::MySql, hidden, my), None);
    assert_eq!(fixed(Engine::Postgres, hidden, pg), None);
    assert_eq!(lite("select ordres.id from ordres"), None);
    assert_eq!(
        lite("select 'ordres' from ordres -- ordres").unwrap(),
        "select 'ordres' from orders -- ordres"
    );
}
